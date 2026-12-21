//! qBittorrent WebUI v2 client implementing [`ClientReader`] and [`Downloader`].

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
mod identity;
use identity::{magnet_hash, torrent_hash};

use crate::clients::{ClientItem, ClientItemState, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

/// qBittorrent API client using cookie-authenticated WebUI v2 endpoints.
#[derive(Clone)]
pub struct QbittorrentClient {
    base_url: String,
    username: String,
    password: SecretString,
    http: LocalClientHttp,
}

#[derive(Debug, Deserialize)]
struct QbitTorrentInfo {
    content_path: Option<std::path::PathBuf>,
    hash: String,
    name: String,
    state: String,
    #[serde(default)]
    progress: f32,
}

impl QbittorrentClient {
    /// Creates a new qBittorrent client.
    pub fn new(base_url: String, username: String, password: SecretString) -> Result<Self> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            username,
            password,
            http: LocalClientHttp::new()?,
        })
    }

    async fn ensure_login(&self) -> Result<()> {
        let login_url = format!("{}/api/v2/auth/login", self.base_url);
        tracing::debug!(base_url = %self.base_url, "authenticating with qBittorrent");
        let (status, body) = self
            .http
            .post_form(
                &login_url,
                &[
                    ("username", self.username.as_str()),
                    ("password", self.password.expose()),
                ],
            )
            .await
            .context("qBittorrent login request failed")?;
        if !(200..300).contains(&status) || body.trim() == "Fails." {
            tracing::warn!(status, "qBittorrent authentication failed");
            bail!("qBittorrent authentication failed (HTTP {status})");
        }
        Ok(())
    }

    async fn fetch_all_torrents(&self) -> Result<Vec<QbitTorrentInfo>> {
        self.ensure_login().await?;
        let url = format!("{}/api/v2/torrents/info", self.base_url);
        let (status, text) = self
            .http
            .get_text(&url, &[])
            .await
            .context("qBittorrent torrents/info request failed")?;
        if !(200..300).contains(&status) {
            bail!("qBittorrent torrents/info returned HTTP {status}");
        }
        let items: Vec<QbitTorrentInfo> =
            serde_json::from_str(&text).context("invalid qBittorrent torrents/info JSON")?;
        tracing::debug!(torrents = items.len(), "fetched qBittorrent torrents");
        Ok(items)
    }
}

fn map_qbit_state(raw: &str, progress: f32) -> ClientItemState {
    match raw {
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" | "checkingUP" | "pausedUP"
        | "stoppedUP" => ClientItemState::Completed,
        "error" | "missingFiles" => ClientItemState::Failed,
        "pausedDL" | "stoppedDL" => ClientItemState::Paused,
        "queuedDL" => ClientItemState::Queued,
        _ if progress >= 1.0 => ClientItemState::Completed,
        _ => ClientItemState::Downloading,
    }
}

#[async_trait]
impl ClientReader for QbittorrentClient {
    fn client_type(&self) -> &str {
        "qbittorrent"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        let all = self.fetch_all_torrents().await?;
        Ok(all
            .into_iter()
            .filter_map(|t| {
                let state = map_qbit_state(&t.state, t.progress);
                if state != ClientItemState::Completed {
                    Some(ClientItem {
                        content_path: t.content_path,
                        client_type: "qbittorrent".to_owned(),
                        client_ref: t.hash.to_ascii_lowercase(),
                        title: t.name,
                        state,
                        progress: t.progress,
                    })
                } else {
                    None
                }
            })
            .collect())
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        let all = self.fetch_all_torrents().await?;
        Ok(all
            .into_iter()
            .filter_map(|t| {
                let state = map_qbit_state(&t.state, t.progress);
                if matches!(state, ClientItemState::Completed | ClientItemState::Failed) {
                    Some(ClientItem {
                        content_path: t.content_path,
                        client_type: "qbittorrent".to_owned(),
                        client_ref: t.hash.to_ascii_lowercase(),
                        title: t.name,
                        state,
                        progress: t.progress,
                    })
                } else {
                    None
                }
            })
            .collect())
    }
}

#[async_trait]
impl Downloader for QbittorrentClient {
    fn client_type(&self) -> &str {
        "qbittorrent"
    }

    fn supports_payload(&self, payload: &GrabPayload) -> bool {
        matches!(
            payload,
            GrabPayload::Magnet(_) | GrabPayload::Torrent { .. }
        )
    }

    async fn add(&self, payload: GrabPayload) -> Result<ClientRef> {
        self.ensure_login().await?;
        let url = format!("{}/api/v2/torrents/add", self.base_url);
        let (kind, reference) = match payload {
            GrabPayload::Magnet(magnet) => {
                let hash = magnet_hash(&magnet)?;
                let (status, body) = self
                    .http
                    .post_form(&url, &[("urls", magnet.as_str())])
                    .await?;
                if !(200..300).contains(&status) || body.trim() == "Fails." {
                    bail!("qBittorrent failed to add magnet (HTTP {status})");
                }
                ("magnet", hash)
            }
            GrabPayload::Torrent { filename, bytes } => {
                let hash = torrent_hash(&bytes)?;
                let (status, body) = self
                    .http
                    .post_multipart_file(&url, &[], "torrents", filename, bytes, Vec::new())
                    .await?;
                if !(200..300).contains(&status) || body.trim() == "Fails." {
                    bail!("qBittorrent failed to add torrent file (HTTP {status})");
                }
                ("torrent", hash)
            }
            GrabPayload::Nzb { .. } => {
                bail!("qBittorrent does not support NZB payloads")
            }
        };

        tracing::debug!(kind, hash = %reference, "added payload to qBittorrent");
        Ok(ClientRef {
            client_type: "qbittorrent".to_owned(),
            reference,
        })
    }
}
