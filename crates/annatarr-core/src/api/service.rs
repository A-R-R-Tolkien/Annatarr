//! Transport-agnostic core API service shared by Unix socket, HTTP, and CLI.

pub mod connections;
pub mod search;
pub mod seerr;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::clients::{ClientItem, ClientReader};
use crate::config::{Config, LibraryConfig};
pub use crate::db::{
    AddCollectionItemRequest, CollectionRecord, CreateCollectionRequest, UpdateCollectionRequest,
};
use crate::db::{
    CandidateRow, Database, DefinitionRow, FileEventRow, GrabRow, LibraryView, MediaItemRow,
    ReleaseRow,
};
use crate::intent::{BrowseFeed, Dispatcher, FetchSubtitles, RefreshMetadata, Target};
use crate::feeds::{poll_feed, release_row_to_entry};
use crate::grab::Grabber;
use crate::http::SafeHttpFetcher;
use crate::indexers::reload_definitions;
use crate::library_scan::{
    DiscoveredFileView, WatcherCommand, add_discovered_file_to_media,
    import_discovered_for_library, list_discovered_files, scan_library_dir,
};
use crate::metadata::{self, TmdbResult, TmdbStatus};
use crate::pipeline::{Pipeline, PipelineSummary};
use crate::plugin::{
    LoadedPlugin, PluginManifest, PluginRuntime, PluginStatus, VerdictAction,
    validate_item_properties_json,
};
use crate::plugin::PluginType;
use crate::secrets::SecretString;

/// Per-plugin update status returned by plugin update endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginUpdateInfo {
    /// Role advertised by the signed catalog.
    #[serde(default)]
    pub plugin_type: PluginType,
    /// Plugin name from the signed catalog.
    pub name: String,
    /// Whether this plugin appears in `config.toml`.
    pub configured: bool,
    /// Whether this plugin is enabled in `config.toml`.
    pub enabled: bool,
    /// Currently installed/loaded version, if known.
    pub installed_version: Option<String>,
    /// Version advertised in the signed catalog.
    pub available_version: String,
    /// Status string (`current`, `update available`, `missing`, `not configured`, `disabled`, or error).
    pub status: String,
    /// Whether the Web UI/API can apply an update and hot-reload it now.
    pub can_update: bool,
    /// Whether this plugin is managed in SQLite rather than `config.toml`.
    #[serde(default)]
    pub managed: bool,
    /// Whether the Web UI/API can install and enable this plugin right now.
    #[serde(default)]
    pub can_install: bool,
    /// Whether this managed plugin can be disabled from the Web UI/API.
    #[serde(default)]
    pub can_disable: bool,
    /// Outbound HTTPS hostnames requested by the plugin's `plugin.toml`.
    #[serde(default)]
    pub requested_hosts: Vec<String>,
    /// Credential names declared by the plugin's `plugin.toml`.
    #[serde(default)]
    pub requested_credentials: Vec<String>,
    /// Short description from the plugin's `plugin.toml`.
    #[serde(default)]
    pub description: String,
    /// Optional author from the plugin's `plugin.toml`.
    #[serde(default)]
    pub author: String,
    /// Whether this plugin comes from the official signed catalog key.
    #[serde(default)]
    pub official: bool,
}

/// Request payload for `POST /api/v1/plugins/{name}/install`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallPluginRequest {
    /// Operator-approved subset of the manifest's requested outbound HTTP hostnames.
    #[serde(default)]
    pub approved_hosts: Vec<String>,
    /// Allow reinstalling a plugin that differs at the same version (dev builds only).
    #[serde(default)]
    pub force: bool,
}

/// Cached or freshly checked signed plugin update snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginUpdatesSnapshot {
    /// RFC 3339 timestamp of the last check, if one has occurred.
    pub checked_at: Option<String>,
    /// Catalog entries joined with configured/loaded plugin state.
    pub plugins: Vec<PluginUpdateInfo>,
}

/// Result of installing and hot-reloading a signed plugin update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginUpdateResult {
    /// Plugin name.
    pub name: String,
    /// Version now active in the runtime.
    pub version: String,
    /// Installed `.wasm` path under the managed plugins directory.
    pub installed_path: String,
    /// Whether the runtime hot-reloaded the updated plugin in place.
    pub reloaded: bool,
    /// Whether `config.toml` points at a different path than the managed install path.
    pub config_path_differs: bool,
}

/// Failure record for one plugin during a bulk update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginUpdateFailure {
    /// Plugin name.
    pub name: String,
    /// Human-readable error message.
    pub error: String,
}

/// Result of updating all eligible plugins from the signed catalog.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginUpdateAllResult {
    /// Successfully updated and hot-reloaded plugins.
    pub updated: Vec<PluginUpdateResult>,
    /// Plugins that failed to update.
    pub failed: Vec<PluginUpdateFailure>,
}

/// Health response returned by `/api/v1/health`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    /// Always `true` when the API service is responding.
    pub ok: bool,
    /// Whether `app.dry_run` is enabled.
    pub dry_run: bool,
}

/// Request payload for `POST /api/v1/media`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMediaRequest {
    /// Owning plugin name.
    pub plugin_name: String,
    /// Display title.
    pub title: String,
    /// Monitored flag (default `true`).
    #[serde(default = "default_true")]
    pub monitored: bool,
    /// JSON object of schema-validated properties.
    #[serde(default = "default_empty_object")]
    pub properties: serde_json::Value,
    /// Optionally run sans-IO enrichment immediately on creation.
    #[serde(default)]
    pub enrich: bool,
}

/// Request payload for `PUT /api/v1/media/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateMediaRequest {
    /// Updated title.
    pub title: String,
    /// Updated monitored flag.
    pub monitored: bool,
    /// Updated schema-validated properties JSON object.
    pub properties: serde_json::Value,
}

/// Request payload for `POST /api/v1/feeds/poll`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PollRequest {
    /// Optional feed or indexer name filter.
    pub name: Option<String>,
}

/// Response payload for `POST /api/v1/feeds/poll`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollResponse {
    /// Number of newly inserted releases across polled sources.
    pub entries_new: usize,
    /// Aggregated pipeline evaluation/grab counts.
    pub pipeline: PipelineSummary,
}

/// Enriched view of a candidate row for CLI and Web UI display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateView {
    /// Underlying candidate database row.
    #[serde(flatten)]
    pub candidate: CandidateRow,
    /// Joined release title.
    pub release_title: Option<String>,
    /// Joined release indexer.
    pub release_indexer: Option<String>,
    /// Joined media item title.
    pub media_title: Option<String>,
}

/// Enriched view of a grab row for CLI and Web UI display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrabView {
    /// Underlying grab database row.
    #[serde(flatten)]
    pub grab: GrabRow,
    /// Joined release title.
    pub release_title: Option<String>,
    /// Joined media item title.
    pub media_title: Option<String>,
}

/// Live client queue + latest snapshots response for `/api/v1/queue`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueSnapshotResponse {
    /// Active queue items across enabled clients.
    pub queue: Vec<ClientItem>,
    /// Historical items across enabled clients.
    pub history: Vec<ClientItem>,
}

/// Dashboard counters from the local catalog. No external requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySummary {
    #[serde(default)]
    pub has_discovery: bool,
    #[serde(default)]
    pub has_seerr: bool,
    #[serde(default)]
    pub catalogs: Vec<crate::catalog::Catalog>,
    pub counts: BTreeMap<String, i64>,
    pub bytes: i64,
    pub downloads: i64,
}

/// Structured API error body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    /// Human-readable error message.
    pub error: String,
}

/// Request payload for `POST /api/v1/libraries`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateLibraryRequest {
    /// Directory path to observe read-only.
    pub path: String,
    /// Bound plugin name owning this library.
    pub plugin_name: String,
    /// Scan existing files immediately after adding (default `true`).
    #[serde(default = "default_true")]
    pub scan: bool,
}

/// Response payload for `POST /api/v1/libraries/{id}/scan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryScanResponse {
    /// Library primary key.
    pub id: i64,
    /// Total observed files found during scan.
    pub files_observed: usize,
}

/// Response payload for `POST /api/v1/libraries/{id}/import`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryImportResponse {
    /// Library primary key.
    pub id: i64,
    /// Total observed files found during scan.
    pub files_observed: usize,
    /// Number of newly created `media_items` rows.
    pub items_added: usize,
}

/// HTTP-status-paired JSON payload returned by [`ApiService::dispatch`].
pub struct ApiResponse {
    /// HTTP status code (`200`, `201`, `400`, `404`, `500`, etc.).
    pub status: u16,
    /// Serialized JSON response bytes.
    pub body: Vec<u8>,
}

impl ApiResponse {
    fn json<T: Serialize>(status: u16, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self { status, body }
    }

    fn err(status: u16, msg: impl Into<String>) -> Self {
        Self::json(status, &ApiError { error: msg.into() })
    }
}

