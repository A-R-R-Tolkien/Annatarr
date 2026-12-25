//! SABnzbd API client implementing [`ClientReader`] and [`Downloader`].

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;

use crate::clients::{ClientItem, ClientItemState, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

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
    storage: Option<String>,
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

fn parse_queue(body: &str) -> Result<Vec<ClientItem>> {
    let parsed: SabQueueWrapper =
        serde_json::from_str(body).context("invalid SABnzbd queue JSON")?;
    parsed
        .queue
        .slots
        .into_iter()
        .map(|s| {
            ensure!(!s.nzo_id.trim().is_empty(), "invalid downloader item");
            let pct = s.percentage.parse::<f32>().unwrap_or(0.0) / 100.0;
            ensure!(pct.is_finite(), "invalid downloader item");
            let state = match s.status.to_ascii_lowercase().as_str() {
                "paused" => ClientItemState::Paused,
                "queued" => ClientItemState::Queued,
                _ => ClientItemState::Downloading,
            };
            Ok(ClientItem {
                content_path: None,
                client_type: "sabnzbd".into(),
                client_ref: s.nzo_id,
                title: s.filename,
                state,
                progress: pct.clamp(0.0, 1.0),
            })
        })
        .collect()
}

fn parse_history(body: &str) -> Result<Vec<ClientItem>> {
    let parsed: SabHistoryWrapper =
        serde_json::from_str(body).context("invalid SABnzbd history JSON")?;
    parsed
        .history
        .slots
        .into_iter()
        .map(|s| {
            ensure!(!s.nzo_id.trim().is_empty(), "invalid downloader item");
            let state = match s.status.to_ascii_lowercase().as_str() {
                "failed" | "aborted" => ClientItemState::Failed,
                "completed" => ClientItemState::Completed,
                _ => ClientItemState::Downloading,
            };
            Ok(ClientItem {
                content_path: s.storage.map(PathBuf::from),
                client_type: "sabnzbd".into(),
                client_ref: s.nzo_id,
                title: s.name,
                state,
                progress: 1.0,
            })
        })
        .collect()
}

fn parse_receipt(body: &str) -> Result<String> {
    let parsed: SabAddResponse =
        serde_json::from_str(body).context("invalid SABnzbd addfile response JSON")?;
    if !parsed.status {
        bail!(
            "SABnzbd rejected NZB: {}",
            parsed.error.as_deref().unwrap_or("unknown error")
        );
    }
    parsed
        .nzo_ids
        .into_iter()
        .next()
        .filter(|s| !s.trim().is_empty())
        .context("SABnzbd returned no job ID. Check its queue before retrying")
}

/// SABnzbd JSON API client.
#[derive(Clone)]
pub struct SabnzbdClient {
    base_url: String,
    api_key: SecretString,
    http: LocalClientHttp,
    category: Option<String>,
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

    fn api_url(&self, path: &str) -> String {
        format!(
            "{}{path}",
            self.base_url.strip_suffix("/api").unwrap_or(&self.base_url)
        )
    }

    async fn read(&self, mode: &str) -> Result<String> {
        let (status, text) = self
            .http
            .get_text(
                &self.api_url("/api"),
                &[
                    ("mode", mode),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
            )
            .await
            .with_context(|| format!("SABnzbd {mode} request failed"))?;
        if !(200..300).contains(&status) {
            bail!("SABnzbd {mode} returned HTTP {status}");
        }
        Ok(text)
    }
}

#[async_trait]
impl ClientReader for SabnzbdClient {
    fn client_type(&self) -> &str {
        "sabnzbd"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        parse_queue(&self.read("queue").await?)
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        parse_history(&self.read("history").await?)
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
                &self.api_url("/api"),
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

        let reference = parse_receipt(&text)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Query, routing::post};
    use std::collections::HashMap;
    use std::path::Path;

    #[test]
    fn parses_queue_history_and_receipt() -> Result<()> {
        let queue = parse_queue(
            r#"{"queue":{"slots":[{"nzo_id":"a","filename":"one","percentage":"25","status":"Queued"}]}}"#,
        )?;
        assert_eq!(queue[0].progress, 0.25);
        assert_eq!(queue[0].state, ClientItemState::Queued);
        let history = parse_history(
            r#"{"history":{"slots":[{"nzo_id":"b","name":"two","storage":"/data/two","status":"Completed"}]}}"#,
        )?;
        assert_eq!(history[0].state, ClientItemState::Completed);
        assert_eq!(
            history[0].content_path.as_deref(),
            Some(Path::new("/data/two"))
        );
        assert!(parse_queue("invalid").is_err());
        assert!(parse_receipt(r#"{"status":true}"#).is_err());
        assert!(parse_receipt(r#"{"status":false,"error":"rejected"}"#).is_err());
        assert_eq!(
            parse_receipt(r#"{"status":true,"nzo_ids":["123"]}"#)?,
            "123"
        );
        Ok(())
    }

    #[tokio::test]
    async fn submits_nzb_with_category() -> Result<()> {
        let server = Router::new().route(
            "/sab/api",
            post(
                |Query(params): Query<HashMap<String, String>>, body: String| async move {
                    if params["apikey"] == "secret"
                        && params["mode"] == "addfile"
                        && body.contains("name=\"nzbfile\"")
                        && body.contains("<nzb/>")
                        && body.contains("name=\"cat\"\r\n\r\nmovies")
                    {
                        r#"{"status":true,"nzo_ids":["job"]}"#
                    } else {
                        r#"{"status":false}"#
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let sab = SabnzbdClient::new(format!("{base}/sab/api"), SecretString::new("secret"))?
            .with_category(Some("movies".into()));
        let job = sab
            .add(GrabPayload::Nzb {
                filename: "foo.nzb".into(),
                bytes: b"<nzb/>".to_vec(),
            })
            .await?;
        assert_eq!(job.reference, "job");
        task.abort();
        Ok(())
    }
}
