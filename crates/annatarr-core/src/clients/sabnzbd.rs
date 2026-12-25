//! SABnzbd API client implementing [`ClientReader`] and [`Downloader`].

use super::component::{Operation, SAB};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use crate::clients::{ClientItem, ClientReader, ClientRef, Downloader};
use crate::http::{GrabPayload, LocalClientHttp};
use crate::secrets::SecretString;

use std::path::PathBuf;

/// SABnzbd JSON API client.
#[derive(Clone)]
pub struct SabnzbdClient {
    base_url: String,
    api_key: SecretString,
    http: LocalClientHttp,
    category: Option<String>,
    plugins_dir: Option<PathBuf>,
}

impl SabnzbdClient {
    /// Creates a new SABnzbd API client.
    pub fn new(base_url: String, api_key: SecretString) -> Result<Self> {
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            http: LocalClientHttp::new()?,
            category: None,
            plugins_dir: None,
        })
    }

    /// Configures the directory searched first for the downloader WASM component.
    pub fn with_plugins_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.plugins_dir = Some(dir.into());
        self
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

    async fn read(&self, action: Operation) -> Result<Vec<ClientItem>> {
        let plan = SAB.plan(self.plugins_dir.as_deref(), action).await?;
        let mode = plan.mode.context("missing SABnzbd mode")?;
        let (status, text) = self
            .http
            .get_text(
                &self.api_url(&plan.path),
                &[
                    ("mode", &mode),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
            )
            .await
            .with_context(|| format!("SABnzbd {mode} request failed"))?;
        if !(200..300).contains(&status) {
            bail!("SABnzbd {mode} returned HTTP {status}");
        }
        SAB.items(self.plugins_dir.as_deref(), action, text).await
    }
}

#[async_trait]
impl ClientReader for SabnzbdClient {
    fn client_type(&self) -> &str {
        "sabnzbd"
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        self.read(Operation::Queue).await
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        self.read(Operation::History).await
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

        let plan = SAB.plan(self.plugins_dir.as_deref(), Operation::Nzb).await?;
        let category_field = plan.category_field.context("missing category field")?;
        let (status, text) = self
            .http
            .post_multipart_file(
                &self.api_url(&plan.path),
                &[
                    ("mode", &plan.mode.context("missing SABnzbd mode")?),
                    ("output", "json"),
                    ("apikey", self.api_key.expose()),
                ],
                &plan.payload_field.context("missing payload field")?,
                filename,
                bytes,
                self.category
                    .iter()
                    .map(|cat| (category_field.clone(), cat.clone()))
                    .collect(),
            )
            .await
            .context("SABnzbd addfile upload failed")?;

        if !(200..300).contains(&status) {
            bail!("SABnzbd addfile returned HTTP {status}");
        }

        let reference = SAB
            .receipt(self.plugins_dir.as_deref(), text)
            .await?
            .filter(|s| !s.trim().is_empty())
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
