//! Read-only movie lookups and explicit confirmation of local file associations.
use crate::{
    db::LibraryFileRow,
    plugin::{EnrichStep, MediaItem, json_value_to_properties, properties_to_json_value},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Serialize, Deserialize, Debug)]
pub enum MovieRequest {
    Search { plugin: String, title: String },
    Preview { plugin: String, id: u64 },
    Duration { file: i64 },
    Link { file: i64, media: i64 },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Candidate {
    pub id: u64,
    pub title: String,
    pub year: i64,
}

/// Qualitative confidence tier derived from comparing local video duration to provider runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurationConfidence {
    High,
    Good,
    Medium,
    Low,
    Mismatch,
}

impl DurationConfidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High confidence",
            Self::Good => "Good confidence",
            Self::Medium => "Medium confidence",
            Self::Low => "Low confidence",
            Self::Mismatch => "Low confidence (mismatch)",
        }
    }
}

/// Duration-based match confidence assessment for a local video file and provider runtime.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DurationMatch {
    pub confidence: DurationConfidence,
    /// Normalized 0..=100 confidence score.
    pub score: u8,
    /// Signed difference: `local_seconds - provider_seconds`.
    pub delta_seconds: i64,
    /// Short human-readable explanation of why this confidence was assigned.
    pub reason: &'static str,
}

/// Evaluates match confidence from a probed local duration and provider runtime (in minutes).
///
/// Returns `None` when either value is missing or out of range so unparseable files are
/// never used as a matching signal.
pub fn evaluate_duration_match(
    local_seconds: Option<i64>,
    runtime_minutes: Option<i64>,
) -> Option<DurationMatch> {
    const GRACE_SECS: i64 = 90;

    let local_seconds = local_seconds.filter(|&s| s > 0)?;
    let runtime_minutes = runtime_minutes.filter(|&m| (1..=100_000).contains(&m))?;
    let provider_seconds = runtime_minutes.checked_mul(60)?;

    let delta_seconds = local_seconds - provider_seconds;
    let abs_diff = delta_seconds.abs();
    let excess_secs = (abs_diff - GRACE_SECS).max(0);
    let excess_ratio = excess_secs as f64 / provider_seconds as f64;

    // PAL 25 fps transfers run ~4% faster than 24 fps theatrical masters.
    let pal_expected = (provider_seconds as f64 * (24.0 / 25.0)).round() as i64;
    let pal_excess = ((local_seconds - pal_expected).abs() - GRACE_SECS).max(0);
    let pal_ratio = pal_excess as f64 / provider_seconds as f64;

    let (confidence, score, reason) = if abs_diff <= 120 || excess_ratio <= 0.02 {
        let score = (100.0 - (excess_ratio / 0.02).min(1.0) * 15.0).round() as u8;
        (DurationConfidence::High, score, "Runtime closely matches")
    } else if provider_seconds >= 600 && local_seconds < provider_seconds && pal_ratio <= 0.015 {
        let score = (85.0 - (pal_ratio / 0.015).min(1.0) * 7.0).round() as u8;
        (
            DurationConfidence::Good,
            score,
            "Matches 25 fps PAL speedup",
        )
    } else if excess_ratio <= 0.15 {
        let t = ((excess_ratio - 0.02) / 0.13).clamp(0.0, 1.0);
        let score = (84.0 - t * 34.0).round() as u8;
        (
            DurationConfidence::Medium,
            score,
            "Possible alternate cut or edition",
        )
    } else if excess_ratio <= 0.30 {
        let t = ((excess_ratio - 0.15) / 0.15).clamp(0.0, 1.0);
        let score = (49.0 - t * 34.0).round() as u8;
        (
            DurationConfidence::Low,
            score,
            "Noticeable runtime difference",
        )
    } else {
        let t = ((excess_ratio - 0.30) / 0.25).clamp(0.0, 1.0);
        let score = (14.0 - t * 14.0).round() as u8;
        let reason = if local_seconds < 300 && provider_seconds >= 1800 {
            "Looks like a sample or clip"
        } else {
            "Runtime mismatch — double-check this match"
        };
        (DurationConfidence::Mismatch, score, reason)
    };

    Some(DurationMatch {
        confidence,
        score,
        delta_seconds,
        reason,
    })
}

fn duration(file: LibraryFileRow) -> Option<i64> {
    let path = std::fs::canonicalize(file.file_path).ok()?;
    if !path.starts_with(std::fs::canonicalize(file.library_path).ok()?) || !path.is_file() {
        return None;
    }
    crate::duration::probe_video_duration(&path)
}

