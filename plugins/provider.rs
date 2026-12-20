//! Shared, credential-free request construction for the bundled metadata adapters.
use annatarr_plugin_sdk::{
    EnrichStageOutcome as Outcome, HttpRequest, HttpResponse, MediaItem, get_text,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub enum Stage {
    Search,
    Details(u64),
}

pub fn lookup(url: String, stage: Stage) -> Outcome<Stage> {
    Outcome::Need {
        requests: vec![HttpRequest {
            id: 1,
            url,
            headers: vec![
                ("Accept".into(), "application/json".into()),
                (
                    "User-Agent".into(),
                    concat!("Annatarr/", env!("CARGO_PKG_VERSION")).into(),
                ),
            ],
            credential: None,
        }],
        next_state: stage,
    }
}

pub fn parse<T: serde::de::DeserializeOwned>(responses: &[HttpResponse]) -> Result<T, String> {
    let r = responses
        .iter()
        .find(|r| r.id == 1)
        .ok_or("Missing provider response")?;
    if r.error.is_some() || r.status != 200 {
        return Err(format!(
            "Metadata request failed (status {}). Check the selected provider, ID and network grants.",
            r.status
        ));
    }
    serde_json::from_slice(&r.body).map_err(|_| "Invalid metadata response".into())
}

pub fn saved_id(item: &MediaItem, key: &str) -> Result<Option<u64>, String> {
    get_text(&item.properties, key)
        .filter(|s| !s.is_empty())
        .map(|v| {
            v.parse::<u64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| format!("Invalid {key}"))
        })
        .transpose()
}

pub fn unique(mut ids: impl Iterator<Item = u64>, label: &str) -> Result<u64, String> {
    match (ids.next(), ids.next()) {
        (Some(id), None) if id > 0 => Ok(id),
        _ => Err(format!(
            "No unique match. Set the {label} ID in Edit and retry."
        )),
    }
}

pub fn origin(custom: bool, host: &str) -> String {
    format!(
        "https://{}",
        if custom {
            "metadata-proxy.invalid"
        } else {
            host
        }
    )
}
