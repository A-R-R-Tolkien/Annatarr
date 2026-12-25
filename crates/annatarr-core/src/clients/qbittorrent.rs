//! qBittorrent WebUI v2 client implementing [`ClientReader`] and [`Downloader`].

use super::component::{Operation, QBIT};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
mod identity;
use identity::{magnet_hash, torrent_hash};

use crate::clients::{ClientItem, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

use std::path::PathBuf;

/// qBittorrent API client using cookie-authenticated WebUI v2 endpoints.
#[derive(Clone)]
pub struct QbittorrentClient {
    base_url: String,
    username: String,
    password: SecretString,
    http: LocalClientHttp,
    plugins_dir: Option<PathBuf>,
}

impl QbittorrentClient {
    /// Creates a new qBittorrent client.
    pub fn new(base_url: String, username: String, password: SecretString) -> Result<Self> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            username,
            password,
            http: LocalClientHttp::new()?,
            plugins_dir: None,
        })
    }

    /// Configures the directory searched first for the downloader WASM component.
    pub fn with_plugins_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.plugins_dir = Some(dir.into());
        self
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

    async fn read(&self, action: Operation) -> Result<Vec<ClientItem>> {
        let plan = QBIT.plan(self.plugins_dir.as_deref(), action).await?;
        self.ensure_login().await?;
        let url = format!("{}{}", self.base_url, plan.path);
        let (status, text) = self
            .http
            .get_text(&url, &[])
            .await
            .context("qBittorrent torrents/info request failed")?;
        if !(200..300).contains(&status) {
            bail!("qBittorrent torrents/info returned HTTP {status}");
        }
        QBIT.items(self.plugins_dir.as_deref(), action, text).await
    }
}

#[async_trait]
impl ClientReader for QbittorrentClient {
    fn client_type(&self) -> &str {
        "qbittorrent"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        self.read(Operation::Queue).await
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        self.read(Operation::History).await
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
        let (action, reference) = match &payload {
            GrabPayload::Magnet(m) => (Operation::Magnet, magnet_hash(m)?),
            GrabPayload::Torrent { bytes, .. } => (Operation::Torrent, torrent_hash(bytes)?),
            GrabPayload::Nzb { .. } => bail!("qBittorrent does not support NZB payloads"),
        };
        let plan = QBIT.plan(self.plugins_dir.as_deref(), action).await?;
        let field = plan.payload_field.context("missing payload field")?;
        self.ensure_login().await?;
        let url = format!("{}{}", self.base_url, plan.path);
        let (status, body) = match payload {
            GrabPayload::Magnet(m) => self.http.post_form(&url, &[(&field, &m)]).await?,
            GrabPayload::Torrent { filename, bytes } => {
                self.http
                    .post_multipart_file(&url, &[], &field, filename, bytes, Vec::new())
                    .await?
            }
            GrabPayload::Nzb { .. } => unreachable!(),
        };
        if !(200..300).contains(&status) {
            bail!("qBittorrent failed to add payload (HTTP {status})");
        }
        QBIT.receipt(self.plugins_dir.as_deref(), body).await?;
        Ok(ClientRef {
            client_type: "qbittorrent".into(),
            reference,
        })
    }
}
