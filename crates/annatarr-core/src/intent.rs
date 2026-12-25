//! Host-owned requests. Plugins supply capabilities, never executable routes.
//! Each request has one response type, including at the CLI/API boundary.

use crate::db::{Database, MediaItemRow};
use crate::http::SafeHttpFetcher;
use crate::plugin::{EffectivePolicy, LoadedPlugin, PluginRuntime, discovery, sidecar};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use sidecar::{Provider, SidecarFetchReport};

pub struct Dispatcher<'a> {
    db: &'a Database,
    runtime: &'a dyn PluginRuntime,
    fetcher: &'a SafeHttpFetcher,
    priority: &'a [String],
}

#[async_trait]
pub trait Intent: Send {
    type Output: Send;
    const NAME: &'static str;
    async fn execute(self, host: &Dispatcher<'_>) -> Result<Self::Output>;
}

impl<'a> Dispatcher<'a> {
    pub fn new(
        db: &'a Database,
        runtime: &'a dyn PluginRuntime,
        fetcher: &'a SafeHttpFetcher,
        priority: &'a [String],
    ) -> Self {
        Self {
            db,
            runtime,
            fetcher,
            priority,
        }
    }

    #[tracing::instrument(skip_all, fields(intent = I::NAME))]
    pub async fn dispatch<I: Intent>(&self, request: I) -> Result<I::Output> {
        let started = std::time::Instant::now();
        let result = request.execute(self).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if result.is_err() {
            tracing::warn!(elapsed_ms, "intent failed");
        } else {
            tracing::debug!(elapsed_ms, "intent completed");
        }
        result
    }

    fn owner(&self, row: &MediaItemRow) -> Option<(LoadedPlugin, EffectivePolicy)> {
        self.runtime
            .get_loaded(&row.plugin_name)
            .filter(|(loaded, _)| loaded.schema.media_type == row.media_type)
    }

    fn providers(&self, media_type: &str, filter: Option<&str>) -> Result<Vec<Provider>> {
        if filter == Some("embedded") {
            return Ok(Vec::new());
        }
        let mut providers: Vec<_> = self
            .runtime
            .sidecar_providers()
            .into_iter()
            .filter(|p| {
                filter.is_none_or(|name| name == p.plugin) && p.supports_subtitles(media_type)
            })
            .collect();
        if let Some(name) = filter {
            ensure!(
                !providers.is_empty(),
                "no active sidecar plugin '{name}' supports media type '{media_type}'"
            );
        }
        // Stable sort retains registration order for unranked providers.
        providers.sort_by_key(|p| {
            self.priority
                .iter()
                .position(|name| name == &p.plugin)
                .unwrap_or(usize::MAX)
        });
        Ok(providers)
    }

    async fn subtitles_for_file(
        &self,
        file_id: i64,
        req: &FetchSubtitles<'_>,
        expected_owner: Option<(&str, u64)>,
    ) -> Result<Vec<SidecarFetchReport>> {
        let ctx = self
            .db
            .get_library_file_media_context(file_id)
            .await?
            .with_context(|| format!("library file {file_id} not found or not linked to media"))?;
        let Some((owner, _)) = self.owner(&ctx.media) else {
            return Ok(Vec::new());
        };
        if ctx.file.plugin_name != owner.name
            || expected_owner
                .is_some_and(|(name, id)| name != owner.name || id != owner.generation.id)
        {
            return Ok(Vec::new());
        }
        let providers = self.providers(&ctx.media.media_type, req.plugin)?;
        if matches!(req.target, Target::Imported(_)) && providers.is_empty() {
            return Ok(Vec::new());
        }
        let plan = sidecar::Plan {
            ctx,
            owner: owner.generation,
            providers,
            embedded: req.plugin.is_none() || req.plugin == Some("embedded"),
        };
        sidecar::execute(self.db, self.runtime, self.fetcher, plan, req.languages).await
    }
}

pub struct RefreshMetadata(pub i64);

#[async_trait]
impl Intent for RefreshMetadata {
    type Output = MediaItemRow;
    const NAME: &'static str = "metadata.enrich";

    async fn execute(self, host: &Dispatcher<'_>) -> Result<Self::Output> {
        let row = host
            .db
            .get_media_item(self.0)
            .await?
            .with_context(|| format!("media item {} not found", self.0))?;
        let (owner, policy) = host.owner(&row).with_context(|| {
            format!(
                "plugin '{}' is not loaded, disabled or incompatible",
                row.plugin_name
            )
        })?;
        if !owner.enrich_enabled || policy.max_rounds == 0 {
            tracing::debug!(media_id = row.id, plugin = %owner.name, "no effective enrichment grants");
            return Ok(row);
        }
        tracing::debug!(media_id = row.id, plugin = %owner.name, "selected metadata owner");
        crate::enrich::execute(host.db, host.runtime, host.fetcher, row, owner, policy).await
    }
}

pub struct BrowseFeed<'a> {
    pub plugin: &'a str,
    pub feed: &'a str,
    pub page: u32,
}

#[async_trait]
impl Intent for BrowseFeed<'_> {
    type Output = discovery::Page;
    const NAME: &'static str = "discovery.browse";

    async fn execute(self, host: &Dispatcher<'_>) -> Result<Self::Output> {
        ensure!((1..=10000).contains(&self.page), "Invalid page");
        let source = host
            .runtime
            .discovery_sources()
            .into_iter()
            .find(|s| s.plugin == self.plugin && s.feed.id == self.feed)
            .context("Unknown discovery feed")?;
        tracing::debug!(
            plugin = self.plugin,
            feed = self.feed,
            page = self.page,
            "selected discovery feed"
        );
        discovery::fetch(host.runtime, host.fetcher, &source, self.page).await
    }
}

#[derive(Clone, Copy)]
pub enum Target {
    Media(i64),
    File(i64),
    /// Automatic extraction runs only when an eligible provider exists.
    Imported(i64),
}

pub struct FetchSubtitles<'a> {
    pub target: Target,
    pub plugin: Option<&'a str>,
    pub languages: &'a [String],
}

#[async_trait]
impl Intent for FetchSubtitles<'_> {
    type Output = Vec<SidecarFetchReport>;
    const NAME: &'static str = "sidecar.fetch";

    async fn execute(self, host: &Dispatcher<'_>) -> Result<Self::Output> {
        let reports = match self.target {
            Target::File(id) | Target::Imported(id) => {
                host.subtitles_for_file(id, &self, None).await?
            }
            Target::Media(id) => {
                let Some(row) = host.db.get_media_item(id).await? else {
                    return Ok(Vec::new());
                };
                let Some((owner, _)) = host.owner(&row) else {
                    return Ok(Vec::new());
                };
                let mut reports = Vec::new();
                for file in host.db.list_library_file_ids_for_media(id).await? {
                    let job = host.subtitles_for_file(
                        file,
                        &self,
                        Some((&owner.name, owner.generation.id)),
                    );
                    reports.extend(owner.generation.run(job).await?);
                }
                reports
            }
        };
        for report in &reports {
            tracing::info!(file_id = report.file_id, provider = %report.plugin, outcome = %report.status, "subtitle attempt");
        }
        Ok(reports)
    }
}
