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

unsafe extern "C" {
    fn annatarr_duration(path: *const std::ffi::c_char) -> i64;
}

fn duration(file: LibraryFileRow) -> Option<i64> {
    let path = std::fs::canonicalize(file.file_path).ok()?;
    if !path.starts_with(std::fs::canonicalize(file.library_path).ok()?) || !path.is_file() {
        return None;
    }
    let name = std::ffi::CString::new(path.to_str()?).ok()?;
    // SAFETY: the path is NUL terminated and lives through the synchronous call.
    // The binding owns all format contexts and retains no Rust pointers.
    let seconds = unsafe { annatarr_duration(name.as_ptr()) };
    (seconds > 0).then_some(seconds)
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
        match runtime
            .enrich_step(&plugin, &item, state.as_deref(), &responses)
            .await?
        {
            EnrichStep::Need(need) => {
                ensure!(
                    need.requests.len() <= policy.max_requests_per_step,
                    "Too many provider requests"
                );
                responses = fetcher.execute_all(&policy, need.requests).await;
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
