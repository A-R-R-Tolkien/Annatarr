//! SABnzbd API client implementing [`ClientReader`] and [`Downloader`].

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;

use crate::clients::{ClientItem, ClientItemState, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

/// SABnzbd JSON API client.
#[derive(Clone)]
pub struct SabnzbdClient {
    base_url: String,
    api_key: SecretString,
    http: LocalClientHttp,
    category: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SabQueueWrapper {
    queue: SabQueueBody,
}

#[derive(Debug, Deserialize)]
struct SabQueueBody {
    #[serde(default)]
    slots: Vec<SabQueueSlot>,
}

#[derive(Debug, Deserialize)]
struct SabQueueSlot {
    nzo_id: String,
    filename: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    percentage: String,
}

#[derive(Debug, Deserialize)]
struct SabHistoryWrapper {
    history: SabHistoryBody,
}

#[derive(Debug, Deserialize)]
struct SabHistoryBody {
    #[serde(default)]
    slots: Vec<SabHistorySlot>,
}

#[derive(Debug, Deserialize)]
struct SabHistorySlot {
    storage: Option<std::path::PathBuf>,
    nzo_id: String,
    name: String,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Deserialize)]
struct SabAddResponse {
    #[serde(default)]
    status: bool,
    #[serde(default)]
    nzo_ids: Vec<String>,
    #[serde(default)]
    error: Option<String>,
}

impl SabnzbdClient {
    /// Creates a new SABnzbd API client.
    pub fn new(base_url: String, api_key: SecretString) -> Result<Self> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            http: LocalClientHttp::new()?,
            category: None,
        })
    }

    /// Route uploads to an existing SABnzbd category.
    pub fn with_category(mut self, category: Option<String>) -> Self {
        self.category = category.filter(|s| !s.trim().is_empty());
        self
    }

    fn api_url(&self) -> String {
        format!(
            "{}/api",
            self.base_url.strip_suffix("/api").unwrap_or(&self.base_url)
        )
    }
}

#[async_trait]
impl ClientReader for SabnzbdClient {
    fn client_type(&self) -> &str {
        "sabnzbd"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        let (status, text) = self
            .http
            .get_text(
                &self.api_url(),
                &[
                    ("mode", "queue"),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
            )
            .await
            .context("SABnzbd queue request failed")?;
        if !(200..300).contains(&status) {
            bail!("SABnzbd queue returned HTTP {status}");
        }
        let parsed: SabQueueWrapper =
            serde_json::from_str(&text).context("invalid SABnzbd queue JSON")?;
        tracing::debug!(slots = parsed.queue.slots.len(), "fetched SABnzbd queue");
        Ok(parsed
            .queue
            .slots
            .into_iter()
            .map(|s| {
                let pct = s.percentage.parse::<f32>().unwrap_or(0.0) / 100.0;
                let state = match s.status.to_ascii_lowercase().as_str() {
                    "paused" => ClientItemState::Paused,
                    "queued" => ClientItemState::Queued,
                    _ => ClientItemState::Downloading,
                };
                ClientItem {
                    content_path: None,
                    client_type: "sabnzbd".to_owned(),
                    client_ref: s.nzo_id,
                    title: s.filename,
                    state,
                    progress: pct.clamp(0.0, 1.0),
                }
            })
            .collect())
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        let (status, text) = self
            .http
            .get_text(
                &self.api_url(),
                &[
                    ("mode", "history"),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
            )
            .await
            .context("SABnzbd history request failed")?;
        if !(200..300).contains(&status) {
            bail!("SABnzbd history returned HTTP {status}");
        }
        let parsed: SabHistoryWrapper =
            serde_json::from_str(&text).context("invalid SABnzbd history JSON")?;
        tracing::debug!(slots = parsed.history.slots.len(), "fetched SABnzbd history");
        Ok(parsed
            .history
            .slots
            .into_iter()
            .map(|s| {
                let state = match s.status.to_ascii_lowercase().as_str() {
                    "failed" | "aborted" => ClientItemState::Failed,
                    "completed" => ClientItemState::Completed,
                    _ => ClientItemState::Downloading,
                };
                ClientItem {
                    content_path: s.storage,
                    client_type: "sabnzbd".to_owned(),
                    client_ref: s.nzo_id,
                    title: s.name,
                    state,
                    progress: 1.0,
                }
            })
            .collect())
    }
}

#[async_trait]
impl Downloader for SabnzbdClient {
    fn client_type(&self) -> &str {
        "sabnzbd"
    }

    fn supports_payload(&self, payload: &GrabPayload) -> bool {
        matches!(payload, GrabPayload::Nzb { .. })
    }

    async fn add(&self, payload: GrabPayload) -> Result<ClientRef> {
        let GrabPayload::Nzb { filename, bytes } = payload else {
            bail!("SABnzbd only accepts NZB payloads");
        };

        let (status, text) = self
            .http
            .post_multipart_file(
                &self.api_url(),
                &[
                    ("mode", "addfile"),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
                "nzbfile",
                filename,
                bytes,
                self.category
                    .iter()
                    .map(|cat| ("cat".to_owned(), cat.clone()))
                    .collect(),
            )
            .await
            .context("SABnzbd addfile upload failed")?;

        if !(200..300).contains(&status) {
            bail!("SABnzbd addfile returned HTTP {status}");
        }

        let parsed: SabAddResponse =
            serde_json::from_str(&text).context("invalid SABnzbd addfile response JSON")?;
        if !parsed.status {
            bail!(
                "SABnzbd rejected NZB: {}",
                parsed.error.as_deref().unwrap_or("unknown error")
            );
        }

        let reference = parsed
            .nzo_ids
            .into_iter()
            .next()
            .filter(|id| !id.trim().is_empty())
            .context("SABnzbd returned no job ID. Check its queue before retrying")?;

        tracing::debug!(
            nzo_id = %reference,
            category = ?self.category,
            "added NZB to SABnzbd"
        );
        Ok(ClientRef {
            client_type: "sabnzbd".to_owned(),
            reference,
        })
    }
}