/// Shared headless API service backing Unix socket, optional HTTP API, and CLI.
pub struct ApiService {
    config: Config,
    db: Database,
    runtime: Arc<dyn PluginRuntime>,
    fetcher: Arc<SafeHttpFetcher>,
    grabber: Arc<Grabber>,
    pipeline: Arc<Pipeline>,
    client_readers: Vec<Arc<dyn ClientReader>>,
    indexer_keys: BTreeMap<String, SecretString>,
    pub(crate) seerr: Option<seerr::Plugin>,
    connections: Mutex<Vec<connections::Saved>>,
    search_cache: Mutex<search::Cache>,
    runtime_settings: std::sync::RwLock<crate::config::RuntimeSettings>,
    settings_lock: tokio::sync::Mutex<()>,
    plugin_secrets: BTreeMap<String, BTreeMap<String, SecretString>>,
    plugin_source: std::sync::RwLock<Option<PathBuf>>,
    plugin_update_lock: tokio::sync::Mutex<()>,
    plugin_updates_cache: Mutex<Option<PluginUpdatesSnapshot>>,
    watcher_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WatcherCommand>>>>,
}

impl ApiService {
    pub fn intents(&self) -> Dispatcher<'_> {
        Dispatcher::new(
            &self.db,
            self.runtime.as_ref(),
            &self.fetcher,
            &self.config.subtitle_priority,
        )
    }

    /// Constructs a new [`ApiService`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        db: Database,
        runtime: Arc<dyn PluginRuntime>,
        fetcher: Arc<SafeHttpFetcher>,
        grabber: Arc<Grabber>,
        pipeline: Arc<Pipeline>,
        client_readers: Vec<Arc<dyn ClientReader>>,
        indexer_keys: BTreeMap<String, SecretString>,
    ) -> Self {
        let initial_runtime = crate::config::RuntimeSettings::from_config(&config);
        Self {
            config,
            db,
            runtime,
            fetcher,
            grabber,
            pipeline,
            client_readers,
            indexer_keys,
            seerr: None,
            connections: Mutex::default(),
            search_cache: Mutex::default(),
            runtime_settings: std::sync::RwLock::new(initial_runtime),
            settings_lock: tokio::sync::Mutex::new(()),
            plugin_secrets: BTreeMap::new(),
            plugin_source: std::sync::RwLock::new(
                std::env::var_os("ANNATARR_PLUGIN_SOURCE").map(PathBuf::from),
            ),
            plugin_update_lock: tokio::sync::Mutex::new(()),
            plugin_updates_cache: Mutex::new(None),
            watcher_tx: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns the active live-editable operational settings.
    pub fn runtime_settings(&self) -> crate::config::RuntimeSettings {
        self.runtime_settings.read().unwrap().clone()
    }

    /// Returns active runtime settings paired with read-only host policy metadata.
    pub fn runtime_settings_view(&self) -> crate::config::RuntimeSettingsView {
        let settings = self.runtime_settings();
        let download_root_configured =
            crate::config::valid_download_root(self.config.imports.download_root.as_deref());
        let download_root = self
            .config
            .imports
            .download_root
            .as_ref()
            .map(|p| p.display().to_string());
        crate::config::RuntimeSettingsView {
            settings,
            download_root_configured,
            download_root,
        }
    }

    pub(crate) fn set_initial_runtime_settings(&self, s: crate::config::RuntimeSettings) {
        self.grabber.set_dry_run(s.dry_run);
        self.pipeline
            .set_max_grabs_per_cycle(s.max_grabs_per_cycle);
        *self.runtime_settings.write().unwrap() = s;
    }

    /// Validates, persists, and applies live operational settings without restarting.
    pub async fn save_runtime_settings(
        &self,
        next: crate::config::RuntimeSettings,
    ) -> Result<crate::config::RuntimeSettingsView> {
        let _guard = self.settings_lock.lock().await;
        anyhow::ensure!(
            (1..=1000).contains(&next.max_grabs_per_cycle),
            "max_grabs_per_cycle must be between 1 and 1000."
        );
        if next.imports_enabled
            && !crate::config::valid_download_root(self.config.imports.download_root.as_deref())
        {
            bail!(
                "Set imports.download_root in config.toml and restart before enabling imports."
            );
        }
        self.db.save_runtime_settings(&next).await?;
        self.grabber.set_dry_run(next.dry_run);
        self.pipeline
            .set_max_grabs_per_cycle(next.max_grabs_per_cycle);
        *self.runtime_settings.write().unwrap() = next;
        Ok(self.runtime_settings_view())
    }

    /// Attaches a live filesystem watcher command channel for runtime library updates.
    pub fn set_watcher_sender(&self, tx: mpsc::UnboundedSender<WatcherCommand>) {
        if let Ok(mut guard) = self.watcher_tx.lock() {
            *guard = Some(tx);
        }
    }

    pub fn tmdb_status(&self) -> Result<TmdbStatus> {
        let consumers = self.runtime.tmdb_consumers();
        Ok(TmdbStatus {
            saved: metadata::read(&self.config.app.data_dir)?.is_some(),
            consumers: consumers
                .iter()
                .map(|(_, display, _)| display.clone())
                .collect(),
            external: consumers
                .into_iter()
                .filter(|(_, _, configured)| *configured)
                .map(|(_, display, _)| display)
                .collect(),
        })
    }

    pub async fn update_tmdb(&self, input: Option<&str>) -> Result<TmdbResult> {
        let _lock = self.settings_lock.lock().await;
        let dir = &self.config.app.data_dir;
        let value = if let Some(raw) = input {
            if self.runtime.tmdb_consumers().is_empty() {
                return Ok(TmdbResult::Disabled);
            }
            let Ok(value) = metadata::credential(raw) else {
                return Ok(TmdbResult::Rejected);
            };
            match self.fetcher.test_tmdb(value.clone()).await {
                200 => Some(value),
                401 | 403 => return Ok(TmdbResult::Rejected),
                _ => return Ok(TmdbResult::Unavailable),
            }
        } else {
            None
        };
        metadata::persist(dir, value.as_ref())?;
        self.runtime.set_tmdb(value)?;
        Ok(if input.is_some() {
            TmdbResult::Saved
        } else {
            TmdbResult::Removed
        })
    }

    /// Replace saved preferences. Empty input restores operator and plugin defaults.
    pub async fn save_settings(
        &self,
        name: &str,
        values: crate::plugin::presentation::Preferences,
    ) -> Result<()> {
        let _guard = self.settings_lock.lock().await;
        let (plugin, _) = self
            .runtime
            .get_loaded(name)
            .context("plugin unavailable")?;
        let mut effective = self
            .effective_plugin_config(name)
            .await?
            .context("unknown plugin")?
            .settings;
        effective.extend(values.clone());
        plugin.schema.preferences(&effective)?;
        sqlx::query(
            "INSERT INTO plugin_settings(plugin_name,values_json) VALUES(?,?)
                     ON CONFLICT(plugin_name) DO UPDATE SET values_json=excluded.values_json",
        )
        .bind(name)
        .bind(serde_json::to_string(&values)?)
        .execute(self.db.pool())
        .await?;
        self.runtime.configure(name, &effective)
    }

    /// Verifies a candidate plaintext API key against stored active SHA-256 hashes.
    pub async fn verify_api_key(
        &self,
        raw_key: &str,
    ) -> Result<crate::api::keys::VerifyApiKeyResponse> {
        self.db.verify_api_key(raw_key).await
    }

    /// Dispatches an HTTP-style request `(method, path_and_query, body)` into JSON [`ApiResponse`].
    pub async fn dispatch(&self, method: &str, path_and_query: &str, body: &[u8]) -> ApiResponse {
        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (p, q),
            None => (path_and_query, ""),
        };
        let started = std::time::Instant::now();
        let resp = self.dispatch_inner(method, path, query, body).await;
        tracing::debug!(
            method = %method,
            path = %path,
            status = resp.status,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "handled API request"
        );
        resp
    }

    async fn dispatch_inner(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: &[u8],
    ) -> ApiResponse {

        if let Some(rest) = path.strip_prefix("/api/v1/media/")
            && let Some((media, suffix)) = rest.split_once("/entities")
        {
            let Ok(media_id) = media.parse::<i64>() else {
                return ApiResponse::err(400, "invalid media id");
            };
            if method == "GET" && suffix.is_empty() {
                return match self.db.media_entities(media_id).await {
                    Ok(items) if items.is_empty() => ApiResponse::err(404, "media not found"),
                    Ok(items) => ApiResponse::json(200, &items),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                };
            }
            if method == "PUT"
                && let Some(id) = suffix.strip_prefix('/').and_then(|s| s.parse::<i64>().ok())
            {
                #[derive(Deserialize)]
                struct Toggle {
                    monitored: bool,
                }
                let Ok(toggle) = serde_json::from_slice::<Toggle>(body) else {
                    return ApiResponse::err(400, "expected monitored boolean");
                };
                return match self.db.monitor_entity(media_id, id, toggle.monitored).await {
                    Ok(true) => {
                        ApiResponse::json(200, &serde_json::json!({"monitored":toggle.monitored}))
                    }
                    Ok(false) => ApiResponse::err(404, "child entity not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                };
            }
            return ApiResponse::err(404, "unknown entity route");
        }
        match (method, path) {
            ("POST", "/api/v1/movie-match") => {
                let Ok(req) = serde_json::from_slice(body) else {
                    return ApiResponse::err(400, "Invalid movie request");
                };
                match crate::movies::execute(&self.db, self.runtime.as_ref(), &self.fetcher, req)
                    .await
                {
                    Ok(data) => ApiResponse::json(200, &data),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("GET", "/api/v1/api-keys") => match self.db.list_api_keys().await {
                Ok(keys) => ApiResponse::json(200, &keys),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("POST", "/api/v1/api-keys/verify") => {
                let Ok(req) =
                    serde_json::from_slice::<crate::api::keys::VerifyApiKeyRequest>(body)
                else {
                    return ApiResponse::err(400, "invalid JSON: expected { key }");
                };
                match self.db.verify_api_key(&req.key).await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", "/api/v1/api-keys") => {
                let req: crate::api::keys::CreateApiKeyRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.db.create_api_key(&req.name, req.scope).await {
                    Ok(created) => ApiResponse::json(201, &created),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/api-keys/") && p.ends_with("/revoke") => {
                let Some(id_str) = p
                    .strip_prefix("/api/v1/api-keys/")
                    .and_then(|s| s.strip_suffix("/revoke"))
                else {
                    return ApiResponse::err(400, "invalid api key id");
                };
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid api key id");
                };
                match self.db.revoke_api_key(id).await {
                    Ok(Some(info)) => ApiResponse::json(200, &info),
                    Ok(None) => ApiResponse::err(404, "API key not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("DELETE", p) if p.starts_with("/api/v1/api-keys/") => {
                let id_str = p.trim_start_matches("/api/v1/api-keys/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid api key id");
                };
                match self.db.delete_api_key(id).await {
                    Ok(true) => ApiResponse::json(200, &serde_json::json!({"deleted": true})),
                    Ok(false) => ApiResponse::err(404, "API key not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("GET", "/api/v1/settings/runtime") => {
                ApiResponse::json(200, &self.runtime_settings_view())
            }
            ("PUT", "/api/v1/settings/runtime") => {
                let Ok(req) = serde_json::from_slice::<crate::config::RuntimeSettings>(body) else {
                    return ApiResponse::err(400, "Invalid runtime settings");
                };
                match self.save_runtime_settings(req).await {
                    Ok(view) => ApiResponse::json(200, &view),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("GET", "/api/v1/metadata/tmdb") => match self.tmdb_status() {
                Ok(status) => ApiResponse::json(200, &status),
                Err(_) => ApiResponse::err(500, "Could not read metadata settings"),
            },
            ("PUT" | "DELETE", "/api/v1/metadata/tmdb") => {
                let value = if method == "PUT" {
                    let Ok(value) = serde_json::from_slice::<String>(body) else {
                        return ApiResponse::err(400, "Expected credential");
                    };
                    Some(value)
                } else {
                    None
                };
                match self.update_tmdb(value.as_deref()).await {
                    Ok(result) => ApiResponse::json(200, &result),
                    Err(_) => ApiResponse::err(500, "Could not update metadata settings"),
                }
            }
            ("POST", "/api/v1/connections") => match serde_json::from_slice(body) {
                Ok(request) => ApiResponse::json(200, &self.connections(request).await),
                Err(_) => ApiResponse::err(400, "Invalid connection request"),
            },
            ("POST", "/api/v1/seerr") => match serde_json::from_slice(body) {
                Ok(request) => {
                    let reply = match &self.seerr {
                        Some(plugin) => plugin.run(request).await,
                        None => seerr::Reply::Disabled,
                    };
                    ApiResponse::json(200, &reply)
                }
                Err(_) => ApiResponse::err(400, "Invalid Seerr request"),
            },
            ("POST", "/api/v1/search") => self.search_response(body).await,
            ("GET", "/api/v1/health") => ApiResponse::json(
                200,
                &HealthStatus {
                    ok: true,
                    dry_run: self.grabber.is_dry_run(),
                },
            ),
            ("GET", "/api/v1/summary") => match self.library_summary().await {
                Ok(summary) => ApiResponse::json(200, &summary),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/recent") => match self.recent_items().await {
                Ok(items) => ApiResponse::json(200, &items),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/discovery/feeds") => {
                ApiResponse::json(200, &self.eligible_discovery_sources())
            }
            ("GET", "/api/v1/sidecars/providers") => {
                ApiResponse::json(200, &self.runtime.sidecar_providers())
            }
            ("GET", "/api/v1/discovery") => {
                let provider = query_param(query, "plugin").unwrap_or_default();
                let feed = query_param(query, "feed").unwrap_or_default();
                let Some(source) = self
                    .eligible_discovery_sources()
                    .into_iter()
                    .find(|s| s.plugin == provider && s.feed.id == feed)
                else {
                    return ApiResponse::err(404, "Unknown discovery feed");
                };
                let Some(page) = query_param(query, "page")
                    .unwrap_or_else(|| "1".into())
                    .parse::<u32>()
                    .ok()
                    .filter(|p| (1..=10000).contains(p))
                else {
                    return ApiResponse::err(400, "Invalid page");
                };
                match self.intents().dispatch(BrowseFeed {
                    plugin: &source.plugin,
                    feed: &source.feed.id,
                    page,
                })
                .await
                {
                    Ok(page) => ApiResponse::json(200, &page),
                    Err(_) => ApiResponse::err(502, "Discovery provider unavailable"),
                }
            }
            ("POST", "/api/v1/catalogs") => {
                let Ok(change) = serde_json::from_slice(body) else {
                    return ApiResponse::err(400, "Invalid library settings");
                };
                match self
                    .db
                    .change_catalog(&self.runtime.list_loaded(), change)
                    .await
                {
                    Ok(()) => ApiResponse::json(200, &true),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("GET", "/api/v1/schemas") => ApiResponse::json(200, &self.runtime.list_loaded()),
            ("GET", "/api/v1/plugins/updates") => {
                ApiResponse::json(200, &self.cached_plugin_updates())
            }
            ("POST", "/api/v1/plugins/updates/check") => match self.check_plugin_updates().await {
                Ok(snapshot) => ApiResponse::json(200, &snapshot),
                Err(err) => ApiResponse::err(502, err.to_string()),
            },
            ("POST", "/api/v1/plugins/updates/apply-all") => {
                match self.update_all_plugins().await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(err) => ApiResponse::err(502, err.to_string()),
                }
            }
            ("GET", "/api/v1/plugins/dormant") => match self.dormant_plugins().await {
                Ok(names) => ApiResponse::json(200, &names),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("POST", "/api/v1/plugins/purge") => {
                #[derive(Deserialize)]
                struct Purge {
                    name: String,
                    confirmation: String,
                }
                let Ok(req) = serde_json::from_slice::<Purge>(body) else {
                    return ApiResponse::err(400, "Expected plugin name and confirmation");
                };
                match self.purge_plugin(&req.name, &req.confirmation).await {
                    Ok(()) => ApiResponse::json(200, &true),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("GET", "/api/v1/plugins") => ApiResponse::json(200, &self.runtime.plugin_statuses()),
            ("POST", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/install") => {
                let Some(name) = p
                    .strip_prefix("/api/v1/plugins/")
                    .and_then(|p| p.strip_suffix("/install"))
                else {
                    return ApiResponse::err(400, "invalid plugin install path");
                };
                let req: InstallPluginRequest = if body.is_empty() {
                    InstallPluginRequest::default()
                } else {
                    match serde_json::from_slice(body) {
                        Ok(v) => v,
                        Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                    }
                };
                match self.install_plugin(name, req).await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/disable") => {
                let Some(name) = p
                    .strip_prefix("/api/v1/plugins/")
                    .and_then(|p| p.strip_suffix("/disable"))
                else {
                    return ApiResponse::err(400, "invalid plugin disable path");
                };
                match self.disable_managed_plugin(name).await {
                    Ok(()) => ApiResponse::json(200, &serde_json::json!({"disabled": true})),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/update") => {
                let Some(name) = p
                    .strip_prefix("/api/v1/plugins/")
                    .and_then(|p| p.strip_suffix("/update"))
                else {
                    return ApiResponse::err(400, "invalid plugin update path");
                };
                match self.update_plugin(name).await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/reload") => {
                let Some(name) = p
                    .strip_prefix("/api/v1/plugins/")
                    .and_then(|p| p.strip_suffix("/reload"))
                else {
                    return ApiResponse::err(400, "invalid plugin reload path");
                };
                match self.reload_plugin(name).await {
                    Ok(loaded) => ApiResponse::json(200, &loaded),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("PUT", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/settings") => {
                let Some(name) = p
                    .strip_prefix("/api/v1/plugins/")
                    .and_then(|p| p.strip_suffix("/settings"))
                else {
                    return ApiResponse::err(400, "invalid settings path");
                };
                let Ok(values) = serde_json::from_slice(body) else {
                    return ApiResponse::err(400, "expected a settings object");
                };
                match self.save_settings(name, values).await {
                    Ok(()) => ApiResponse::json(200, &true),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("GET", "/api/v1/media") => {
                let plugin_filter = query_param(query, "plugin");
                match self.db.list_media_items(plugin_filter.as_deref()).await {
                    Ok(items) => ApiResponse::json(200, &items),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", "/api/v1/media") => {
                let req: CreateMediaRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.create_media(req).await {
                    Ok(item) => ApiResponse::json(201, &item),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("GET", p) if p.starts_with("/api/v1/media/") => {
                let id_str = p.trim_start_matches("/api/v1/media/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid media id");
                };
                match self.db.get_media_item(id).await {
                    Ok(Some(item)) => ApiResponse::json(200, &item),
                    Ok(None) => ApiResponse::err(404, "media item not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("PUT", p) if p.starts_with("/api/v1/media/") => {
                let id_str = p.trim_start_matches("/api/v1/media/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid media id");
                };
                let req: UpdateMediaRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.update_media(id, req).await {
                    Ok(Some(item)) => ApiResponse::json(200, &item),
                    Ok(None) => ApiResponse::err(404, "media item not found"),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("DELETE", p) if p.starts_with("/api/v1/media/") => {
                let id_str = p.trim_start_matches("/api/v1/media/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid media id");
                };
                match self.db.delete_media_item(id).await {
                    Ok(true) => ApiResponse::json(200, &serde_json::json!({"deleted": true})),
                    Ok(false) => ApiResponse::err(404, "media item not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/media/") && p.ends_with("/enrich") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/media/")
                    .trim_end_matches("/enrich");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid media id");
                };
                match self.intents().dispatch(RefreshMetadata(id)).await {
                    Ok(item) => ApiResponse::json(200, &item),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/media/") && p.ends_with("/sidecars") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/media/")
                    .trim_end_matches("/sidecars");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid media id");
                };
                #[derive(Default, Deserialize)]
                struct SidecarRequest {
                    plugin: Option<String>,
                    #[serde(default)]
                    languages: Vec<String>,
                }
                let req: SidecarRequest = if body.is_empty() {
                    SidecarRequest::default()
                } else {
                    match serde_json::from_slice(body) {
                        Ok(r) => r,
                        Err(err) => return ApiResponse::err(400, format!("invalid JSON: {err}")),
                    }
                };
                match self.intents().dispatch(FetchSubtitles {
                    target: Target::Media(id),
                    plugin: req.plugin.as_deref(),
                    languages: &req.languages,
                })
                .await
                {
                    Ok(reports) => ApiResponse::json(200, &reports),
                    Err(err) => ApiResponse::err(400, err.to_string()),
                }
            }
            ("GET", "/api/v1/releases") => match self.db.list_releases(200).await {
                Ok(mut rows) => {
                    for row in &mut rows {
                        row.link = self.fetcher.redact_url(&row.link);
                    }
                    ApiResponse::json(200, &rows)
                }
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/candidates") => match self.list_candidate_views().await {
                Ok(rows) => ApiResponse::json(200, &rows),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("POST", p) if p.starts_with("/api/v1/candidates/") && p.ends_with("/approve") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/candidates/")
                    .trim_end_matches("/approve");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid candidate id");
                };
                match self.approve_candidate(id).await {
                    Ok(val) => ApiResponse::json(200, &val),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/candidates/") && p.ends_with("/reject") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/candidates/")
                    .trim_end_matches("/reject");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid candidate id");
                };
                match self
                    .db
                    .update_candidate_action(id, "skip", Some("rejected via API"))
                    .await
                {
                    Ok(true) => ApiResponse::json(200, &serde_json::json!({"rejected": true})),
                    Ok(false) => ApiResponse::err(404, "candidate not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("GET", "/api/v1/grabs") => match self.list_grab_views().await {
                Ok(rows) => ApiResponse::json(200, &rows),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/queue") => match self.current_queue_snapshot().await {
                Ok(snap) => ApiResponse::json(200, &snap),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/file-events") => match self.db.list_file_events(200).await {
                Ok(rows) => ApiResponse::json(200, &rows),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("GET", "/api/v1/library-files") => {
                let plugin_filter = query_param(query, "plugin");
                match list_discovered_files(
                    &self.db,
                    self.runtime.as_ref(),
                    plugin_filter.as_deref(),
                )
                .await
                {
                    Ok(files) => ApiResponse::json(200, &files),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/library-files/") && p.ends_with("/add") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/library-files/")
                    .trim_end_matches("/add");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid library file id");
                };
                match add_discovered_file_to_media(&self.db, self.runtime.as_ref(), id).await {
                    Ok(item) => ApiResponse::json(201, &item),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("GET", "/api/v1/libraries") => match self.list_libraries().await {
                Ok(libs) => ApiResponse::json(200, &libs),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("POST", "/api/v1/libraries") => {
                let req: CreateLibraryRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.create_library(req).await {
                    Ok(lib) => ApiResponse::json(201, &lib),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/libraries/") && p.ends_with("/scan") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/libraries/")
                    .trim_end_matches("/scan");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid library id");
                };
                match self.scan_library(id).await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/libraries/") && p.ends_with("/import") => {
                let trimmed = p
                    .trim_start_matches("/api/v1/libraries/")
                    .trim_end_matches("/import");
                let Ok(id) = trimmed.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid library id");
                };
                match self.import_library(id).await {
                    Ok(res) => ApiResponse::json(200, &res),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("GET", p) if p.starts_with("/api/v1/libraries/") && p.ends_with("/collections") => {
                let slug = p
                    .trim_start_matches("/api/v1/libraries/")
                    .trim_end_matches("/collections");
                if slug.is_empty() || slug.contains('/') {
                    return ApiResponse::err(400, "invalid library slug");
                }
                match self.db.list_collections(slug).await {
                    Ok(items) => ApiResponse::json(200, &items),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/libraries/") && p.ends_with("/collections") => {
                let slug = p
                    .trim_start_matches("/api/v1/libraries/")
                    .trim_end_matches("/collections");
                if slug.is_empty() || slug.contains('/') {
                    return ApiResponse::err(400, "invalid library slug");
                }
                let mut req: CreateCollectionRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                req.library_slug = slug.to_owned();
                match self.db.create_collection(&req).await {
                    Ok(rec) => ApiResponse::json(201, &rec),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("POST", p) if p.starts_with("/api/v1/collections/") && p.ends_with("/items") => {
                let id_str = p
                    .trim_start_matches("/api/v1/collections/")
                    .trim_end_matches("/items");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid collection id");
                };
                let req: AddCollectionItemRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.db.get_collection(id).await {
                    Ok(None) => return ApiResponse::err(404, "collection not found"),
                    Err(e) => return ApiResponse::err(500, e.to_string()),
                    Ok(Some(_)) => {}
                }
                match self.db.add_collection_item(id, req.media_id).await {
                    Ok(()) => ApiResponse::json(200, &serde_json::json!({"added": true})),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("DELETE", p)
                if p.starts_with("/api/v1/collections/") && p.contains("/items/") =>
            {
                let rest = p.trim_start_matches("/api/v1/collections/");
                let Some((id_str, media_str)) = rest.split_once("/items/") else {
                    return ApiResponse::err(400, "invalid collection item path");
                };
                let (Ok(id), Ok(media_id)) = (id_str.parse::<i64>(), media_str.parse::<i64>())
                else {
                    return ApiResponse::err(400, "invalid collection or media id");
                };
                match self.db.remove_collection_item(id, media_id).await {
                    Ok(()) => ApiResponse::json(200, &serde_json::json!({"removed": true})),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("PATCH", p) if p.starts_with("/api/v1/collections/") => {
                let id_str = p.trim_start_matches("/api/v1/collections/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid collection id");
                };
                let req: UpdateCollectionRequest = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                };
                match self.db.update_collection(id, &req).await {
                    Ok(Some(rec)) => ApiResponse::json(200, &rec),
                    Ok(None) => ApiResponse::err(404, "collection not found"),
                    Err(e) => ApiResponse::err(400, e.to_string()),
                }
            }
            ("DELETE", p) if p.starts_with("/api/v1/collections/") => {
                let id_str = p.trim_start_matches("/api/v1/collections/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid collection id");
                };
                match self.db.delete_collection(id).await {
                    Ok(true) => ApiResponse::json(200, &serde_json::json!({"deleted": true})),
                    Ok(false) => ApiResponse::err(404, "collection not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("DELETE", p) if p.starts_with("/api/v1/libraries/") => {
                let id_str = p.trim_start_matches("/api/v1/libraries/");
                let Ok(id) = id_str.parse::<i64>() else {
                    return ApiResponse::err(400, "invalid library id");
                };
                match self.delete_library(id).await {
                    Ok(true) => ApiResponse::json(200, &serde_json::json!({"deleted": true})),
                    Ok(false) => ApiResponse::err(404, "library not found"),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("GET", "/api/v1/indexers") => match self.db.list_definitions().await {
                Ok(defs) => ApiResponse::json(200, &defs),
                Err(e) => ApiResponse::err(500, e.to_string()),
            },
            ("POST", "/api/v1/indexers/reload") => {
                match reload_definitions(&self.db, &self.config).await {
                    Ok(defs) => ApiResponse::json(200, &defs),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            ("POST", "/api/v1/feeds/poll") => {
                let req: PollRequest = if body.is_empty() {
                    PollRequest::default()
                } else {
                    match serde_json::from_slice(body) {
                        Ok(v) => v,
                        Err(e) => return ApiResponse::err(400, format!("invalid JSON: {e}")),
                    }
                };
                match self.poll_sources(req.name.as_deref()).await {
                    Ok(summary) => ApiResponse::json(200, &summary),
                    Err(e) => ApiResponse::err(500, e.to_string()),
                }
            }
            _ => ApiResponse::err(404, format!("unknown route {method} {path}")),
        }
    }

    async fn resolve_catalog(&self, key: &str) -> Result<crate::catalog::Catalog> {
        let plugins = self.runtime.list_loaded();
        self.db
            .catalogs(&plugins)
            .await?
            .into_iter()
            .find(|c| c.slug == key || (c.is_default && c.plugin_name == key))
            .context("Unknown library or disabled plugin")
    }

    /// Creates a media item validated against its plugin's schema.
    pub async fn create_media(&self, req: CreateMediaRequest) -> Result<MediaItemRow> {
        if req.title.trim().is_empty() {
            anyhow::bail!("media title must not be empty");
        }
        let catalog = self.resolve_catalog(&req.plugin_name).await?;
        let (loaded, _pol) = self
            .runtime
            .get_loaded(&catalog.plugin_name)
            .ok_or_else(|| anyhow::anyhow!("unknown or disabled plugin '{}'", req.plugin_name))?;

        let validated_props = validate_item_properties_json(&loaded.schema, &req.properties, true)?;
        let props_json = serde_json::to_string(&validated_props)?;
        let title = if loaded.schema.media_type == "movie" {
            let existing = self.db.list_media_items(Some(&catalog.slug)).await?;
            crate::library_scan::library_title(
                &existing,
                &loaded.schema,
                &req.title,
                &validated_props,
            )
        } else {
            req.title.trim().to_owned()
        };
        let row = self
            .db
            .insert_in_catalog(
                &catalog,
                &loaded.schema.media_type,
                &title,
                req.monitored,
                &props_json,
            )
            .await?;
        tracing::info!(
            item_id = row.id,
            plugin = %row.plugin_name,
            title = %row.title,
            monitored = req.monitored,
            "created media item"
        );

        if req.enrich && catalog.metadata_enabled {
            match self.intents().dispatch(RefreshMetadata(row.id)).await {
                Ok(enriched) => return Ok(enriched),
                Err(err) => {
                    tracing::warn!(item_id = row.id, error = %err, "enrichment after create failed");
                }
            }
        }

        Ok(row)
    }

    /// Updates an existing media item validated against its plugin's schema.
    pub async fn update_media(
        &self,
        id: i64,
        req: UpdateMediaRequest,
    ) -> Result<Option<MediaItemRow>> {
        let Some(existing) = self.db.get_media_item(id).await? else {
            return Ok(None);
        };
        if req.title.trim().is_empty() {
            anyhow::bail!("media title must not be empty");
        }
        let (loaded, _) = self
            .runtime
            .get_loaded(&existing.plugin_name)
            .ok_or_else(|| {
                anyhow::anyhow!("unknown or disabled plugin '{}'", existing.plugin_name)
            })?;

        let validated_props = validate_item_properties_json(&loaded.schema, &req.properties, true)?;
        let props_json = serde_json::to_string(&validated_props)?;
        self.db
            .update_media_item(id, req.title.trim(), req.monitored, &props_json)
            .await
    }

    /// Lists candidates joined with release and media titles.
    pub async fn list_candidate_views(&self) -> Result<Vec<CandidateView>> {
        let candidates = self.db.list_candidates(200).await?;
        let mut views = Vec::with_capacity(candidates.len());
        for c in candidates {
            if self.runtime.get_loaded(&c.plugin_name).is_none() {
                continue;
            }
            let rel = self.db.get_release(c.release_id).await?;
            let media = match c.media_id {
                Some(mid) => self.db.get_media_item(mid).await?,
                None => None,
            };
            views.push(CandidateView {
                release_title: rel.as_ref().map(|r| r.title.clone()),
                release_indexer: rel.as_ref().map(|r| r.indexer.clone()),
                media_title: media.map(|m| m.title),
                candidate: c,
            });
        }
        Ok(views)
    }

    /// Lists grabs joined with release and media titles.
    pub async fn list_grab_views(&self) -> Result<Vec<GrabView>> {
        let grabs = self.db.list_grabs(200).await?;
        let mut views = Vec::with_capacity(grabs.len());
        for g in grabs {
            let rel = self.db.get_release(g.release_id).await?;
            let media = match g.media_id {
                Some(id) => self.db.get_media_item(id).await?,
                None => None,
            };
            views.push(GrabView {
                release_title: rel.map(|r| r.title),
                media_title: media.map(|m| m.title),
                grab: g,
            });
        }
        Ok(views)
    }

    /// Approves a candidate and dispatches a grab (respecting `dry_run`).
    pub async fn approve_candidate(&self, candidate_id: i64) -> Result<serde_json::Value> {
        let cand = self
            .db
            .get_candidate(candidate_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("candidate {candidate_id} not found"))?;
        if self.runtime.get_loaded(&cand.plugin_name).is_none() {
            bail!("Candidate plugin is inactive");
        }
        let media_id = cand
            .media_id
            .ok_or_else(|| anyhow::anyhow!("candidate {candidate_id} has no matched media item"))?;
        let release = self
            .db
            .get_release(cand.release_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("release {} not found", cand.release_id))?;

        self.db
            .update_candidate_action(candidate_id, "grab", Some("manually approved"))
            .await?;

        let outcome = self
            .grabber
            .dispatch_grab(&release, media_id, VerdictAction::Grab)
            .await?;
        tracing::info!(
            candidate_id,
            release_id = release.id,
            media_id,
            "manually approved candidate"
        );
        Ok(serde_json::to_value(outcome)?)
    }

    pub(crate) fn source_active(&self, bindings: &[String]) -> bool {
        self.runtime
            .list_loaded()
            .iter()
            .any(|p| bindings.is_empty() || bindings.contains(&p.name))
    }

    /// Stores resolved per-plugin credentials for hot-reloading plugins in place.
    pub fn set_plugin_secrets(
        &mut self,
        secrets: BTreeMap<String, BTreeMap<String, SecretString>>,
    ) {
        self.plugin_secrets = secrets;
    }

    /// Overrides the trusted plugin update source TOML path (used for testing or local catalogs).
    pub fn set_plugin_source(&self, path: PathBuf) {
        if let Ok(mut guard) = self.plugin_source.write() {
            *guard = Some(path);
        }
    }

    fn plugin_source_path(&self) -> Option<PathBuf> {
        self.plugin_source
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Returns the most recent cached plugin update check without hitting the network.
    pub fn cached_plugin_updates(&self) -> PluginUpdatesSnapshot {
        self.plugin_updates_cache
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Resolves the effective enabled `PluginConfig` from `config.toml` first,
    /// falling back to an enabled SQLite-managed plugin row.
    async fn effective_plugin_config(&self, name: &str) -> Result<Option<crate::config::PluginConfig>> {
        if let Some(cfg) = self.config.plugins.iter().find(|p| p.name == name) {
            if !cfg.enabled {
                return Ok(None);
            }
            let mut resolved = cfg.clone();
            resolved.path = self.config.resolve_plugin_path(cfg);
            return Ok(Some(resolved));
        }
        if let Some(mp) = self.db.get_managed_plugin(name).await?
            && mp.enabled
        {
            return Ok(Some(crate::config::PluginConfig {
                name: mp.name,
                path: PathBuf::from(mp.installed_path),
                enabled: true,
                settings: BTreeMap::new(),
                grants: crate::config::PluginGrantsConfig {
                    proxy_url: None,
                    http_hosts: mp.approved_hosts,
                    credentials: BTreeMap::new(),
                },
            }));
        }
        Ok(None)
    }

    fn manifest_capabilities(
        manifest_toml: &str,
    ) -> (String, String, Vec<String>, Vec<String>, PluginType) {
        let Ok(manifest) = toml::from_str::<PluginManifest>(manifest_toml) else {
            return Default::default();
        };
        let mut hosts = std::collections::BTreeSet::new();
        if let Some(enrich) = &manifest.capabilities.enrich {
            for h in &enrich.allow_hosts {
                hosts.insert(h.clone());
            }
        }
        if let Some(discover) = &manifest.capabilities.discover {
            for h in &discover.allow_hosts {
                hosts.insert(h.clone());
            }
        }
        if let Some(sidecar) = &manifest.capabilities.sidecar {
            for h in &sidecar.allow_hosts {
                hosts.insert(h.clone());
            }
        }
        let plugin_type = if manifest.capabilities.discover.is_some() {
            PluginType::Discovery
        } else if manifest.capabilities.sidecar.is_some() {
            PluginType::Sidecar
        } else if !manifest.plugin.media_type.is_empty() {
            PluginType::Media(manifest.plugin.media_type)
        } else {
            PluginType::Unknown
        };
        let creds = manifest.credentials.keys().cloned().collect();
        (
            manifest.plugin.author,
            manifest.plugin.description,
            hosts.into_iter().collect(),
            creds,
            plugin_type,
        )
    }

    /// Checks the signed plugin catalog against configured/managed/loaded plugins and caches the result.
    pub async fn check_plugin_updates(&self) -> Result<PluginUpdatesSnapshot> {
        let registry = annatarr_registry::Registry::open(self.plugin_source_path().as_deref())?;
        let official = registry.is_official();
        let catalog = registry.catalog().await?;
        let managed_rows = self.db.list_managed_plugins().await?;
        let mut plugins = Vec::with_capacity(catalog.len());
        for pkg in catalog {
            let (author, description, requested_hosts, requested_credentials, plugin_type) =
                Self::manifest_capabilities(pkg.manifest());
            let cfg_entry = self.config.plugins.iter().find(|p| p.name == pkg.name);
            let managed_entry = managed_rows.iter().find(|m| m.name == pkg.name);
            let loaded = self.runtime.loaded_info(&pkg.name);
            let (configured, enabled, managed, installed_version, status, can_install, can_disable) =
                match (cfg_entry, managed_entry) {
                    (Some(cfg), _) if !cfg.enabled => {
                        let resolved = self.config.resolve_plugin_path(cfg);
                        let installed = PluginManifest::load_for_wasm(&resolved)
                            .ok()
                            .map(|m| m.plugin.version);
                        (true, false, false, installed, "disabled".to_owned(), false, false)
                    }
                    (Some(cfg), _) => {
                        let resolved = self.config.resolve_plugin_path(cfg);
                        let check_path = loaded
                            .as_ref()
                            .map(|l| l.path.as_path())
                            .unwrap_or(resolved.as_path());
                        let installed = loaded.as_ref().map(|l| l.version.clone()).or_else(|| {
                            PluginManifest::load_for_wasm(check_path)
                                .ok()
                                .map(|m| m.plugin.version)
                        });
                        let status = match pkg.status(check_path) {
                            Ok(s) => s.to_owned(),
                            Err(err) => err.to_string(),
                        };
                        (true, true, false, installed, status, false, false)
                    }
                    (None, Some(mp)) if !mp.enabled => {
                        let installed = PluginManifest::load_for_wasm(std::path::Path::new(
                            &mp.installed_path,
                        ))
                        .ok()
                        .map(|m| m.plugin.version);
                        (true, false, true, installed, "disabled".to_owned(), true, false)
                    }
                    (None, Some(mp)) => {
                        let mp_path = std::path::Path::new(&mp.installed_path);
                        let check_path = loaded
                            .as_ref()
                            .map(|l| l.path.as_path())
                            .unwrap_or(mp_path);
                        let installed = loaded.as_ref().map(|l| l.version.clone()).or_else(|| {
                            PluginManifest::load_for_wasm(check_path)
                                .ok()
                                .map(|m| m.plugin.version)
                        });
                        let status = match pkg.status(check_path) {
                            Ok(s) => s.to_owned(),
                            Err(err) => err.to_string(),
                        };
                        (true, true, true, installed, status, false, true)
                    }
                    (None, None) => (
                        false,
                        false,
                        false,
                        None,
                        "not installed".to_owned(),
                        true,
                        false,
                    ),
                };
            let can_update =
                configured && enabled && matches!(status.as_str(), "update available" | "missing");
            plugins.push(PluginUpdateInfo {
                plugin_type,
                name: pkg.name,
                configured,
                enabled,
                installed_version,
                available_version: pkg.version,
                status,
                can_update,
                managed,
                can_install,
                can_disable,
                requested_hosts,
                requested_credentials,
                description,
                author,
                official,
            });
        }
        let snapshot = PluginUpdatesSnapshot {
            checked_at: Some(chrono::Utc::now().to_rfc3339()),
            plugins,
        };
        if let Ok(mut guard) = self.plugin_updates_cache.lock() {
            *guard = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    async fn reload_plugin_from_path(
        &self,
        name: &str,
        path_override: Option<PathBuf>,
    ) -> Result<LoadedPlugin> {
        let mut effective_cfg = self
            .effective_plugin_config(name)
            .await?
            .with_context(|| format!("plugin '{name}' is not configured and enabled"))?;
        if let Some(path) = path_override {
            effective_cfg.path = path;
        } else if let Some(loaded) = self.runtime.loaded_info(name) {
            effective_cfg.path = loaded.path;
        }
        let creds = self.plugin_secrets.get(name).cloned().unwrap_or_default();
        let loaded = self.runtime.load_plugin(&effective_cfg, &creds).await?;
        crate::daemon::apply_persisted_plugin_settings(
            &self.db,
            self.runtime.as_ref(),
            &effective_cfg,
            &loaded,
        )
        .await?;
        if !self.runtime.tmdb_consumers().is_empty()
            && let Some(cred) = metadata::read(&self.config.app.data_dir)?
        {
            self.fetcher.register_secret(&cred.secret);
            self.runtime.set_tmdb(Some(cred))?;
        }
        self.db.catalogs(&self.runtime.list_loaded()).await?;
        Ok(loaded)
    }

    /// Downloads, verifies, installs, persists approved host grants, and hot-loads
    /// a signed catalog plugin independently of `config.toml`.
    pub async fn install_plugin(
        &self,
        name: &str,
        req: InstallPluginRequest,
    ) -> Result<PluginUpdateResult> {
        let _guard = self.plugin_update_lock.lock().await;
        if req.force && !cfg!(debug_assertions) {
            bail!("force plugin reinstall is only allowed in dev builds");
        }
        if self.config.plugins.iter().any(|p| p.name == name) {
            bail!("plugin '{name}' is configured in config.toml; manage it there");
        }
        let registry = annatarr_registry::Registry::open(self.plugin_source_path().as_deref())?;
        let catalog = registry.catalog().await?;
        let pkg = catalog
            .iter()
            .find(|p| p.name == name)
            .with_context(|| format!("plugin '{name}' not found in signed catalog"))?;
        let (_, _, requested_hosts, _, _) = Self::manifest_capabilities(pkg.manifest());
        let allowed_set: std::collections::BTreeSet<&str> =
            requested_hosts.iter().map(String::as_str).collect();
        let mut approved_hosts = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for host in req.approved_hosts {
            let trimmed = host.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !allowed_set.contains(trimmed) {
                bail!(
                    "host '{trimmed}' is not requested by plugin '{name}' manifest"
                );
            }
            if seen.insert(trimmed.to_owned()) {
                approved_hosts.push(trimmed.to_owned());
            }
        }
        let managed_root = self.config.app.plugins_dir();
        std::fs::create_dir_all(&managed_root).with_context(|| {
            format!(
                "failed to create managed plugin directory '{}'",
                managed_root.display()
            )
        })?;
        let installed_path = registry
            .install_with_force(name, &managed_root, req.force)
            .await?;
        self.db
            .upsert_managed_plugin(
                name,
                true,
                &approved_hosts,
                &installed_path.display().to_string(),
            )
            .await?;
        let loaded = self
            .reload_plugin_from_path(name, Some(installed_path.clone()))
            .await?;
        if let Ok(mut guard) = self.plugin_updates_cache.lock()
            && let Some(snapshot) = guard.as_mut()
            && let Some(entry) = snapshot.plugins.iter_mut().find(|p| p.name == name)
        {
            entry.configured = true;
            entry.enabled = true;
            entry.managed = true;
            entry.installed_version = Some(loaded.version.clone());
            entry.status = "current".to_owned();
            entry.can_install = false;
            entry.can_update = false;
            entry.can_disable = true;
        }
        tracing::info!(
            plugin = %name,
            version = %loaded.version,
            path = %installed_path.display(),
            hosts = ?approved_hosts,
            "installed and hot-loaded managed plugin"
        );
        Ok(PluginUpdateResult {
            name: name.to_owned(),
            version: loaded.version,
            installed_path: installed_path.display().to_string(),
            reloaded: true,
            config_path_differs: false,
        })
    }

    /// Disables and unloads a SQLite-managed plugin (leaves data and files intact).
    pub async fn disable_managed_plugin(&self, name: &str) -> Result<()> {
        let _guard = self.plugin_update_lock.lock().await;
        if self.config.plugins.iter().any(|p| p.name == name) {
            bail!("plugin '{name}' is configured in config.toml; disable it there");
        }
        let updated = self.db.set_managed_plugin_enabled(name, false).await?;
        if !updated {
            bail!("managed plugin '{name}' not found");
        }
        let _ = self.runtime.unload_plugin(name);
        if let Ok(mut guard) = self.plugin_updates_cache.lock()
            && let Some(snapshot) = guard.as_mut()
            && let Some(entry) = snapshot.plugins.iter_mut().find(|p| p.name == name)
        {
            entry.enabled = false;
            entry.status = "disabled".to_owned();
            entry.can_install = true;
            entry.can_update = false;
            entry.can_disable = false;
        }
        tracing::info!(plugin = %name, "disabled and unloaded managed plugin");
        Ok(())
    }

    /// Downloads, verifies, installs, and hot-reloads a single configured or managed plugin.
    pub async fn update_plugin(&self, name: &str) -> Result<PluginUpdateResult> {
        let _guard = self.plugin_update_lock.lock().await;
        let effective_cfg = self
            .effective_plugin_config(name)
            .await?
            .with_context(|| format!("plugin '{name}' is not configured and enabled"))?;
        let is_config_plugin = self.config.plugins.iter().any(|p| p.name == name);
        let managed_root = self.config.app.plugins_dir();
        std::fs::create_dir_all(&managed_root).with_context(|| {
            format!(
                "failed to create managed plugin directory '{}'",
                managed_root.display()
            )
        })?;
        let registry = annatarr_registry::Registry::open(self.plugin_source_path().as_deref())?;
        let installed_path = registry.install(name, &managed_root).await?;
        if !is_config_plugin
            && let Some(mp) = self.db.get_managed_plugin(name).await?
        {
            self.db
                .upsert_managed_plugin(
                    name,
                    mp.enabled,
                    &mp.approved_hosts,
                    &installed_path.display().to_string(),
                )
                .await?;
        }
        let loaded = self
            .reload_plugin_from_path(name, Some(installed_path.clone()))
            .await?;
        let config_path_differs = if is_config_plugin {
            let cfg_canon =
                std::fs::canonicalize(&effective_cfg.path).unwrap_or(effective_cfg.path);
            let inst_canon =
                std::fs::canonicalize(&installed_path).unwrap_or_else(|_| installed_path.clone());
            cfg_canon != inst_canon
        } else {
            false
        };
        if let Ok(mut guard) = self.plugin_updates_cache.lock()
            && let Some(snapshot) = guard.as_mut()
            && let Some(entry) = snapshot.plugins.iter_mut().find(|p| p.name == name)
        {
            entry.installed_version = Some(loaded.version.clone());
            entry.status = "current".to_owned();
            entry.can_update = false;
        }
        tracing::info!(
            plugin = %name,
            version = %loaded.version,
            path = %installed_path.display(),
            config_path_differs,
            "updated and hot-reloaded plugin"
        );
        Ok(PluginUpdateResult {
            name: name.to_owned(),
            version: loaded.version,
            installed_path: installed_path.display().to_string(),
            reloaded: true,
            config_path_differs,
        })
    }

    /// Checks the signed catalog and updates/hot-reloads every eligible plugin.
    pub async fn update_all_plugins(&self) -> Result<PluginUpdateAllResult> {
        let snapshot = self.check_plugin_updates().await?;
        let mut updated = Vec::new();
        let mut failed = Vec::new();
        for info in snapshot.plugins.into_iter().filter(|p| p.can_update) {
            match self.update_plugin(&info.name).await {
                Ok(res) => updated.push(res),
                Err(err) => failed.push(PluginUpdateFailure {
                    name: info.name,
                    error: err.to_string(),
                }),
            }
        }
        Ok(PluginUpdateAllResult { updated, failed })
    }

    /// Hot-reloads an enabled plugin from disk without restarting the daemon.
    pub async fn reload_plugin(&self, name: &str) -> Result<LoadedPlugin> {
        let _guard = self.plugin_update_lock.lock().await;
        let loaded = self.reload_plugin_from_path(name, None).await?;
        tracing::info!(
            plugin = %name,
            version = %loaded.version,
            path = %loaded.path.display(),
            "hot-reloaded plugin"
        );
        Ok(loaded)
    }

    /// Only explicitly disabled or uninstalled plugins qualify. Runtime failures
    /// must never make a configured plugin eligible for deletion.
    fn dormant(&self, name: &str) -> bool {
        !name.trim().is_empty()
            && !self
                .config
                .plugins
                .iter()
                .any(|p| p.enabled && p.name == name)
            && !self
                .runtime
                .plugin_statuses()
                .iter()
                .any(|p| p.name == name)
    }

    /// Find retained plugin data, excluding shared logs and release history.
    pub async fn dormant_plugins(&self) -> Result<Vec<String>> {
        let mut names = sqlx::query_scalar::<_, String>(
            "SELECT plugin_name FROM media_items UNION SELECT plugin_name FROM candidates
             UNION SELECT plugin_name FROM plugin_settings UNION SELECT plugin_name FROM libraries
             UNION SELECT plugin_name FROM library_files ORDER BY plugin_name",
        )
        .fetch_all(self.db.pool())
        .await?;
        names.retain(|name| self.dormant(name));
        Ok(names)
    }

    /// Permanently forget one dormant plugin without touching the filesystem.
    pub async fn purge_plugin(&self, name: &str, confirmation: &str) -> Result<()> {
        if name != confirmation || !self.dormant(name) {
            bail!("Expected the exact name of a disabled or removed plugin");
        }
        let mut tx = self.db.pool().begin().await?;
        // Entities and file links cascade. Keep shared releases and audit logs.
        for statement in [
            "DELETE FROM candidates WHERE plugin_name = ?",
            "DELETE FROM grabs WHERE media_id IN (SELECT id FROM media_items WHERE plugin_name = ?)",
            "DELETE FROM media_items WHERE plugin_name = ?",
            "DELETE FROM library_files WHERE plugin_name = ?",
            "DELETE FROM libraries WHERE plugin_name = ?",
            "DELETE FROM catalogs WHERE plugin_name = ?",
            "DELETE FROM plugin_settings WHERE plugin_name = ?",
        ] {
            sqlx::query(statement).bind(name).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        tracing::info!(plugin = %name, "purged dormant plugin data");
        Ok(())
    }

    /// Polls configured feeds (and Torznab/Newznab indexers) and runs the pipeline.
    pub async fn poll_sources(&self, name_filter: Option<&str>) -> Result<PollResponse> {
        let mut entries_new = 0usize;
        let mut combined = PipelineSummary::default();

        for feed in &self.feed_sources() {
            if let Some(filter) = name_filter
                && feed.name != filter
            {
                continue;
            }
            if !self.source_active(&feed.plugins) {
                continue;
            }
            match poll_feed(&self.db, &self.fetcher, feed).await {
                Ok(new_rows) => {
                    entries_new += new_rows.len();
                    let bound = if feed.plugins.is_empty() {
                        None
                    } else {
                        Some(feed.plugins.as_slice())
                    };
                    let sum = self
                        .pipeline
                        .process_releases(&new_rows, bound, &self.readers())
                        .await?;
                    merge_summary(&mut combined, &sum);
                }
                Err(err) => {
                    tracing::error!(feed = %feed.name, error = %err, "feed poll failed");
                }
            }
        }

        #[cfg(feature = "torznab")]
        for (idx, key) in &self.indexer_sources() {
            if let Some(filter) = name_filter
                && idx.name != filter
            {
                continue;
            }
            if !self.source_active(&idx.plugins) {
                continue;
            }
            let key = key.as_ref();
            match crate::feeds::torznab::poll_indexer(&self.db, &self.fetcher, idx, key).await {
                Ok(new_rows) => {
                    entries_new += new_rows.len();
                    let bound = if idx.plugins.is_empty() {
                        None
                    } else {
                        Some(idx.plugins.as_slice())
                    };
                    let sum = self
                        .pipeline
                        .process_releases(&new_rows, bound, &self.readers())
                        .await?;
                    merge_summary(&mut combined, &sum);
                }
                Err(err) => {
                    tracing::error!(indexer = %idx.name, error = %err, "indexer poll failed");
                }
            }
        }

        // Suppress unused warnings when `torznab` feature is compiled out.
        let _ = (&self.indexer_keys, release_row_to_entry);

        tracing::debug!(
            filter = ?name_filter,
            entries_new,
            releases_processed = combined.releases_processed,
            candidates_recorded = combined.candidates_recorded,
            grabs_dispatched = combined.grabs_dispatched,
            would_grabs = combined.would_grabs,
            skipped = combined.skipped,
            "completed source poll"
        );

        Ok(PollResponse {
            entries_new,
            pipeline: combined,
        })
    }

    /// Reads current queue/history from active [`ClientReader`]s (falling back to DB snapshots).
    pub async fn current_queue_snapshot(&self) -> Result<QueueSnapshotResponse> {
        let readers = self.readers();
        if readers.is_empty() {
            let snaps = self.db.list_latest_client_snapshots().await?;
            let mut queue = Vec::new();
            let mut history = Vec::new();
            for s in snaps {
                if let Ok(parsed) = serde_json::from_str::<QueueSnapshotResponse>(&s.payload_json) {
                    queue.extend(parsed.queue);
                    history.extend(parsed.history);
                }
            }
            return Ok(QueueSnapshotResponse { queue, history });
        }

        let mut queue = Vec::new();
        let mut history = Vec::new();
        for reader in &readers {
            queue.extend(reader.queue().await?);
            history.extend(reader.history().await?);
        }
        Ok(QueueSnapshotResponse { queue, history })
    }

    /// Returns loaded plugin schemas.
    pub fn schemas(&self) -> Vec<LoadedPlugin> {
        self.runtime.list_loaded()
    }

    fn eligible_discovery_sources(&self) -> Vec<crate::plugin::discovery::Source> {
        let loaded = self.runtime.list_loaded();
        let active_types: std::collections::BTreeSet<&str> = loaded
            .iter()
            .map(|p| p.schema.media_type.as_str())
            .collect();
        self.runtime
            .discovery_sources()
            .into_iter()
            .filter(|s| active_types.contains(s.feed.media_type.as_str()))
            .collect()
    }

    pub async fn library_summary(&self) -> Result<LibrarySummary> {
        let counts = sqlx::query_as::<_, (String, i64)>(
            "SELECT library_slug,COUNT(*) FROM catalog_media GROUP BY library_slug",
        )
        .fetch_all(self.db.pool())
        .await?
        .into_iter()
        .collect();
        let (bytes, downloads) = sqlx::query_as(
            "SELECT (SELECT COALESCE(SUM(size_bytes),0) FROM library_files),
                    (SELECT COUNT(*) FROM grabs WHERE state IN ('grabbed','downloading'))",
        )
        .fetch_one(self.db.pool())
        .await?;
        Ok(LibrarySummary {
            catalogs: self.db.catalogs(&self.runtime.list_loaded()).await?,
            has_seerr: self.seerr.is_some(),
            has_discovery: !self.eligible_discovery_sources().is_empty(),
            counts,
            bytes,
            downloads,
        })
    }

    /// Bound the response to the five newest titles in each enabled library.
    pub async fn recent_items(&self) -> Result<Vec<MediaItemRow>> {
        let mut rows = Vec::new();
        for catalog in self.db.catalogs(&self.runtime.list_loaded()).await? {
            rows.extend(
                sqlx::query_as::<_, MediaItemRow>(
                    "SELECT * FROM catalog_media WHERE catalog_id=? ORDER BY id DESC LIMIT 5",
                )
                .bind(catalog.id)
                .fetch_all(self.db.pool())
                .await?,
            );
        }
        Ok(rows)
    }

    /// Returns live plugin statuses.
    pub fn plugin_statuses(&self) -> Vec<PluginStatus> {
        self.runtime.plugin_statuses()
    }

    /// Returns releases list.
    pub async fn list_releases(&self) -> Result<Vec<ReleaseRow>> {
        self.db.list_releases(200).await
    }

    /// Returns file events list.
    pub async fn list_file_events(&self) -> Result<Vec<FileEventRow>> {
        self.db.list_file_events(200).await
    }

    /// Returns indexer definitions list.
    pub async fn list_definitions(&self) -> Result<Vec<DefinitionRow>> {
        self.db.list_definitions().await
    }

    /// Lists configured and Web-UI-added libraries with observed file counts.
    pub async fn list_libraries(&self) -> Result<Vec<LibraryView>> {
        let mut libraries = self.db.list_libraries_with_counts().await?;
        libraries.retain(|l| self.runtime.get_loaded(&l.plugin_name).is_some());
        Ok(libraries)
    }

    /// Adds (or updates) a library directory, registers it with any live
    /// filesystem watcher, and optionally scans existing files.
    pub async fn create_library(&self, req: CreateLibraryRequest) -> Result<LibraryView> {
        let raw_path = req.path.trim();
        if raw_path.is_empty() {
            bail!("library path must not be empty");
        }
        let catalog = self.resolve_catalog(&req.plugin_name).await?;
        let (loaded, _) = self
            .runtime
            .get_loaded(&catalog.plugin_name)
            .ok_or_else(|| anyhow::anyhow!("unknown or disabled plugin '{}'", req.plugin_name))?;

        let path_buf = PathBuf::from(raw_path);
        if !path_buf.exists() || !path_buf.is_dir() {
            bail!(
                "library path '{}' does not exist or is not a directory",
                path_buf.display()
            );
        }
        let canonical = std::fs::canonicalize(&path_buf).with_context(|| {
            format!(
                "failed to canonicalize library path '{}'",
                path_buf.display()
            )
        })?;
        let canonical_str = canonical.to_string_lossy().into_owned();

        let row = self.db.attach_root(&canonical_str, &catalog).await?;
        tracing::info!(
            library_id = row.id,
            path = %canonical_str,
            plugin = %loaded.name,
            "created library"
        );

        if let Ok(guard) = self.watcher_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(WatcherCommand::Watch(LibraryConfig {
                path: canonical.clone(),
                plugin: loaded.name.clone(),
            }));
        }

        if req.scan {
            let _ =
                scan_library_dir(&self.db, self.runtime.as_ref(), &canonical, &loaded.name).await?;
        }

        let views = self.db.list_libraries_with_counts().await?;
        views
            .into_iter()
            .find(|v| v.id == row.id)
            .context("created library view disappeared")
    }

    /// Rescans an existing library directory read-only and returns the count of observed files.
    pub async fn scan_library(&self, id: i64) -> Result<LibraryScanResponse> {
        let row = self
            .db
            .get_library(id)
            .await?
            .with_context(|| format!("library {id} not found"))?;
        if self.runtime.get_loaded(&row.plugin_name).is_none() {
            bail!("Library plugin is inactive");
        }
        let path = PathBuf::from(&row.path);
        if !path.exists() || !path.is_dir() {
            bail!(
                "library path '{}' does not exist or is not a directory",
                path.display()
            );
        }
        let files_observed =
            scan_library_dir(&self.db, self.runtime.as_ref(), &path, &row.plugin_name).await?;
        Ok(LibraryScanResponse { id, files_observed })
    }

    /// Scans a library directory and creates `media_items` for untracked discovered files.
    pub async fn import_library(&self, id: i64) -> Result<LibraryImportResponse> {
        let (files_observed, items_added) =
            import_discovered_for_library(&self.db, self.runtime.as_ref(), id).await?;
        Ok(LibraryImportResponse {
            id,
            files_observed,
            items_added,
        })
    }

    /// Lists observed files on disk parsed through their bound plugin.
    pub async fn list_discovered_files(
        &self,
        plugin_filter: Option<&str>,
    ) -> Result<Vec<DiscoveredFileView>> {
        list_discovered_files(&self.db, self.runtime.as_ref(), plugin_filter).await
    }

    /// Adds one observed library file into `media_items`.
    pub async fn add_discovered_file(&self, file_id: i64) -> Result<MediaItemRow> {
        add_discovered_file_to_media(&self.db, self.runtime.as_ref(), file_id).await
    }

    /// Removes a library directory from persistence and stops watching it if active.
    pub async fn delete_library(&self, id: i64) -> Result<bool> {
        let Some(deleted_path) = self.db.delete_library(id).await? else {
            return Ok(false);
        };
        if let Ok(guard) = self.watcher_tx.lock()
            && let Some(tx) = guard.as_ref()
        {
            let _ = tx.send(WatcherCommand::Unwatch(PathBuf::from(&deleted_path)));
        }
        tracing::info!(library_id = id, path = %deleted_path, "deleted library");
        Ok(true)
    }
}

fn merge_summary(dst: &mut PipelineSummary, src: &PipelineSummary) {
    dst.releases_processed += src.releases_processed;
    dst.candidates_recorded += src.candidates_recorded;
    dst.grabs_dispatched += src.grabs_dispatched;
    dst.would_grabs += src.would_grabs;
    dst.skipped += src.skipped;
}

fn query_param(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

fn default_true() -> bool {
    true
}

fn default_empty_object() -> serde_json::Value {
    serde_json::json!({})
}
