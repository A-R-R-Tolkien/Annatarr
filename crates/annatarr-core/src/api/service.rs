//! Transport-agnostic core API service shared by Unix socket, HTTP, and CLI.

pub mod connections;
pub mod search;
#[path = "../../../../plugins/seerr/service.rs"]
pub mod seerr;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::clients::{ClientItem, ClientReader};
use crate::config::{Config, LibraryConfig};
use crate::db::{
    CandidateRow, Database, DefinitionRow, FileEventRow, GrabRow, LibraryView, MediaItemRow,
    ReleaseRow,
};
use crate::enrich::run_enrichment;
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
    LoadedPlugin, PluginRuntime, PluginStatus, VerdictAction, validate_item_properties_json,
};
use crate::secrets::SecretString;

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
    settings_lock: tokio::sync::Mutex<()>,
    watcher_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WatcherCommand>>>>,
}

impl ApiService {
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
            settings_lock: tokio::sync::Mutex::new(()),
            watcher_tx: Arc::new(Mutex::new(None)),
        }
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
            .config
            .plugins
            .iter()
            .find(|p| p.name == name)
            .context("unknown plugin")?
            .settings
            .clone();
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

    /// Dispatches an HTTP-style request `(method, path_and_query, body)` into JSON [`ApiResponse`].
    pub async fn dispatch(&self, method: &str, path_and_query: &str, body: &[u8]) -> ApiResponse {
        let (path, query) = match path_and_query.split_once('?') {
            Some((p, q)) => (p, q),
            None => (path_and_query, ""),
        };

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
                ApiResponse::json(200, &self.runtime.discovery_sources())
            }
            ("GET", "/api/v1/discovery") => {
                let provider = query_param(query, "plugin").unwrap_or_default();
                let feed = query_param(query, "feed").unwrap_or_default();
                let Some(source) = self
                    .runtime
                    .discovery_sources()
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
                match crate::plugin::discovery::fetch(
                    self.runtime.as_ref(),
                    &self.fetcher,
                    &source,
                    page,
                )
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
                match run_enrichment(&self.db, self.runtime.as_ref(), &self.fetcher, id).await {
                    Ok(item) => ApiResponse::json(200, &item),
                    Err(e) => ApiResponse::err(400, e.to_string()),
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

        if req.enrich && catalog.metadata_enabled {
            match run_enrichment(&self.db, self.runtime.as_ref(), &self.fetcher, row.id).await {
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
        Ok(serde_json::to_value(outcome)?)
    }

    pub(crate) fn source_active(&self, bindings: &[String]) -> bool {
        self.runtime
            .list_loaded()
            .iter()
            .any(|p| bindings.is_empty() || bindings.contains(&p.name))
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
        Ok(())
    }

    /// Polls configured feeds (and Torznab/Newznab indexers) and runs the pipeline.
    pub async fn poll_sources(&self, name_filter: Option<&str>) -> Result<PollResponse> {
        let mut entries_new = 0usize;
        let mut combined = PipelineSummary::default();

        for feed in &self.config.feeds {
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
            has_discovery: !self.runtime.discovery_sources().is_empty(),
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
            let _ = tx.send(WatcherCommand::Unwatch(PathBuf::from(deleted_path)));
        }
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
