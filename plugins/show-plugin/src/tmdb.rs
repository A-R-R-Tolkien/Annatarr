//! TMDB v3 TV lookup. The host attaches the bearer token and handles all I/O.
use annatarr_plugin_sdk::{
    EnrichStageOutcome as Outcome, EnrichState, HttpRequest, HttpResponse, MediaItem,
    PropertyBuilder, Step, get_text, normalize_title,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
enum Stage {
    Search,
    Details(u64),
    Seasons(Series),
}

#[derive(Serialize, Deserialize)]
struct Series {
    id: u64,
    fields: Vec<(String, String)>,
    remaining: Vec<u32>,
    batches: Vec<String>,
}

fn request(id: u32, path: String) -> HttpRequest {
    let mut url = format!("https://api.themoviedb.org/3/{path}");
    if let Some(lang) = annatarr_plugin_sdk::setting("language").filter(|s| s != "provider") {
        url.push(if path.contains('?') { '&' } else { '?' });
        url.push_str(&format!("language={}", encode(&lang)));
    }
    HttpRequest {
        id,
        url,
        headers: vec![("Accept".into(), "application/json".into())],
        credential: Some("tmdb".into()),
    }
}

pub(super) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn read<T: serde::de::DeserializeOwned>(responses: &[HttpResponse], id: u32) -> Result<T, String> {
    let r = responses
        .iter()
        .find(|r| r.id == id)
        .ok_or("Missing TMDB response")?;
    if r.status != 200 {
        return Err(format!(
            "TMDB request failed (HTTP {}). Check the API Read Access Token and network grants.",
            r.status
        ));
    }
    serde_json::from_slice(&r.body).map_err(|_| "Invalid TMDB response".into())
}

fn details(id: u64) -> Outcome<Stage> {
    Outcome::Need {
        requests: vec![request(
            1,
            format!("tv/{id}?append_to_response=external_ids"),
        )],
        next_state: Stage::Details(id),
    }
}

#[derive(Deserialize)]
struct Season {
    season_number: u32,
    episodes: Vec<Episode>,
}
#[derive(Deserialize)]
struct Episode {
    episode_number: u32,
    name: Option<String>,
    air_date: Option<String>,
}

const BATCH: usize = 6;
fn advance(
    item: &MediaItem,
    stage: Option<Stage>,
    responses: &[HttpResponse],
) -> Result<Outcome<Stage>, String> {
    let mut show = match stage {
        None => {
            if let Some(id) = get_text(&item.properties, "tmdb_id").filter(|v| !v.is_empty()) {
                return Ok(details(
                    id.parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("Invalid TMDB ID")?,
                ));
            }
            return Ok(Outcome::Need {
                requests: vec![request(
                    1,
                    format!("search/tv?query={}", encode(&item.title)),
                )],
                next_state: Stage::Search,
            });
        }
        Some(Stage::Search) => {
            let data: Value = read(responses, 1)?;
            let title = normalize_title(&item.title);
            let mut matches = data["results"]
                .as_array()
                .ok_or("Missing TMDB results")?
                .iter()
                .filter(|row| {
                    ["name", "original_name"]
                        .iter()
                        .any(|k| row[k].as_str().is_some_and(|v| normalize_title(v) == title))
                })
                .filter_map(|row| row["id"].as_u64());
            let id = matches
                .next()
                .ok_or("No exact TV match. Set the TMDB ID in Edit and retry.")?;
            if matches.next().is_some() || data["total_pages"].as_u64().unwrap_or(1) > 1 {
                return Err("Ambiguous TV title. Set the TMDB ID in Edit and retry.".into());
            }
            return Ok(details(id));
        }
        Some(Stage::Details(id)) => {
            let data: Value = read(responses, 1)?;
            if data["id"].as_u64() != Some(id) {
                return Err("Unexpected TMDB series ID".into());
            }
            let mut fields = vec![("tmdb_id".to_owned(), id.to_string())];
            for key in ["status", "overview", "first_air_date", "poster_path"] {
                if let Some(v) = data[key].as_str().filter(|v| !v.is_empty()) {
                    fields.push((key.into(), v.into()));
                }
            }
            if let Some(v) = data["external_ids"]["tvdb_id"].as_u64() {
                fields.push(("tvdb_id".into(), v.to_string()));
            }
            for (key, out) in [("networks", "network"), ("genres", "genres")] {
                if let Some(list) = data[key].as_array() {
                    fields.push((
                        out.into(),
                        list.iter()
                            .filter_map(|v| v["name"].as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    ));
                }
            }
            let mut remaining = data["seasons"]
                .as_array()
                .ok_or("Missing TMDB seasons")?
                .iter()
                .filter_map(|s| {
                    s["season_number"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                })
                .collect::<Vec<_>>();
            remaining.sort_unstable();
            remaining.dedup();
            if remaining.len() > 7 * BATCH {
                return Err("Series exceeds the 42-season refresh limit".into());
            }
            Series {
                id,
                fields,
                remaining,
                batches: vec![],
            }
        }
        Some(Stage::Seasons(mut show)) => {
            for n in show.remaining.drain(..BATCH.min(show.remaining.len())) {
                let season: Season = read(responses, n + 1)?;
                if season.season_number != n {
                    return Err("Unexpected TMDB season".into());
                }
                let entries = season
                    .episodes
                    .into_iter()
                    .map(|ep| ([n, ep.episode_number], ep.name, ep.air_date))
                    .collect::<Vec<_>>();
                for chunk in entries.chunks(100) {
                    show.batches
                        .push(serde_json::to_string(chunk).map_err(|e| e.to_string())?);
                }
            }
            show
        }
    };
    if show.remaining.is_empty() {
        let mut props = PropertyBuilder::new();
        for (key, value) in show.fields.drain(..) {
            props = props.text(key, value);
        }
        return Ok(Outcome::Done(
            props.strings("entity_metadata", show.batches).build(),
        ));
    }
    let requests = show
        .remaining
        .iter()
        .take(BATCH)
        .map(|n| request(n + 1, format!("tv/{}/season/{n}", show.id)))
        .collect();
    Ok(Outcome::Need {
        requests,
        next_state: Stage::Seasons(show),
    })
}

pub(super) fn step(item: &MediaItem, state: Option<&[u8]>, responses: &[HttpResponse]) -> Step {
    EnrichState::run_stage(state, responses, |stage, resps| {
        advance(item, stage, resps).unwrap_or_else(Outcome::Failed)
    })
}