pub(crate) async fn execute(
    db: &crate::db::Database,
    runtime: &dyn crate::plugin::PluginRuntime,
    fetcher: &crate::http::SafeHttpFetcher,
    request: MovieRequest,
) -> Result<Value> {
    let (plugin, title, props) = match request {
        MovieRequest::Duration { file } => {
            let row = db
                .get_library_file(file)
                .await?
                .context("File unavailable")?;
            return Ok(json!(
                tokio::task::spawn_blocking(move || duration(row)).await?
            ));
        }
        MovieRequest::Link { file, media } => {
            let row = db
                .get_media_item(media)
                .await?
                .context("Movie unavailable")?;
            ensure!(row.media_type == "movie", "Expected a movie");
            let mut tx = db.pool().begin().await?;
            let result=sqlx::query("INSERT INTO media_file_entities(file_id,entity_id)
                SELECT f.id,e.id FROM catalog_files f JOIN media_items m ON m.catalog_id=f.catalog_id
                JOIN media_entities e ON e.media_id=m.id AND e.parent_id IS NULL
                WHERE m.id=? AND f.id=? AND NOT EXISTS (SELECT 1 FROM media_file_entities WHERE file_id=f.id)")
                .bind(media).bind(file).execute(&mut *tx).await?;
            ensure!(
                result.rows_affected() == 1,
                "File already linked or unavailable"
            );
            tx.commit().await?;
            return Ok(json!(row));
        }
        MovieRequest::Search { plugin, title } => {
            ensure!(
                !title.trim().is_empty() && title.len() <= 512,
                "Enter a movie title"
            );
            (plugin, title, json!({}))
        }
        MovieRequest::Preview { plugin, id } => {
            ensure!(id > 0, "Invalid TMDB ID");
            (plugin, String::new(), json!({"tmdb_id":id.to_string()}))
        }
    };
    let plugin = db
        .catalog(&plugin)
        .await?
        .map(|c| c.plugin_name)
        .unwrap_or(plugin);
    let (loaded, policy) = runtime
        .get_loaded(&plugin)
        .context("Movie plugin unavailable")?;
    ensure!(
        loaded.schema.media_type == "movie" && loaded.enrich_enabled,
        "Enable a movie metadata provider first"
    );
    // Id zero is reserved for transient lookups. Never write search results to the library.
    let item = MediaItem {
        id: 0,
        title,
        monitored: false,
        properties: json_value_to_properties(&loaded.schema, &props)?,
    };
    let mut state = None;
    let mut responses = Vec::new();
    for _ in 0..policy.max_rounds {
        match loaded
            .generation
            .run(runtime.enrich_step(&plugin, &item, state.as_deref(), &responses))
            .await?
        {
            EnrichStep::Need(need) => {
                ensure!(
                    need.requests.len() <= policy.max_requests_per_step,
                    "Too many provider requests"
                );
                responses = loaded
                    .generation
                    .run(async { Ok(fetcher.execute_all(&policy, need.requests).await) })
                    .await?;
                state = Some(need.state);
            }
            EnrichStep::Done(fields) => {
                let value = properties_to_json_value(&fields);
                if let Some(id) = props["tmdb_id"].as_str() {
                    ensure!(value["tmdb_id"].as_str() == Some(id), "Unexpected movie ID");
                    return Ok(value);
                }
                let hits: Vec<String> = serde_json::from_value(value["match_candidates"].clone())?;
                let choices: Vec<Candidate> = hits
                    .iter()
                    .take(30)
                    .map(|v| serde_json::from_str(v))
                    .collect::<Result<_, _>>()?;
                return Ok(json!(choices));
            }
            EnrichStep::Failed(msg) => bail!("{msg}"),
        }
    }
    bail!("Movie lookup exceeded request limit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_invalid_durations_return_none() {
        assert_eq!(evaluate_duration_match(None, Some(96)), None);
        assert_eq!(evaluate_duration_match(Some(0), Some(96)), None);
        assert_eq!(evaluate_duration_match(Some(-5), Some(96)), None);
        assert_eq!(evaluate_duration_match(Some(5760), None), None);
        assert_eq!(evaluate_duration_match(Some(5760), Some(0)), None);
        assert_eq!(evaluate_duration_match(Some(5760), Some(100_001)), None);
    }

    #[test]
    fn exact_and_slight_differences_are_high_confidence() {
        let exact = evaluate_duration_match(Some(5782), Some(96)).unwrap();
        assert_eq!(exact.confidence, DurationConfidence::High);
        assert_eq!(exact.score, 100);
        assert_eq!(exact.delta_seconds, 22);

        // 120 min (7200s) with ~2% excess beyond 90s grace (234s total diff -> 144/7200 = 0.02)
        let slight = evaluate_duration_match(Some(7434), Some(120)).unwrap();
        assert_eq!(slight.confidence, DurationConfidence::High);
        assert!((85..=100).contains(&slight.score));
    }

    #[test]
    fn pal_speedup_is_good_confidence() {
        // 120 min theatrical (7200s) -> 25 fps PAL = 6912s (115m 12s)
        let pal = evaluate_duration_match(Some(6912), Some(120)).unwrap();
        assert_eq!(pal.confidence, DurationConfidence::Good);
        assert_eq!(pal.score, 85);
        assert_eq!(pal.reason, "Matches 25 fps PAL speedup");
    }

    #[test]
    fn alternate_cut_noticeable_diff_and_sample_tiers() {
        // ~10% longer than 120 min
        let extended = evaluate_duration_match(Some(7920), Some(120)).unwrap();
        assert_eq!(extended.confidence, DurationConfidence::Medium);
        assert!((50..=84).contains(&extended.score));

        // ~22% longer than 100 min (6000s -> 7320s)
        let noticeable = evaluate_duration_match(Some(7320), Some(100)).unwrap();
        assert_eq!(noticeable.confidence, DurationConfidence::Low);
        assert!((15..=49).contains(&noticeable.score));

        // 60s sample vs 110 min movie
        let sample = evaluate_duration_match(Some(60), Some(110)).unwrap();
        assert_eq!(sample.confidence, DurationConfidence::Mismatch);
        assert!(sample.score <= 14);
        assert_eq!(sample.reason, "Looks like a sample or clip");
    }

    #[test]
    fn short_film_matching() {
        let close = evaluate_duration_match(Some(460), Some(8)).unwrap();
        assert_eq!(close.confidence, DurationConfidence::High);
        assert_eq!(close.score, 100);

        let wrong = evaluate_duration_match(Some(480), Some(15)).unwrap();
        assert_eq!(wrong.confidence, DurationConfidence::Mismatch);
    }
}
