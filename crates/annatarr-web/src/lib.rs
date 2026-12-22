//! Optional schema-driven web UI client (`annatarr-web`).
//!
//! `annatarr-web` is a standalone binary and pure client of the core Unix-socket
//! API. It knows zero domain semantics: navigation, library tables, and forms
//! are dynamically rendered from each plugin's [`MediaSchema`], and every
//! plugin/feed/user string is HTML-escaped.

#[cfg(feature = "search")]
#[path = "../../../plugins/search/web.rs"]
mod search;
use annatarr_core::api::service::search::{Reply as SearchReply, Request as SearchRequest};
#[path = "../../../plugins/seerr/web.rs"]
mod seerr;
use annatarr_core::api::service::seerr::{Reply as SeerrReply, Request as SeerrRequest};
mod api_keys;
mod calendar;
mod catalog;
use annatarr_core::catalog::Change;
mod connections;
use annatarr_core::api::service::connections::{
    Reply as ConnectionReply, Request as ConnectionRequest,
};
mod discover;
use annatarr_core::plugin::discovery::{Page, Source};
mod dashboard;
mod matching;
mod metadata;
use annatarr_core::movies::MovieRequest;
mod presentation;
use annatarr_core::metadata::{TmdbResult, TmdbStatus};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use annatarr_core::api::UnixApiClient;
use annatarr_core::api::service::{
    CandidateView, CreateLibraryRequest, CreateMediaRequest, GrabView, HealthStatus,
    LibraryImportResponse, LibraryScanResponse, LibrarySummary, PollResponse,
    QueueSnapshotResponse, UpdateMediaRequest,
};
use annatarr_core::db::{DefinitionRow, FileEventRow, LibraryView, MediaItemRow};
use annatarr_core::entities::Entity;
use annatarr_core::library_scan::DiscoveredFileView;
use annatarr_core::plugin::{FieldDef, LoadedPlugin, MediaSchema, PluginStatus, QualityDef};
use anyhow::Result;
use async_trait::async_trait;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use constant_time_eq::constant_time_eq;
use rand::RngCore;
use serde::Deserialize;

/// Strict Content-Security-Policy blocking all scripts, objects, and framing.
pub const STRICT_CSP: &str = "default-src 'self'; script-src 'none'; style-src 'self'; img-src 'self' https://image.tmdb.org; object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

const SESSION_COOKIE_NAME: &str = "annatarr_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

/// Abstract core API client so `annatarr-web` uses [`UnixApiClient`] in
/// production and an in-memory [`ApiService`] adapter in unit tests.
#[async_trait]
pub trait CoreApiClient: Send + Sync {
    async fn change_catalog(&self, change: &Change) -> Result<bool>;
    async fn seerr(&self, req: &SeerrRequest) -> Result<SeerrReply>;
    async fn connections(&self, req: &ConnectionRequest) -> Result<ConnectionReply>;
    async fn search(&self, request: &SearchRequest) -> Result<SearchReply>;
    async fn discovery_sources(&self) -> Result<Vec<Source>>;
    async fn discover(&self, source: &Source, page: u32) -> Result<Page>;
    /// Checks core daemon health.
    async fn health(&self) -> Result<HealthStatus>;
    async fn runtime_settings(&self) -> Result<annatarr_core::config::RuntimeSettingsView>;
    async fn save_runtime_settings(
        &self,
        settings: &annatarr_core::config::RuntimeSettings,
    ) -> Result<annatarr_core::config::RuntimeSettingsView>;
    async fn summary(&self) -> Result<LibrarySummary>;
    async fn recent(&self) -> Result<Vec<MediaItemRow>>;
    /// Lists loaded plugin schemas.
    async fn schemas(&self) -> Result<Vec<LoadedPlugin>>;
    async fn tmdb_status(&self) -> Result<TmdbStatus>;
    async fn update_tmdb(&self, value: Option<&str>) -> Result<TmdbResult>;
    /// Save validated, non-secret preferences.
    async fn save_settings(&self, name: &str, values: &BTreeMap<String, String>) -> Result<()>;
    async fn dormant_plugins(&self) -> Result<Vec<String>>;
    async fn purge_plugin(&self, name: &str, confirmation: &str) -> Result<()>;
    /// Lists plugin statuses.
    async fn plugins(&self) -> Result<Vec<PluginStatus>>;
    /// Returns cached signed plugin update status without hitting the network.
    async fn plugin_updates(&self) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot>;
    /// Checks the signed plugin catalog for updates.
    async fn check_plugin_updates(
        &self,
    ) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot>;
    /// Installs and hot-reloads a signed plugin update.
    async fn update_plugin(
        &self,
        name: &str,
    ) -> Result<annatarr_core::api::service::PluginUpdateResult>;
    /// Updates and hot-reloads all eligible plugins from the signed catalog.
    async fn update_all_plugins(
        &self,
    ) -> Result<annatarr_core::api::service::PluginUpdateAllResult>;
    /// Installs, approves host grants for, and hot-loads a signed catalog plugin.
    async fn install_plugin(
        &self,
        name: &str,
        req: &annatarr_core::api::service::InstallPluginRequest,
    ) -> Result<annatarr_core::api::service::PluginUpdateResult>;
    /// Disables and unloads a SQLite-managed plugin.
    async fn disable_plugin(&self, name: &str) -> Result<()>;
    /// Hot-reloads an enabled plugin from disk without restarting the daemon.
    async fn reload_plugin(&self, name: &str) -> Result<LoadedPlugin>;
    /// Lists media items for a plugin (or all).
    async fn list_media(&self, plugin: Option<&str>) -> Result<Vec<MediaItemRow>>;
    /// Gets one media item by ID.
    async fn movie_match(&self, req: &MovieRequest) -> Result<serde_json::Value>;
    async fn get_media(&self, id: i64) -> Result<MediaItemRow>;
    /// Read one item's descendants.
    async fn entities(&self, id: i64) -> Result<Vec<Entity>>;
    /// Toggle local monitoring.
    async fn monitor_entity(&self, id: i64, child: i64, monitored: bool) -> Result<()>;
    /// Creates a media item.
    async fn create_media(&self, req: &CreateMediaRequest) -> Result<MediaItemRow>;
    /// Updates a media item.
    async fn update_media(&self, id: i64, req: &UpdateMediaRequest) -> Result<MediaItemRow>;
    /// Deletes a media item.
    async fn delete_media(&self, id: i64) -> Result<()>;
    /// Triggers enrichment on a media item.
    async fn enrich_media(&self, id: i64) -> Result<MediaItemRow>;
    /// Lists candidate views.
    async fn list_candidates(&self) -> Result<Vec<CandidateView>>;
    /// Approves a candidate.
    async fn approve_candidate(&self, id: i64) -> Result<serde_json::Value>;
    /// Rejects a candidate.
    async fn reject_candidate(&self, id: i64) -> Result<serde_json::Value>;
    /// Lists grab views.
    async fn list_grabs(&self) -> Result<Vec<GrabView>>;
    /// Reads queue and history.
    async fn queue(&self) -> Result<QueueSnapshotResponse>;
    /// Lists observed file events.
    async fn list_file_events(&self) -> Result<Vec<FileEventRow>>;
    /// Lists installed indexer definitions.
    async fn list_indexers(&self) -> Result<Vec<DefinitionRow>>;
    /// Reloads indexer definitions from disk.
    async fn reload_indexers(&self) -> Result<Vec<DefinitionRow>>;
    /// Polls configured feeds/indexers.
    async fn poll_feeds(&self) -> Result<PollResponse>;
    /// Lists watched library directories with observed file counts.
    async fn list_libraries(&self) -> Result<Vec<LibraryView>>;
    /// Registers and optionally scans a new watched library directory.
    async fn create_library(&self, req: &CreateLibraryRequest) -> Result<LibraryView>;
    /// Scans an existing library directory.
    async fn scan_library(&self, id: i64) -> Result<LibraryScanResponse>;
    /// Scans an existing library directory and adds untracked discovered items.
    async fn import_library(&self, id: i64) -> Result<LibraryImportResponse>;
    /// Lists discovered files on disk parsed through their bound plugin.
    async fn list_discovered_files(&self, plugin: Option<&str>) -> Result<Vec<DiscoveredFileView>>;
    /// Adds a single discovered library file into `media_items`.
    async fn add_discovered_file(&self, file_id: i64) -> Result<MediaItemRow>;
    /// Removes a watched library directory.
    async fn delete_library(&self, id: i64) -> Result<()>;
    /// Lists stored API keys (metadata only).
    async fn list_api_keys(&self) -> Result<Vec<annatarr_core::api::ApiKeyInfo>>;
    /// Creates a new named API key and returns its plaintext secret once.
    async fn create_api_key(
        &self,
        req: &annatarr_core::api::CreateApiKeyRequest,
    ) -> Result<annatarr_core::api::CreatedApiKey>;
    /// Revokes an API key by ID.
    async fn revoke_api_key(&self, id: i64) -> Result<annatarr_core::api::ApiKeyInfo>;
    /// Permanently deletes an API key by ID.
    async fn delete_api_key(&self, id: i64) -> Result<()>;
    /// Verifies a plaintext API key against the core daemon.
    async fn verify_api_key(
        &self,
        raw_key: &str,
    ) -> Result<annatarr_core::api::VerifyApiKeyResponse>;
    /// Forwards an already-authorized REST request to the core daemon.
    async fn dispatch_raw(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> Result<annatarr_core::api::ApiResponse>;
}

#[async_trait]
impl CoreApiClient for UnixApiClient {
    async fn change_catalog(&self, change: &Change) -> Result<bool> {
        UnixApiClient::change_catalog(self, change).await
    }
    async fn seerr(&self, req: &SeerrRequest) -> Result<SeerrReply> {
        UnixApiClient::seerr(self, req).await
    }
    async fn connections(&self, req: &ConnectionRequest) -> Result<ConnectionReply> {
        UnixApiClient::connections(self, req).await
    }
    async fn search(&self, request: &SearchRequest) -> Result<SearchReply> {
        UnixApiClient::search(self, request).await
    }
    async fn discovery_sources(&self) -> Result<Vec<Source>> {
        UnixApiClient::discovery_sources(self).await
    }
    async fn discover(&self, source: &Source, page: u32) -> Result<Page> {
        UnixApiClient::discover(self, source, page).await
    }
    async fn movie_match(&self, req: &MovieRequest) -> Result<serde_json::Value> {
        UnixApiClient::movie_match(self, req).await
    }
    async fn summary(&self) -> Result<LibrarySummary> {
        UnixApiClient::summary(self).await
    }
    async fn recent(&self) -> Result<Vec<MediaItemRow>> {
        UnixApiClient::recent(self).await
    }
    async fn health(&self) -> Result<HealthStatus> {
        UnixApiClient::health(self).await
    }
    async fn runtime_settings(&self) -> Result<annatarr_core::config::RuntimeSettingsView> {
        UnixApiClient::runtime_settings(self).await
    }
    async fn save_runtime_settings(
        &self,
        settings: &annatarr_core::config::RuntimeSettings,
    ) -> Result<annatarr_core::config::RuntimeSettingsView> {
        UnixApiClient::save_runtime_settings(self, settings).await
    }
    async fn schemas(&self) -> Result<Vec<LoadedPlugin>> {
        UnixApiClient::schemas(self).await
    }
    async fn tmdb_status(&self) -> Result<TmdbStatus> {
        UnixApiClient::tmdb_status(self).await
    }
    async fn update_tmdb(&self, value: Option<&str>) -> Result<TmdbResult> {
        UnixApiClient::update_tmdb(self, value).await
    }
    async fn save_settings(&self, name: &str, values: &BTreeMap<String, String>) -> Result<()> {
        UnixApiClient::save_settings(self, name, values).await
    }
    async fn dormant_plugins(&self) -> Result<Vec<String>> {
        UnixApiClient::dormant_plugins(self).await
    }
    async fn purge_plugin(&self, name: &str, confirmation: &str) -> Result<()> {
        UnixApiClient::purge_plugin(self, name, confirmation).await
    }
    async fn plugins(&self) -> Result<Vec<PluginStatus>> {
        UnixApiClient::plugins(self).await
    }
    async fn plugin_updates(&self) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot> {
        UnixApiClient::plugin_updates(self).await
    }
    async fn check_plugin_updates(
        &self,
    ) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot> {
        UnixApiClient::check_plugin_updates(self).await
    }
    async fn update_plugin(
        &self,
        name: &str,
    ) -> Result<annatarr_core::api::service::PluginUpdateResult> {
        UnixApiClient::update_plugin(self, name).await
    }
    async fn update_all_plugins(
        &self,
    ) -> Result<annatarr_core::api::service::PluginUpdateAllResult> {
        UnixApiClient::update_all_plugins(self).await
    }
    async fn install_plugin(
        &self,
        name: &str,
        req: &annatarr_core::api::service::InstallPluginRequest,
    ) -> Result<annatarr_core::api::service::PluginUpdateResult> {
        UnixApiClient::install_plugin(self, name, req).await
    }
    async fn disable_plugin(&self, name: &str) -> Result<()> {
        UnixApiClient::disable_plugin(self, name).await
    }
    async fn reload_plugin(&self, name: &str) -> Result<LoadedPlugin> {
        UnixApiClient::reload_plugin(self, name).await
    }
    async fn list_media(&self, plugin: Option<&str>) -> Result<Vec<MediaItemRow>> {
        UnixApiClient::list_media(self, plugin).await
    }
    async fn get_media(&self, id: i64) -> Result<MediaItemRow> {
        UnixApiClient::get_media(self, id).await
    }
    async fn entities(&self, id: i64) -> Result<Vec<Entity>> {
        UnixApiClient::entities(self, id).await
    }
    async fn monitor_entity(&self, id: i64, child: i64, monitored: bool) -> Result<()> {
        UnixApiClient::monitor_entity(self, id, child, monitored).await
    }
    async fn create_media(&self, req: &CreateMediaRequest) -> Result<MediaItemRow> {
        UnixApiClient::create_media(self, req).await
    }
    async fn update_media(&self, id: i64, req: &UpdateMediaRequest) -> Result<MediaItemRow> {
        UnixApiClient::update_media(self, id, req).await
    }
    async fn delete_media(&self, id: i64) -> Result<()> {
        UnixApiClient::delete_media(self, id).await
    }
    async fn enrich_media(&self, id: i64) -> Result<MediaItemRow> {
        UnixApiClient::enrich_media(self, id).await
    }
    async fn list_candidates(&self) -> Result<Vec<CandidateView>> {
        UnixApiClient::list_candidates(self).await
    }
    async fn approve_candidate(&self, id: i64) -> Result<serde_json::Value> {
        UnixApiClient::approve_candidate(self, id).await
    }
    async fn reject_candidate(&self, id: i64) -> Result<serde_json::Value> {
        UnixApiClient::reject_candidate(self, id).await
    }
    async fn list_grabs(&self) -> Result<Vec<GrabView>> {
        UnixApiClient::list_grabs(self).await
    }
    async fn queue(&self) -> Result<QueueSnapshotResponse> {
        UnixApiClient::queue(self).await
    }
    async fn list_file_events(&self) -> Result<Vec<FileEventRow>> {
        UnixApiClient::list_file_events(self).await
    }
    async fn list_indexers(&self) -> Result<Vec<DefinitionRow>> {
        UnixApiClient::list_indexers(self).await
    }
    async fn reload_indexers(&self) -> Result<Vec<DefinitionRow>> {
        UnixApiClient::reload_indexers(self).await
    }
    async fn poll_feeds(&self) -> Result<PollResponse> {
        UnixApiClient::poll_feeds(self, None).await
    }
    async fn list_libraries(&self) -> Result<Vec<LibraryView>> {
        UnixApiClient::list_libraries(self).await
    }
    async fn create_library(&self, req: &CreateLibraryRequest) -> Result<LibraryView> {
        UnixApiClient::create_library(self, req).await
    }
    async fn scan_library(&self, id: i64) -> Result<LibraryScanResponse> {
        UnixApiClient::scan_library(self, id).await
    }
    async fn import_library(&self, id: i64) -> Result<LibraryImportResponse> {
        UnixApiClient::import_library(self, id).await
    }
    async fn list_discovered_files(&self, plugin: Option<&str>) -> Result<Vec<DiscoveredFileView>> {
        UnixApiClient::list_discovered_files(self, plugin).await
    }
    async fn add_discovered_file(&self, file_id: i64) -> Result<MediaItemRow> {
        UnixApiClient::add_discovered_file(self, file_id).await
    }
    async fn delete_library(&self, id: i64) -> Result<()> {
        UnixApiClient::delete_library(self, id).await
    }
    async fn list_api_keys(&self) -> Result<Vec<annatarr_core::api::ApiKeyInfo>> {
        UnixApiClient::list_api_keys(self).await
    }
    async fn create_api_key(
        &self,
        req: &annatarr_core::api::CreateApiKeyRequest,
    ) -> Result<annatarr_core::api::CreatedApiKey> {
        UnixApiClient::create_api_key(self, req).await
    }
    async fn revoke_api_key(&self, id: i64) -> Result<annatarr_core::api::ApiKeyInfo> {
        UnixApiClient::revoke_api_key(self, id).await
    }
    async fn delete_api_key(&self, id: i64) -> Result<()> {
        UnixApiClient::delete_api_key(self, id).await
    }
    async fn verify_api_key(
        &self,
        raw_key: &str,
    ) -> Result<annatarr_core::api::VerifyApiKeyResponse> {
        UnixApiClient::verify_api_key(self, raw_key).await
    }
    async fn dispatch_raw(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> Result<annatarr_core::api::ApiResponse> {
        UnixApiClient::dispatch_raw(self, method, path_and_query, body).await
    }
}

/// Web UI authentication configuration.
#[derive(Debug, Clone)]
pub struct WebAuthConfig {
    /// Expected login username.
    pub username: String,
    /// Expected login password.
    pub password: String,
    /// Whether to mark the session cookie `Secure`.
    pub cookie_secure: bool,
}

#[derive(Clone)]
struct SessionEntry {
    username: String,
    csrf_token: String,
    expires_at: Instant,
    #[cfg(feature = "search")]
    searches: search::History,
    pending: Vec<matching::Pending>,
}

#[derive(Clone)]
pub struct WebState {
    api: Arc<dyn CoreApiClient>,
    auth: WebAuthConfig,
    sessions: Arc<RwLock<HashMap<String, SessionEntry>>>,
}

impl WebState {
    /// Creates a new [`WebState`] around a [`CoreApiClient`] and auth credentials.
    pub fn new(api: Arc<dyn CoreApiClient>, auth: WebAuthConfig) -> Self {
        Self {
            api,
            auth,
            sessions: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn create_session(&self, username: &str) -> (String, String) {
        let sid = random_hex(32);
        let csrf = random_hex(32);
        if let Ok(mut map) = self.sessions.write() {
            map.retain(|_, v| v.expires_at > Instant::now());
            map.insert(
                sid.clone(),
                SessionEntry {
                    username: username.to_owned(),
                    csrf_token: csrf.clone(),
                    expires_at: Instant::now() + SESSION_TTL,
                    #[cfg(feature = "search")]
                    searches: Default::default(),
                    pending: Vec::new(),
                },
            );
        }
        (sid, csrf)
    }

    fn validate_session(&self, headers: &HeaderMap) -> Option<(String, SessionEntry)> {
        let cookie_hdr = headers.get(COOKIE)?.to_str().ok()?;
        let sid = extract_cookie(cookie_hdr, SESSION_COOKIE_NAME)?;
        let map = self.sessions.read().ok()?;
        let entry = map.get(&sid)?;
        if entry.expires_at <= Instant::now() {
            return None;
        }
        Some((sid, entry.clone()))
    }

    fn destroy_session(&self, sid: &str) {
        if let Ok(mut map) = self.sessions.write() {
            map.remove(sid);
        }
    }
}

/// Builds the Axum router for `annatarr-web`.
pub fn build_router(state: WebState) -> Router {
    let router = Router::new();
    #[cfg(feature = "search")]
    let router = router.merge(search::routes());
    router
        .route("/static/style.css", get(serve_css))
        .route("/static/annatarr.png", get(serve_logo))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout_submit))
        .route("/", get(dashboard::page))
        .route("/requests", get(seerr::page))
        .route("/requests/{id}/{decision}", post(seerr::decide))
        .route("/system/status", get(dashboard::status))
        .route("/static/demo.png", get(dashboard::posters))
        .route("/feeds/poll", post(poll_feeds_action))
        .route("/movies/match", post(matching::action))
        .route("/{plugin}/{title}", get(media_edit_page))
        .route("/libraries/manage", post(catalog::manage))
        .route("/library/{plugin}/title/{title}", get(media_edit_page))
        .route("/library/{plugin}", get(library_page))
        .route(
            "/library/{plugin}/add",
            get(media_add_page).post(media_create_action),
        )
        .route(
            "/library/{plugin}/discovered/{file_id}/add",
            post(discovered_file_add_action),
        )
        .route(
            "/library/{plugin}/{id}/edit",
            get(legacy_detail).post(media_edit_action),
        )
        .route(
            "/library/{plugin}/{id}/entities/{child}",
            post(entity_action),
        )
        .route("/library/{plugin}/{id}/delete", post(media_delete_action))
        .route("/library/{plugin}/{id}/enrich", post(media_enrich_action))
        .route("/candidates", get(candidates_page))
        .route("/candidates/{id}/approve", post(candidate_approve_action))
        .route("/candidates/{id}/reject", post(candidate_reject_action))
        .route("/grabs", get(grabs_page))
        .route("/discover", get(discover::page))
        .route("/calendar", get(calendar::page))
        .route("/missing", get(missing_page))
        .route("/queue", get(queue_page))
        .route("/file-events", get(file_events_page))
        .route("/metadata", get(metadata::page).post(metadata::save))
        .route("/api/v1/{*rest}", axum::routing::any(api_keys::proxy_api))
        .route("/settings/api-keys/create", post(api_keys::create_action))
        .route(
            "/settings/api-keys/{id}/revoke",
            post(api_keys::revoke_action),
        )
        .route(
            "/settings/api-keys/{id}/delete",
            post(api_keys::delete_action),
        )
        .route("/settings/data/purge", post(presentation::purge_action))
        .route("/settings/general", post(presentation::general_settings_action))
        .route(
            "/settings/plugins/check-updates",
            post(presentation::check_plugin_updates_action),
        )
        .route(
            "/settings/plugins/update-all",
            post(presentation::update_all_plugins_action),
        )
        .route(
            "/settings/plugins/{plugin}/update",
            post(presentation::update_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/install",
            post(presentation::install_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/disable",
            post(presentation::disable_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/reload",
            post(presentation::reload_plugin_action),
        )
        .route("/settings", get(presentation::settings_page))
        .route("/settings/{plugin}", post(presentation::settings_action))
        .route("/libraries", get(libraries_page))
        .route("/libraries/add", post(library_create_action))
        .route("/libraries/{id}/scan", post(library_scan_action))
        .route("/libraries/{id}/import", post(library_import_action))
        .route("/libraries/{id}/delete", post(library_delete_action))
        .route("/indexers", get(connections::page).post(connections::save))
        .route(
            "/download-clients",
            get(connections::page).post(connections::save),
        )
        .route("/indexers/reload", post(indexers_reload_action))
        .with_state(state)
}

/// Escapes all HTML-significant characters so plugin/feed text can never inject markup or scripts.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn security_headers_html(status: StatusCode, body: String) -> Response {
    let mut resp = (status, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    h.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    resp
}

async fn serve_logo() -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "image/png")],
        include_bytes!("annatarr.png").as_slice(),
    )
}

async fn serve_css() -> Response {
    let css = include_str!("style.css");
    let mut resp = (StatusCode::OK, css).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    h.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[derive(Debug, Deserialize)]
struct LoginQuery {
    error: Option<String>,
}

async fn login_page(Query(q): Query<LoginQuery>) -> Response {
    let err_html = if q.error.is_some() {
        r#"<p class="error">Invalid username or password.</p>"#
    } else {
        ""
    };
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Annatarr login</title><link rel="stylesheet" href="/static/style.css"></head>
<body class="login"><main><div class="card">
<h1>{logo}Annatarr</h1><p>Sign in to your media library</p>
{err_html}
<form method="post" action="/login">
  <div class="field-row"><label>Username</label><input type="text" name="username" required autocomplete="username"></div>
  <div class="field-row"><label>Password</label><input type="password" name="password" required autocomplete="current-password"></div>
  <button type="submit">Sign In</button>
</form>
</div></main></body></html>"#,
        logo = dashboard::icon("film")
    );
    security_headers_html(StatusCode::OK, html)
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

async fn login_submit(State(state): State<WebState>, Form(form): Form<LoginForm>) -> Response {
    let u_ok = ct_eq(&form.username, &state.auth.username);
    let p_ok = ct_eq(&form.password, &state.auth.password);
    if !(u_ok && p_ok) {
        return security_headers_html(
            StatusCode::UNAUTHORIZED,
            r#"<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><link rel="stylesheet" href="/static/style.css"></head><body><main><div class="card"><p class="error">Invalid credentials.</p><a href="/login">Back to login</a></div></main></body></html>"#.to_owned(),
        );
    }

    let (sid, _csrf) = state.create_session(&form.username);
    let secure_attr = if state.auth.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/{secure_attr}");
    let mut resp = Redirect::to("/").into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    resp
}

async fn logout_submit(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((sid, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    state.destroy_session(&sid);
    let clear = format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    let mut resp = Redirect::to("/login").into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp
}

async fn render_layout(
    state: &WebState,
    sess: &SessionEntry,
    title: &str,
    body_html: &str,
) -> String {
    let (plugins, summary) = tokio::join!(state.api.schemas(), state.api.summary());
    let mut plugins = plugins.unwrap_or_default();
    plugins.sort_by_key(|p| p.schema.display_name.to_lowercase());
    dashboard::shell(sess, title, body_html, &plugins, summary.ok().as_ref())
}

async fn poll_feeds_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.poll_feeds().await.is_err() {
        return action_failed();
    }
    Redirect::to("/candidates").into_response()
}

#[derive(Debug, Deserialize)]
struct LibraryQuery {
    view: Option<String>,
    q: Option<String>,
}

async fn library_page(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin_name): Path<String>,
    Query(query): Query<LibraryQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };

    if let Some(slug) = catalog::legacy(&state, &plugin_name).await {
        let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Redirect::to(&format!("/library/{slug}{query}")).into_response();
    }
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        let html = render_layout(
            &state,
            &sess,
            "Not Found",
            r#"<div class="card"><h1>Plugin not found</h1></div>"#,
        )
        .await;
        return security_headers_html(StatusCode::NOT_FOUND, html);
    };

    let mut items = state
        .api
        .list_media(Some(&loaded.name))
        .await
        .unwrap_or_default();

    let paths = detail_paths(&items);
    let search_q = query.q.unwrap_or_default();
    if !search_q.trim().is_empty() {
        let needle = search_q.trim().to_ascii_lowercase();
        let searchable_fields: Vec<&str> = loaded
            .schema
            .fields
            .iter()
            .filter(|f| f.searchable)
            .map(|f| f.name.as_str())
            .collect();
        items.retain(|item| {
            if item.title.to_ascii_lowercase().contains(&needle) {
                return true;
            }
            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(&item.properties_json) {
                return searchable_fields.iter().any(|fname| {
                    obj.get(*fname)
                        .map(|v| v.to_string().to_ascii_lowercase().contains(&needle))
                        .unwrap_or(false)
                });
            }
            false
        });
    }

    let hints = &loaded.schema.ui.library;
    let layout = match query.view.as_deref() {
        Some(view @ ("poster_grid" | "cover_grid" | "data_table")) => view,
        _ => &hints.layout,
    };
    let collection = if items.is_empty() {
        "<p>No titles found. Use Add to import a file or track a new title.</p>".to_owned()
    } else if matches!(layout, "poster_grid" | "cover_grid") {
        presentation::grid(&loaded, &items, &paths, layout, &sess.csrf_token)
    } else {
        let columns = presentation::fields(&loaded.schema, &hints.columns);
        let mut field_headers = String::new();
        for f in &columns {
            let _ = write!(field_headers, "<th>{}</th>", escape_html(&f.label));
        }

        let mut rows_html = String::new();
        for item in &items {
            let props: serde_json::Value = serde_json::from_str(&item.properties_json)
                .unwrap_or_else(|_| serde_json::json!({}));
            let mut cells = String::new();
            for f in &columns {
                let val_str = format_prop_for_display(props.get(&f.name));
                let _ = write!(cells, "<td>{}</td>", escape_html(&val_str));
            }

            let enrich_btn = if loaded.enrich_enabled {
                format!(
                    r#"<form class="inline" method="post" action="/library/{}/{}/enrich"><input type="hidden" name="_csrf" value="{}"><button type="submit">Refresh metadata</button></form>"#,
                    escape_html(&loaded.name),
                    item.id,
                    escape_html(&sess.csrf_token)
                )
            } else {
                String::new()
            };

            let _ = write!(
                rows_html,
                r#"<tr><td>{}</td><td>{}</td>{}<td>{}</td><td>
  <a href="{}">Details</a>
  {enrich_btn}
</td></tr>"#,
                escape_html(&item.title),
                if item.monitored != 0 { "yes" } else { "no" },
                cells,
                escape_html(item.enrich_status.as_deref().unwrap_or("-")),
                paths[&item.id],
            );
        }

        format!(
            "<table><thead><tr><th>Title</th><th>Monitored</th>{field_headers}<th>Metadata status</th><th>Actions</th></tr></thead><tbody>{rows_html}</tbody></table>"
        )
    };
    let body = format!(
        r#"<div class="card">
<div class="section-head"><h1>{display}</h1><a class="add-link" href="/library/{pname}/add">+ Add to {display}</a></div>
<form method="get" action="/library/{pname}">
  <input type="text" name="q" value="{sq}" placeholder="Search title or searchable fields">
  <button type="submit" name="view" value="{layout}">Filter</button>
  <div class="view-options" role="group" aria-label="View">
    <span>View</span>
    <button name="view" value="poster_grid" aria-pressed="{posters}">Posters</button>
    <button name="view" value="cover_grid" aria-pressed="{covers}">Covers</button>
    <button name="view" value="data_table" aria-pressed="{table}">Table</button>
  </div>
</form>
{collection}
</div>"#,
        display = escape_html(&loaded.schema.display_name),
        pname = escape_html(&loaded.name),
        sq = escape_html(&search_q),
        posters = layout == "poster_grid",
        covers = layout == "cover_grid",
        table = layout == "data_table",
        layout = escape_html(layout),
    );
    let page = render_layout(&state, &sess, &loaded.schema.display_name, &body).await;
    security_headers_html(StatusCode::OK, page)
}

#[derive(serde::Deserialize)]
struct AddQuery {
    title: Option<String>,
    mode: Option<String>,
}

async fn media_add_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
    Query(query): Query<AddQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(slug) = catalog::legacy(&state, &plugin).await {
        let suffix = if query.mode.as_deref() == Some("import") {
            "?mode=import"
        } else {
            ""
        };
        return Redirect::to(&format!("/library/{slug}/add{suffix}")).into_response();
    }
    let Some(loaded) = catalog::schemas(&state)
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.name == plugin)
    else {
        return security_headers_html(StatusCode::NOT_FOUND, "<h1>Plugin not found</h1>".into());
    };
    let catalog = state
        .api
        .summary()
        .await
        .ok()
        .and_then(|s| s.catalogs.into_iter().find(|c| c.slug == plugin));
    let monitored = catalog.as_ref().is_none_or(|c| c.monitored);
    let default_no = if monitored { "" } else { " selected" };
    let pname = escape_html(&plugin);
    let display = escape_html(&loaded.schema.display_name);
    let csrf = escape_html(&sess.csrf_token);
    let importing = query.mode.as_deref() == Some("import");
    let content = if importing {
        let movie = loaded.schema.media_type == "movie";
        let files = import_panel(&state, &plugin, &csrf, movie).await;
        let (submit, help) = if movie {
            (
                "Scan folder for review",
                "Review and confirm each movie before linking it. Files stay in place.",
            )
        } else {
            (
                "Add folder and match files",
                "Scan subfolders, match files to existing titles and add new titles automatically. Files stay in place.",
            )
        };
        format!(
            r#"<form method="post" action="/libraries/add">
        <input type="hidden" name="_csrf" value="{csrf}">
        <input type="hidden" name="plugin_name" value="{pname}">
        <label>Folder on the server <input name="path" placeholder="/media" required></label>
        <button type="submit">{submit}</button>
        </form>
        <p>{help}</p>
        <h2>Unlinked files</h2>
        <a href="/libraries">Manage folders and scan for files</a>{files}"#
        )
    } else {
        let suggested = query.title.as_deref().unwrap_or_default();
        let title = escape_html(suggested);
        let search = if loaded.schema.media_type == "movie" && loaded.enrich_enabled {
            matching::form(&plugin, &csrf, suggested, None, None)
        } else {
            String::new()
        };
        let form_fields_html = render_schema_form_fields(
            &loaded.schema,
            None,
            catalog.as_ref().map(|c| c.quality.as_str()),
        );
        format!(
            r#"{search}<p>Track a title without a file on disk.</p>
<form method="post" action="/library/{pname}/add">
  <input type="hidden" name="_csrf" value="{csrf}">
  <div class="field-row"><label>Title *</label><input type="text" name="title" value="{title}" required></div>
  <div class="field-row"><label>Monitored</label><select name="monitored"><option value="true">Yes</option><option value="false"{default_no}>No</option></select></div>
  {form_fields_html}
  <button type="submit">Add to {display}</button>
</form>
"#
        )
    };
    let body = format!(
        r#"<div class="card">
    <div class="section-head"><h1>Add to {display}</h1><a href="/library/{pname}">Back to {display}</a></div>
    <div class="add-tabs"><a aria-current="{new}" href="/library/{pname}/add">Add new</a>
    <a aria-current="{importing}" href="/library/{pname}/add?mode=import">Import and match</a></div>
    {content}</div>"#,
        new = !importing
    );
    let page = render_layout(
        &state,
        &sess,
        &format!("Add to {}", loaded.schema.display_name),
        &body,
    )
    .await;
    security_headers_html(StatusCode::OK, page)
}

async fn import_panel(state: &WebState, plugin: &str, csrf: &str, movie: bool) -> String {
    let Ok(files) = state.api.list_discovered_files(Some(plugin)).await else {
        return "<p>Could not load files on disk.</p>".into();
    };
    let mut rows = String::new();
    for f in files {
        if !f.linked_media_ids.is_empty() {
            continue;
        }
        let label = if movie && f.suggested_media_id.is_some() {
            "Confirm suggested link"
        } else if movie {
            "Confirm parsed title"
        } else if f.suggested_media_id.is_some() {
            "Link to existing"
        } else {
            "Import as new"
        };
        let mut action = format!(
            r#"<form class="inline" method="post" action="/library/{}/discovered/{}/add"><input type="hidden" name="_csrf" value="{csrf}"><button type="submit">{label}</button></form>"#,
            escape_html(plugin),
            f.file_id
        );
        if movie {
            if f.suggested_media_id.is_none() && f.suggested_properties["year"].is_null() {
                action.clear();
            }
            action.push_str(&matching::form(
                plugin,
                csrf,
                &f.suggested_title,
                Some(f.file_id),
                None,
            ));
        }
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{action}</td></tr>",
            escape_html(&f.suggested_title),
            escape_html(&format_discovered_props(&f.suggested_properties)),
            escape_html(f.quality.as_deref().unwrap_or("-")),
            escape_html(&format_bytes(f.size_bytes)),
            escape_html(&f.file_path)
        );
    }
    if rows.is_empty() {
        return "<p>No unlinked files found.</p>".into();
    }
    format!(
        "<table><thead><tr><th>Parsed Title</th><th>Parsed Fields</th><th>Quality</th><th>Size</th><th>Path</th><th>Action</th></tr></thead><tbody>{rows}</tbody></table>"
    )
}

fn file_button(file: &DiscoveredFileView, label: &str) -> String {
    format!(
        r#"<button class="file-button" commandfor="file-{}" command="show-modal">{}</button>"#,
        file.file_id,
        escape_html(label)
    )
}

fn file_dialog(file: &DiscoveredFileView, title: &str, location: &str) -> String {
    let kind = if file.linked_media_ids.is_empty() {
        "Suggested match"
    } else {
        "Linked"
    };
    format!(
        r#"<dialog class="file-detail" id="file-{id}" aria-labelledby="file-title-{id}">
      <div class="dialog-bar"><h2 id="file-title-{id}">{title} · {location}</h2>
      <button commandfor="file-{id}" command="close" aria-label="Close">×</button></div>
      <dl class="metadata"><dt>Path</dt><dd><code>{path}</code></dd>
      <dt>Size</dt><dd>{size}</dd><dt>Quality</dt><dd>{quality}</dd>
      <dt>Status</dt><dd>{kind}</dd></dl>
      <div class="dialog-buttons"><button commandfor="file-{id}" command="close">Close</button></div>
    </dialog>"#,
        id = file.file_id,
        title = escape_html(title),
        location = escape_html(location),
        path = escape_html(&file.file_path),
        size = format_bytes(file.size_bytes),
        quality = escape_html(file.quality.as_deref().unwrap_or("Unknown"))
    )
}

async fn discovered_file_add_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, file_id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if !state
        .api
        .list_discovered_files(Some(&plugin_name))
        .await
        .is_ok_and(|files| {
            files
                .iter()
                .any(|f| f.file_id == file_id && f.library_slug == plugin_name)
        })
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(err) = state.api.add_discovered_file(file_id).await {
        let html = render_layout(
            &state,
            &sess,
            "Add Discovered File Error",
            &format!(
                r#"<div class="card"><p class="error">{}</p><a href="/library/{}">Back</a></div>"#,
                escape_html(&err.to_string()),
                escape_html(&plugin_name)
            ),
        )
        .await;
        return security_headers_html(StatusCode::BAD_REQUEST, html);
    }
    Redirect::to(&format!("/library/{plugin_name}")).into_response()
}

async fn media_create_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin_name): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }

    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            "<h1>Plugin not found</h1>".to_owned(),
        );
    };

    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let properties = match extract_schema_properties(&loaded.schema, &fields) {
        Ok(p) => p,
        Err(err) => {
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
            );
        }
    };

    if let Err(err) = state
        .api
        .create_media(&CreateMediaRequest {
            plugin_name: loaded.name.clone(),
            title,
            monitored,
            properties,
            enrich: false,
        })
        .await
    {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
        );
    }

    Redirect::to(&format!("/library/{}", loaded.name)).into_response()
}

fn entity_panel(
    plugin: &LoadedPlugin,
    nodes: &[Entity],
    csrf: &str,
    expanded: bool,
    files: &[DiscoveredFileView],
    labels: &mut HashMap<i64, Vec<String>>,
) -> String {
    let mut by_entity = HashMap::<i64, Vec<&DiscoveredFileView>>::new();
    for file in files {
        for &id in &file.linked_entity_ids {
            by_entity.entry(id).or_default().push(file);
        }
    }
    let mut controls = HashMap::new();
    let mut paths = HashMap::new();
    let accordion = plugin
        .schema
        .ui
        .sections
        .iter()
        .find(|s| s.component == "accordion");
    let mut groups = BTreeMap::<i64, Vec<String>>::new();
    let mut group_of = HashMap::new();
    let mut counts = HashMap::<i64, (usize, usize)>::new();
    for node in nodes {
        let Some(parent) = node.parent_id else {
            continue;
        };
        let label = plugin
            .schema
            .fields
            .iter()
            .find(|f| f.name == node.kind)
            .map(|f| f.label.as_str())
            .unwrap_or(&node.kind);
        let prefix = paths
            .get(&parent)
            .map(|s| format!("{s} / "))
            .unwrap_or_default();
        let name = format!("{prefix}{label} {}", node.value);
        paths.insert(node.id, name.clone());
        let status = if node.effective {
            "Monitored"
        } else if node.monitored {
            "Paused by parent"
        } else {
            "Paused"
        };
        let action = if node.monitored { "Pause" } else { "Resume" };
        let group = if accordion.is_some_and(|s| {
            s.entity
                .as_ref()
                .map_or(node.depth == 1, |v| v == &node.kind)
        }) {
            node.id
        } else {
            *group_of.get(&parent).unwrap_or(&0)
        };
        group_of.insert(node.id, group);
        if node.depth as usize == plugin.schema.hierarchy.len() {
            let (available, total) = counts.entry(group).or_default();
            *available += usize::from(node.file_count > 0);
            *total += 1;
        }
        let control = format!(
            r#"<form method="post" action="/library/{}/{}/entities/{}">
            <input type="hidden" name="_csrf" value="{}">
            <button class="secondary" name="monitored" value="{}">{action}</button></form>"#,
            escape_html(&plugin.name),
            node.media_id,
            node.id,
            escape_html(csrf),
            !node.monitored
        );
        let linked = by_entity
            .get(&node.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if group == node.id {
            controls.insert(group, control.clone());
            groups.entry(group).or_default();
            if linked.is_empty() {
                continue;
            }
        }
        let label = match node.title.as_deref().filter(|v| !v.is_empty()) {
            Some(title) => format!("{} · {title}", node.value),
            None => format!("{label} {}", node.value),
        };
        let date = escape_html(node.air_date.as_deref().unwrap_or("—"));
        let mut quality = String::new();
        for (index, file) in linked.iter().enumerate() {
            labels.entry(file.file_id).or_default().push(name.clone());
            let mut text = file.quality.clone().unwrap_or_else(|| "File".into());
            if linked.len() > 1 {
                text.push_str(&format!(" · {}", index + 1));
            }
            quality.push_str(&file_button(file, &text));
        }
        let title = if let [file] = linked {
            file_button(file, &label)
        } else {
            escape_html(&label)
        };
        groups.entry(group).or_default().push(format!(
            r#"<tr><td>{title}</td><td>{date}</td><td>{quality}</td><td>{status}</td><td>{control}</td></tr>"#
        ));
    }
    if groups.is_empty() {
        return "<p>Import files from a library to see individual monitoring controls.</p>"
            .to_owned();
    }
    let mut contents = String::new();
    for (id, rows) in groups {
        let table = format!(
            "<table><thead><tr><th>Title</th><th>Air date</th><th>Quality</th><th>Status</th><th>Action</th></tr></thead><tbody>{}</tbody></table>",
            rows.concat()
        );
        if let Some(name) = paths.get(&id) {
            let (available, total) = counts.get(&id).copied().unwrap_or_default();
            let open = if expanded { " open" } else { "" };
            let _ = write!(
                contents,
                r#"<div class="season-row"><details class="episode-group"{open}><summary>{}<span class="availability" title="Items with files / known items">{available} / {total}</span></summary>{table}</details>{}</div>"#,
                escape_html(name),
                controls[&id]
            );
        } else {
            contents.push_str(&table);
        }
    }
    format!(r#"<section id="monitoring">{contents}</section>"#)
}

async fn entity_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin, id, child)): Path<(String, i64, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    let Some(enabled) = form_value(&fields, "monitored").and_then(|s| s.parse::<bool>().ok())
    else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            "<h1>Invalid monitoring value</h1>".into(),
        );
    };
    let Ok(item) = state.api.get_media(id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if item.library_slug != plugin {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.api.monitor_entity(id, child, enabled).await.is_err() {
        return action_failed();
    }
    let path = redirect_path(&state, &item).await;
    let separator = if path.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{path}{separator}expand=true#monitoring")).into_response()
}

#[derive(serde::Deserialize)]
struct DetailQuery {
    #[serde(default)]
    expand: bool,
    id: Option<i64>,
}

fn title_slug(title: &str) -> String {
    let mut title = title.to_owned();
    if let Some((base, year)) = title.strip_suffix(')').and_then(|t| t.rsplit_once(" ("))
        && year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
    {
        title = format!("{base} {year}");
    }
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

fn detail_path(item: &MediaItemRow) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    const SAFE: &percent_encoding::AsciiSet =
        &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'~');
    format!(
        "/library/{}/title/{}",
        utf8_percent_encode(&item.library_slug, SAFE),
        utf8_percent_encode(&title_slug(&item.title), SAFE)
    )
}

// Count before filtering so search results keep the same links as the full library.
fn detail_paths(items: &[MediaItemRow]) -> HashMap<i64, String> {
    let mut paths = HashMap::new();
    let mut counts = HashMap::new();
    for item in items {
        let path = detail_path(item);
        *counts.entry(path.clone()).or_insert(0) += 1;
        paths.insert(item.id, path);
    }
    for (id, path) in &mut paths {
        if counts[path] > 1 {
            let _ = write!(path, "?id={id}");
        }
    }
    paths
}

async fn redirect_path(state: &WebState, item: &MediaItemRow) -> String {
    let path = detail_path(item);
    if let Ok(items) = state.api.list_media(Some(&item.library_slug)).await
        && !items
            .iter()
            .any(|other| other.id != item.id && detail_path(other) == path)
    {
        return path;
    }
    format!("{path}?id={}", item.id)
}

async fn legacy_detail(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin, id)): Path<(String, i64)>,
) -> Response {
    if state.validate_session(&headers).is_none() {
        return Redirect::to("/login").into_response();
    }
    match state.api.get_media(id).await {
        Ok(item) if item.library_slug == plugin || item.plugin_name == plugin => {
            Redirect::to(&redirect_path(&state, &item).await).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn media_edit_page(
    Query(query): Query<DetailQuery>,
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, title)): Path<(String, String)>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(slug) = catalog::legacy(&state, &plugin_name).await {
        let path =
            percent_encoding::utf8_percent_encode(&title, percent_encoding::NON_ALPHANUMERIC);
        let suffix = query.id.map(|id| format!("?id={id}")).unwrap_or_default();
        return Redirect::to(&format!("/library/{slug}/title/{path}{suffix}")).into_response();
    }
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            "<h1>Plugin not found</h1>".to_owned(),
        );
    };
    let Ok(items) = state.api.list_media(Some(&plugin_name)).await else {
        return action_failed();
    };
    let candidates = items
        .iter()
        .filter(|item| item.library_slug == plugin_name && query.id.is_none_or(|id| item.id == id));
    // Preserve exact legacy title links and never guess between duplicate slugs.
    let Some(item) = candidates
        .clone()
        .find(|item| item.title == title)
        .or_else(|| {
            let mut matches = candidates.filter(|item| title_slug(&item.title) == title);
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
        .cloned()
    else {
        return security_headers_html(StatusCode::NOT_FOUND, "<h1>Item not found</h1>".into());
    };
    let id = item.id;
    let mut labels = HashMap::new();
    let mut files = state.api.list_discovered_files(Some(&plugin_name)).await;
    if let Ok(rows) = &mut files {
        rows.retain(|f| {
            f.linked_media_ids.contains(&id)
                || (item.media_type != "movie" && f.suggested_media_id == Some(id))
        });
    }
    let rows = files.as_deref().unwrap_or_default();
    let hierarchy = if loaded.schema.hierarchy.is_empty() {
        String::new()
    } else {
        match state.api.entities(id).await {
            Ok(nodes) => entity_panel(
                &loaded,
                &nodes,
                &sess.csrf_token,
                query.expand,
                rows,
                &mut labels,
            ),
            Err(_) => "<p>Monitoring details unavailable.</p>".to_owned(),
        }
    };
    let props: serde_json::Value =
        serde_json::from_str(&item.properties_json).unwrap_or_else(|_| serde_json::json!({}));
    let fields_html = render_schema_form_fields(&loaded.schema, Some(&props), None);
    let mut dialogs = String::new();
    let mut file_summary = String::new();
    let mut paths = String::new();
    if files.is_err() {
        file_summary.push_str("<span>File details unavailable</span>");
    }
    for (index, file) in rows.iter().enumerate() {
        let location = if let Some(names) = labels.get(&file.file_id) {
            names.join(", ")
        } else {
            // Movies and files linked directly to the title have no episode row.
            let label = format!(
                "{} · {}",
                file.quality.as_deref().unwrap_or("File"),
                format_bytes(file.size_bytes)
            );
            let label = if rows.len() > 1 {
                format!("{} · {label}", index + 1)
            } else {
                label
            };
            if item.media_type == "movie" {
                let duration = matching::video_seconds(&state, file.file_id)
                    .await
                    .map(matching::length)
                    .unwrap_or_else(|| "Unavailable".into());
                let _ = write!(
                    paths,
                    "<tr><td><code>{}</code></td><td>Linked</td><td>{duration}</td><td>{}</td></tr>",
                    escape_html(&file.file_path),
                    file_button(file, &label)
                );
            } else {
                file_summary.push_str(&file_button(file, &label));
            }
            label
        };
        dialogs.push_str(&file_dialog(file, &item.title, &location));
    }
    if !paths.is_empty() {
        paths = format!(
            r#"<section class="card"><h2>File paths</h2><table><thead><tr><th>Path</th><th>Status</th><th>Video length</th><th>File details</th></tr></thead><tbody>{paths}</tbody></table></section>"#
        );
    }
    let metadata = presentation::metadata(&loaded.schema, &props);

    let title = escape_html(&item.title);
    let pname = escape_html(&loaded.name);
    let csrf = escape_html(&sess.csrf_token);
    let base = format!("/library/{pname}/{id}");
    let artwork = dashboard::artwork(&item);
    let search = if item.media_type == "movie" {
        let year = props["year"].as_i64().unwrap_or_default();
        let name = item
            .title
            .strip_suffix(&format!(" ({year})"))
            .unwrap_or(&item.title);
        matching::form(&loaded.name, &csrf, name, None, Some(id))
    } else {
        String::new()
    };
    let refresh = if loaded.enrich_enabled
        && (item.media_type != "movie" || props["tmdb_id"].is_string())
    {
        format!(
            r#"<form method="post" action="{base}/enrich"><input type="hidden" name="_csrf" value="{csrf}"><button>{}Refresh metadata</button></form>"#,
            dashboard::icon("refresh")
        )
    } else {
        String::new()
    };
    let mut provider = String::new();
    if let Some(id) = props
        .get("tvmaze_id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
    {
        let _ = write!(
            provider,
            r#"<small>Data from <a href="https://www.tvmaze.com/shows/{id}">TVMaze</a> · <a href="https://creativecommons.org/licenses/by-sa/4.0/">CC BY-SA</a></small> "#
        );
    }
    if props.get("tmdb_id").is_some() {
        provider.push_str("<small>This product uses the TMDB API but is not endorsed or certified by TMDB.</small>");
    }
    let (checked, status) = if item.monitored != 0 {
        (" checked", "Monitored")
    } else {
        ("", "Paused")
    };
    let monitoring = if loaded.schema.hierarchy.is_empty() {
        String::new()
    } else {
        let prefix = query
            .id
            .map(|id| format!("id={id}&amp;"))
            .unwrap_or_default();
        let toggle = if query.expand {
            "Collapse all"
        } else {
            "Expand all"
        };
        format!(
            r##"<a href="#monitoring">{}Monitoring</a><a href="?{prefix}expand={}#monitoring">{}{toggle}</a>"##,
            dashboard::icon("bookmark"),
            !query.expand,
            dashboard::icon("expand")
        )
    };
    let body = format!(
        r##"
<div class="media-tools">
  <a href="/library/{pname}">{library_icon}{library}</a>
  {refresh}
  {monitoring}
  <button commandfor="editor" command="show-modal">{edit}Edit</button>
</div>
<section class="media-hero">
  <div class="backdrop">{artwork}</div>
  {artwork}
  <div class="media-info"><h1>{title}</h1>
  <span class="badge">{bookmark} {status}</span> {file_summary}
  {metadata}{provider}{search}</div>
</section>
{hierarchy}
{paths}
{dialogs}
<dialog id="editor" aria-labelledby="editor-title">
  <div class="dialog-bar"><h2 id="editor-title">Edit · {title}</h2><button commandfor="editor" command="close" aria-label="Close">×</button></div>
  <form method="post" action="{base}/edit">
    <input type="hidden" name="_csrf" value="{csrf}">
    <div class="edit-fields">
      <div class="field-row"><label for="title">Title</label><input id="title" name="title" value="{title}" required></div>
      <div class="field-row"><label for="monitored">Monitored</label>
        <label><input id="monitored" type="checkbox" name="monitored" value="true"{checked}> Monitor this title</label>
        <input type="hidden" name="monitored" value="false">
      </div>
      {fields_html}
    </div>
    <div class="dialog-buttons">
      <button type="button" class="danger" commandfor="remove" command="show-modal">Remove from library</button>
      <button type="button" class="secondary" commandfor="editor" command="close">Cancel</button>
      <button type="submit">Save</button>
    </div>
  </form>
</dialog>
<dialog id="remove" aria-labelledby="delete-title">
  <h2 id="delete-title">Remove {title} from {library}?</h2>
  <p>This removes tracking and leaves the files on disk.</p>
  <form class="dialog-buttons" method="post" action="{base}/delete">
    <input type="hidden" name="_csrf" value="{csrf}">
    <button type="button" class="secondary" commandfor="remove" command="close">Cancel</button>
    <button class="danger" type="submit">Remove from library</button>
  </form>
</dialog>"##,
        library = escape_html(&loaded.schema.display_name),
        library_icon = dashboard::icon(&loaded.schema.ui.icon),
        edit = dashboard::icon("edit"),
        bookmark = dashboard::icon("bookmark")
    );
    let page = render_layout(&state, &sess, &item.title, &body).await;
    security_headers_html(StatusCode::OK, page)
}

async fn media_edit_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if !state
        .api
        .get_media(id)
        .await
        .is_ok_and(|m| m.library_slug == plugin_name)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            "<h1>Plugin not found</h1>".to_owned(),
        );
    };
    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let Ok(properties) = extract_schema_properties(&loaded.schema, &fields) else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            "<h1>Invalid property values</h1>".to_owned(),
        );
    };

    match state
        .api
        .update_media(
            id,
            &UpdateMediaRequest {
                title,
                monitored,
                properties,
            },
        )
        .await
    {
        Ok(item) => Redirect::to(&redirect_path(&state, &item).await).into_response(),
        Err(err) => security_headers_html(
            StatusCode::BAD_REQUEST,
            format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
        ),
    }
}

async fn media_delete_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if !state
        .api
        .get_media(id)
        .await
        .is_ok_and(|m| m.library_slug == plugin_name)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.api.delete_media(id).await.is_err() {
        return action_failed();
    }
    Redirect::to(&format!("/library/{plugin_name}")).into_response()
}

async fn media_enrich_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if !state
        .api
        .get_media(id)
        .await
        .is_ok_and(|m| m.library_slug == plugin_name)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Ok(item) = state.api.get_media(id).await
        && item.media_type == "movie"
    {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        if !props["tmdb_id"].is_string() {
            return Redirect::to(&redirect_path(&state, &item).await).into_response();
        }
    }
    match state.api.enrich_media(id).await {
        Ok(item) => Redirect::to(&redirect_path(&state, &item).await).into_response(),
        Err(error) => {
            let body = format!(
                r#"<section class="card"><h1>Metadata refresh failed</h1><p>{}</p><a href="/library/{}/{id}/edit">Back to details</a></section>"#,
                escape_html(&error.to_string()),
                escape_html(&plugin_name)
            );
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                render_layout(&state, &sess, "Metadata refresh", &body).await,
            );
        }
    }
}

async fn missing_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let (Ok(mut items), Ok(files), Ok(plugins)) = tokio::join!(
        state.api.list_media(None),
        state.api.list_discovered_files(None),
        state.api.schemas(),
    ) else {
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            render_layout(
                &state,
                &sess,
                "Missing",
                "<h1>Missing</h1><p>Library data unavailable.</p>",
            )
            .await,
        );
    };
    items.retain(|item| plugins.iter().any(|p| p.name == item.plugin_name));
    let movie_ids: std::collections::HashSet<_> = items
        .iter()
        .filter(|m| m.media_type == "movie")
        .map(|m| m.id)
        .collect();
    let present: std::collections::HashSet<_> = files
        .iter()
        .flat_map(|file| {
            file.linked_media_ids
                .iter()
                .copied()
                .chain(file.suggested_media_id.filter(|id| !movie_ids.contains(id)))
        })
        .collect();
    let paths = detail_paths(&items);
    let mut rows = String::new();
    for item in items
        .iter()
        .filter(|item| item.monitored != 0 && !present.contains(&item.id))
    {
        let _ = write!(
            rows,
            r#"<tr><td><a href="{}">{}</a></td><td>{}</td></tr>"#,
            escape_html(&paths[&item.id]),
            escape_html(&item.title),
            escape_html(&item.library_slug)
        );
    }
    if rows.is_empty() {
        rows.push_str(r#"<tr><td colspan="2">No missing titles.</td></tr>"#);
    }
    let body = format!(
        r#"<section class="card"><h1>Missing</h1><p>Monitored titles with no matching files in scanned libraries. Partially collected titles are excluded.</p><table><thead><tr><th>Title</th><th>Library</th></tr></thead><tbody>{rows}</tbody></table></section>"#
    );
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, "Missing", &body).await,
    )
}

async fn candidates_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_candidates().await.unwrap_or_default();
    let mut table_rows = String::new();
    for c in &rows {
        let parsed_detail = summarize_parsed_json(&c.candidate.parsed_json);
        let _ = write!(
            table_rows,
            r#"<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><span class="badge">{}</span></td><td>{}</td><td>{}</td><td>
  <form class="inline" method="post" action="/candidates/{}/approve"><input type="hidden" name="_csrf" value="{}"><button type="submit">Approve</button></form>
  <form class="inline" method="post" action="/candidates/{}/reject"><input type="hidden" name="_csrf" value="{}"><button class="danger" type="submit">Reject</button></form>
</td></tr>"#,
            escape_html(c.release_title.as_deref().unwrap_or("-")),
            escape_html(c.release_indexer.as_deref().unwrap_or("-")),
            escape_html(&c.candidate.plugin_name),
            escape_html(c.media_title.as_deref().unwrap_or("-")),
            escape_html(&c.candidate.action),
            escape_html(c.candidate.reason.as_deref().unwrap_or("")),
            escape_html(&parsed_detail),
            c.candidate.id,
            escape_html(&sess.csrf_token),
            c.candidate.id,
            escape_html(&sess.csrf_token),
        );
    }

    let body = format!(
        r#"<div class="card"><h1>Candidates</h1><p>To retry a failed download, check the client queue first, then choose Approve again.</p>
<table><thead><tr><th>Release</th><th>Indexer</th><th>Plugin</th><th>Matched</th><th>Action</th><th>Reason</th><th>Parsed Details</th><th>Review</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Candidates", &body).await;
    security_headers_html(StatusCode::OK, page)
}

fn action_failed() -> Response {
    security_headers_html(
        StatusCode::BAD_GATEWAY,
        "<h1>Action failed</h1><p>Check the daemon and client logs before retrying.</p>".to_owned(),
    )
}

async fn candidate_approve_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if let Err(err) = state.api.approve_candidate(id).await {
        let message = err.to_string();
        let detail = message
            .split_once("Retry available in ")
            .and_then(|(_, rest)| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map(|seconds| format!("Retry available in {seconds} seconds."))
            .unwrap_or_else(|| "Check the download client queue before trying again.".to_owned());
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            format!(
                r#"<h1>Submission failed</h1><p>{detail}</p><a href="/candidates">Back to candidates</a>"#
            ),
        );
    }
    Redirect::to("/candidates").into_response()
}

async fn candidate_reject_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.reject_candidate(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/candidates").into_response()
}

async fn grabs_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_grabs().await.unwrap_or_default();
    let mut table_rows = String::new();
    for g in &rows {
        let _ = write!(
            table_rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(g.release_title.as_deref().unwrap_or("-")),
            escape_html(g.media_title.as_deref().unwrap_or("-")),
            escape_html(&g.grab.client_type),
            escape_html(g.grab.client_ref.as_deref().unwrap_or("-")),
            escape_html(&g.grab.state),
            if g.grab.dry_run != 0 { "yes" } else { "no" },
            escape_html(&g.grab.updated_at),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Grabs</h1>
<table><thead><tr><th>Release</th><th>Media</th><th>Client</th><th>Ref</th><th>State</th><th>Dry Run</th><th>Updated</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Grabs", &body).await;
    security_headers_html(StatusCode::OK, page)
}

async fn queue_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(snap) = state.api.queue().await else {
        return security_headers_html(StatusCode::BAD_GATEWAY, "<h1>Download queue unavailable</h1><p>Check the daemon and configured download clients.</p>".to_owned());
    };
    let mut q_rows = String::new();
    for item in snap.queue.iter().chain(snap.history.iter()) {
        let _ = write!(
            q_rows,
            "<tr><td>{}</td><td>{}</td><td>{:?}</td><td>{:.0}%</td><td>{}</td></tr>",
            escape_html(&item.client_type),
            escape_html(&item.title),
            item.state,
            item.progress * 100.0,
            escape_html(&item.client_ref),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Download Queue &amp; History</h1>
<table><thead><tr><th>Client</th><th>Title</th><th>State</th><th>Progress</th><th>Ref</th></tr></thead>
<tbody>{q_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Queue", &body).await;
    security_headers_html(StatusCode::OK, page)
}

async fn file_events_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_file_events().await.unwrap_or_default();
    let mut table_rows = String::new();
    for ev in &rows {
        let _ = write!(
            table_rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&ev.event_type),
            escape_html(&ev.path),
            ev.size_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            escape_html(&ev.detected_at),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Observed File Events</h1>
<table><thead><tr><th>Event</th><th>Path</th><th>Size</th><th>Detected</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "File Events", &body).await;
    security_headers_html(StatusCode::OK, page)
}

async fn definitions_panel(state: &WebState, sess: &SessionEntry) -> String {
    let defs = state.api.list_indexers().await.unwrap_or_default();
    let mut rows = String::new();
    for d in &defs {
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
            escape_html(&d.name),
            escape_html(&d.kind),
            escape_html(&d.version),
            escape_html(d.previous_version.as_deref().unwrap_or("-")),
            escape_html(&d.sha256.chars().take(12).collect::<String>()),
            escape_html(&d.installed_at),
        );
    }
    format!(
        r#"<details class="card"><summary>Indexer definitions</summary>
<form method="post" action="/indexers/reload"><input type="hidden" name="_csrf" value="{}"><button type="submit">Reload Definitions</button></form>
<table><thead><tr><th>Name</th><th>Kind</th><th>Version</th><th>Previous</th><th>SHA-256</th><th>Installed</th></tr></thead>
<tbody>{rows}</tbody></table></details>"#,
        escape_html(&sess.csrf_token)
    )
}

async fn indexers_reload_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.reload_indexers().await.is_err() {
        return action_failed();
    }
    Redirect::to("/indexers").into_response()
}

async fn render_libraries_view(
    state: &WebState,
    sess: &SessionEntry,
    error_msg: Option<&str>,
) -> String {
    let libs = state.api.list_libraries().await.unwrap_or_default();
    let schemas = state.api.schemas().await.unwrap_or_default();

    if schemas.is_empty() {
        return render_layout(state, sess, "Libraries", r#"<h1>Libraries</h1><p>Enable a plugin and restart Annatarr to add or scan folders. <a href="/settings">Review retained data</a></p>"#).await;
    }
    let summary = state.api.summary().await.ok();
    let catalogs = summary
        .as_ref()
        .map(|s| s.catalogs.as_slice())
        .unwrap_or_default();
    let settings = catalog::settings(catalogs, &schemas, &escape_html(&sess.csrf_token));
    let mut rows = String::new();
    for lib in &libs {
        let scan_label = if schemas
            .iter()
            .any(|s| s.name == lib.plugin_name && s.schema.media_type == "movie")
        {
            "Scan &amp; Review"
        } else {
            "Scan &amp; Add Items"
        };
        let _ = write!(
            rows,
            r#"<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>
  <form class="inline" method="post" action="/libraries/{}/scan"><input type="hidden" name="_csrf" value="{}"><button type="submit">Scan Now</button></form>
  <form class="inline" method="post" action="/libraries/{}/import"><input type="hidden" name="_csrf" value="{}"><button type="submit">{scan_label}</button></form>
  <details><summary>Detach folder</summary><form method="post" action="/libraries/{}/delete"><input type="hidden" name="_csrf" value="{}"><p>Stop watching this folder and clear its file associations? Files stay on disk.</p><button class="danger" type="submit">Confirm detach</button></form></details>
</td></tr>"#,
            escape_html(&lib.path),
            escape_html(
                catalogs
                    .iter()
                    .find(|c| c.id == lib.catalog_id)
                    .map(|c| c.name.as_str())
                    .unwrap_or(&lib.library_slug)
            ),
            lib.file_count,
            escape_html(&lib.created_at),
            lib.id,
            escape_html(&sess.csrf_token),
            lib.id,
            escape_html(&sess.csrf_token),
            lib.id,
            escape_html(&sess.csrf_token),
        );
    }

    let mut plugin_options = String::new();
    for c in catalogs {
        let _ = write!(
            plugin_options,
            r#"<option value="{}">{}</option>"#,
            escape_html(&c.slug),
            escape_html(&c.name)
        );
    }

    let err_html = error_msg
        .map(|m| format!(r#"<p class="error">{}</p>"#, escape_html(m)))
        .unwrap_or_default();

    let body = format!(
        r#"{err_html}{settings}<div class="card">
<h2>Library folders</h2>
<p>Configured directories are observed read-only for existing quality information and live filesystem events.</p>
<table>
  <thead><tr><th>Directory Path</th><th>Library</th><th>Observed Files</th><th>Added</th><th>Actions</th></tr></thead>
  <tbody>{rows}</tbody>
</table>
</div>
<div class="card">
<h2>Add Library Folder</h2>
<form method="post" action="/libraries/add">
  <input type="hidden" name="_csrf" value="{csrf}">
  <div class="field-row"><label>Directory Path *</label><input type="text" name="path" placeholder="/media/shows" required></div>
  <div class="field-row"><label>Library *</label><select name="plugin_name" required>{plugin_options}</select></div>
  <div class="field-row"><label>On adding a folder</label><select name="scan"><option value="import" selected>Scan and import (movies require review)</option><option value="true">Scan only for manual review</option><option value="false">Skip initial scan</option></select></div>
  <button type="submit">Add folder</button>
</form>
</div>"#,
        csrf = escape_html(&sess.csrf_token),
    );
    render_layout(state, sess, "Libraries", &body).await
}

async fn libraries_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let page = render_libraries_view(&state, &sess, None).await;
    security_headers_html(StatusCode::OK, page)
}

async fn library_create_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }

    let path = form_value(&fields, "path").unwrap_or_default();
    let plugin_name = form_value(&fields, "plugin_name").unwrap_or_default();
    let mode = form_value(&fields, "scan");
    let library = match state
        .api
        .create_library(&CreateLibraryRequest {
            path,
            plugin_name,
            // Bulk import already scans the folder.
            scan: mode.as_deref() == Some("true"),
        })
        .await
    {
        Ok(library) => library,
        Err(err) => {
            let page = render_libraries_view(&state, &sess, Some(&err.to_string())).await;
            return security_headers_html(StatusCode::BAD_REQUEST, page);
        }
    };
    if matches!(mode.as_deref(), None | Some("import"))
        && let Err(err) = state.api.import_library(library.id).await
    {
        let message =
            format!("Folder saved, but import failed. Retry with Scan & Add Items. {err}");
        let page = render_libraries_view(&state, &sess, Some(&message)).await;
        return security_headers_html(StatusCode::INTERNAL_SERVER_ERROR, page);
    }

    if mode.as_deref() != Some("false") && is_movie(&state, &library.plugin_name).await {
        return Redirect::to(&format!(
            "/library/{}/add?mode=import",
            library.library_slug
        ))
        .into_response();
    }
    Redirect::to("/libraries").into_response()
}

async fn is_movie(state: &WebState, plugin: &str) -> bool {
    state
        .api
        .schemas()
        .await
        .unwrap_or_default()
        .iter()
        .any(|p| p.name == plugin && p.schema.media_type == "movie")
}

async fn library_scan_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.scan_library(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/libraries").into_response()
}

async fn library_import_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.import_library(id).await.is_err() {
        return action_failed();
    }
    if let Some(lib) = state
        .api
        .list_libraries()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|l| l.id == id)
        && is_movie(&state, &lib.plugin_name).await
    {
        return Redirect::to(&format!("/library/{}/add?mode=import", lib.library_slug))
            .into_response();
    }
    Redirect::to("/libraries").into_response()
}

async fn library_delete_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.delete_library(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/libraries").into_response()
}

fn render_schema_form_fields(
    schema: &MediaSchema,
    existing: Option<&serde_json::Value>,
    quality: Option<&str>,
) -> String {
    let mut ranked_qualities: Vec<&QualityDef> = schema.qualities.iter().collect();
    ranked_qualities.sort_by_key(|q| q.rank);

    let mut out = String::new();
    let mut groups: BTreeMap<String, Vec<&FieldDef>> = BTreeMap::new();
    for f in &schema.fields {
        if matches!(f.name.as_str(), "entity_metadata" | "match_candidates") {
            continue;
        }
        // Hierarchy fields and their sibling inputs describe children, not the title.
        if existing.is_some()
            && f.group.is_some()
            && schema
                .fields
                .iter()
                .any(|child| schema.hierarchy.contains(&child.name) && child.group == f.group)
        {
            if let Some(value) = existing.and_then(|obj| obj.get(&f.name)) {
                let _ = write!(
                    out,
                    r#"<input type="hidden" name="prop_{}" value="{}">"#,
                    escape_html(&f.name),
                    escape_html(&format_prop_for_display(Some(value)))
                );
            }
            continue;
        }
        let grp = f.group.clone().unwrap_or_else(|| "Properties".to_owned());
        groups.entry(grp).or_default().push(f);
    }

    for (group_name, fields) in groups {
        let _ = write!(
            out,
            "<fieldset><legend>{}</legend>",
            escape_html(&group_name)
        );
        for f in fields {
            let current_val = existing
                .and_then(|obj| obj.get(&f.name))
                .map(|v| format_prop_for_display(Some(v)))
                .or_else(|| {
                    quality
                        .filter(|_| f.name == "quality_cutoff")
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let req_attr = if f.required { " required" } else { "" };
            let req_mark = if f.required { " *" } else { "" };
            let input_name = format!("prop_{}", f.name);

            let _ = write!(
                out,
                r#"<div class="field-row"><label for="{}">{}{}</label>"#,
                escape_html(&input_name),
                escape_html(&f.label),
                req_mark
            );
            match f.widget.as_deref() {
                Some("textarea") => {
                    let _ = write!(
                        out,
                        r#"<textarea id="{0}" name="{}" rows="3"{req_attr}>{}</textarea>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                Some("date") => {
                    let _ = write!(
                        out,
                        r#"<input type="date" id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                Some("select") if f.name.contains("quality") => {
                    let _ = write!(
                        out,
                        r#"<select id="{0}" name="{}"{req_attr}><option value="">-- none --</option>"#,
                        escape_html(&input_name)
                    );
                    for q in &ranked_qualities {
                        let sel = if q.label == current_val {
                            " selected"
                        } else {
                            ""
                        };
                        let _ = write!(
                            out,
                            r#"<option value="{}"{sel}>{}</option>"#,
                            escape_html(&q.label),
                            escape_html(&q.label)
                        );
                    }
                    out.push_str("</select>");
                }
                _ if f.kind == "flag" => {
                    let sel_true = if current_val == "true" {
                        " selected"
                    } else {
                        ""
                    };
                    let sel_false = if current_val == "false" {
                        " selected"
                    } else {
                        ""
                    };
                    let _ = write!(
                        out,
                        r#"<select id="{0}" name="{}"><option value="">-- unset --</option><option value="true"{sel_true}>Yes</option><option value="false"{sel_false}>No</option></select>"#,
                        escape_html(&input_name)
                    );
                }
                _ if f.kind == "int" || f.kind == "real" => {
                    let step = if f.kind == "real" {
                        r#" step="any""#
                    } else {
                        ""
                    };
                    let _ = write!(
                        out,
                        r#"<input type="number"{step} id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                _ => {
                    let input_type = if f.kind == "date" { "date" } else { "text" };
                    let _ = write!(
                        out,
                        r#"<input type="{input_type}" id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
            }
            out.push_str("</div>");
        }
        out.push_str("</fieldset>");
    }
    out
}

fn extract_schema_properties(
    schema: &MediaSchema,
    fields: &[(String, String)],
) -> Result<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for f in &schema.fields {
        let key = format!("prop_{}", f.name);
        let Some(raw) = form_value(fields, &key) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = match f.kind.as_str() {
            "int" => {
                let n: i64 = trimmed
                    .parse()
                    .map_err(|_| anyhow::anyhow!("'{}' must be an integer", f.label))?;
                serde_json::Value::Number(n.into())
            }
            "real" => {
                let r: f64 = trimmed
                    .parse()
                    .map_err(|_| anyhow::anyhow!("'{}' must be a number", f.label))?;
                let num = serde_json::Number::from_f64(r)
                    .ok_or_else(|| anyhow::anyhow!("'{}' invalid float", f.label))?;
                serde_json::Value::Number(num)
            }
            "flag" => serde_json::Value::Bool(trimmed == "true"),
            "strings" => {
                let arr: Vec<serde_json::Value> = trimmed
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| serde_json::Value::String(s.to_owned()))
                    .collect();
                serde_json::Value::Array(arr)
            }
            _ => serde_json::Value::String(trimmed.to_owned()),
        };
        map.insert(f.name.clone(), val);
    }
    Ok(serde_json::Value::Object(map))
}

fn format_prop_for_display(val: Option<&serde_json::Value>) -> String {
    match val {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => other.to_string(),
    }
}

fn format_discovered_props(val: &serde_json::Value) -> String {
    let Some(obj) = val.as_object() else {
        return String::new();
    };
    if obj.is_empty() {
        return "-".to_owned();
    }
    obj.iter()
        .map(|(k, v)| format!("{k}={}", format_prop_for_display(Some(v))))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_bytes(bytes: i64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn summarize_parsed_json(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return String::new();
    };
    let quality = val.get("quality").and_then(|v| v.as_str()).unwrap_or("-");
    let title = val
        .get("media_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    format!("{title} [{quality}]")
}

fn form_value(fields: &[(String, String)], key: &str) -> Option<String> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn verify_csrf(fields: &[(String, String)], expected: &str) -> bool {
    form_value(fields, "_csrf")
        .map(|got| ct_eq(&got, expected))
        .unwrap_or(false)
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && constant_time_eq(a.as_bytes(), b.as_bytes())
}

fn extract_cookie(cookie_header: &str, name: &str) -> Option<String> {
    for part in cookie_header.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim() == name
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut buf);
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Ensures unused imports like `LOCATION` don't warn.
const _: () = {
    let _ = LOCATION;
};

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use annatarr_core::api::ApiService;
    use annatarr_core::config::{Config, PluginConfig, PluginGrantsConfig};
    use annatarr_core::daemon::AppContext;
    use annatarr_core::db::Database;
    use http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    struct InMemoryCoreClient {
        api: Arc<ApiService>,
    }

    #[async_trait]
    impl CoreApiClient for InMemoryCoreClient {
        async fn change_catalog(&self, change: &Change) -> Result<bool> {
            let response = self
                .api
                .dispatch("POST", "/api/v1/catalogs", &serde_json::to_vec(change)?)
                .await;
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn seerr(&self, req: &SeerrRequest) -> Result<SeerrReply> {
            let response = self
                .api
                .dispatch("POST", "/api/v1/seerr", &serde_json::to_vec(req)?)
                .await;
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn connections(&self, req: &ConnectionRequest) -> Result<ConnectionReply> {
            let response = self
                .api
                .dispatch("POST", "/api/v1/connections", &serde_json::to_vec(req)?)
                .await;
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn runtime_settings(&self) -> Result<annatarr_core::config::RuntimeSettingsView> {
            let response = self
                .api
                .dispatch("GET", "/api/v1/settings/runtime", &[])
                .await;
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn save_runtime_settings(
            &self,
            settings: &annatarr_core::config::RuntimeSettings,
        ) -> Result<annatarr_core::config::RuntimeSettingsView> {
            let response = self
                .api
                .dispatch(
                    "PUT",
                    "/api/v1/settings/runtime",
                    &serde_json::to_vec(settings)?,
                )
                .await;
            if response.status >= 400 {
                let msg = serde_json::from_slice::<serde_json::Value>(&response.body)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "Failed to save runtime settings".into());
                anyhow::bail!("{msg}");
            }
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn search(&self, request: &SearchRequest) -> Result<SearchReply> {
            match request {
                SearchRequest::Options => Ok(SearchReply::Options {
                    indexers: vec![
                        ("test".into(), "torznab".into()),
                        ("offline".into(), "newznab".into()),
                    ],
                    clients: vec![],
                    dry_run: true,
                }),
                SearchRequest::Query { indexer, query, .. } if indexer == "test" => {
                    Ok(SearchReply::Results {
                        items: vec![annatarr_core::api::service::search::Item {
                            title: format!("<{query}>"),
                            token: "opaque".into(),
                            size: Some(1048576),
                            published: None,
                            seeds: Some(3),
                            leeches: None,
                            categories: vec![],
                            details: None,
                        }],
                    })
                }
                SearchRequest::Query { .. } => anyhow::bail!("simulated outage"),
                _ => self.api.search(request.clone()).await,
            }
        }
        async fn discovery_sources(&self) -> Result<Vec<Source>> {
            Ok(vec![Source {
                plugin: "test".into(),
                feed: annatarr_core::plugin::discovery::Feed {
                    id: "trending".into(),
                    title: "Trending <today>".into(),
                    media_type: "movie".into(),
                },
            }])
        }
        async fn discover(&self, _: &Source, page: u32) -> Result<Page> {
            Ok(Page {
                items: vec![annatarr_core::plugin::discovery::Recommendation {
                    title: "Dune".into(),
                    year: Some(2021),
                    overview: "<Arrakis>".into(),
                    poster: Some("https://untrusted.invalid/x".into()),
                    external_ids: vec![("tmdb_id".into(), "438631".into())],
                }],
                next_page: Some(page + 1),
            })
        }

        async fn movie_match(&self, req: &MovieRequest) -> Result<serde_json::Value> {
            match req {
                MovieRequest::Search { title, .. } if title == "Dune" => {
                    return Ok(serde_json::json!([
                    {"id":841,"title":"Dune","year":1984},{"id":438631,"title":"Dune","year":2021}]));
                }
                MovieRequest::Preview { id: 438631, .. } => {
                    return Ok(
                        serde_json::json!({"tmdb_id":"438631","runtime":155,"overview":"<Arrakis>"}),
                    );
                }
                _ => {}
            }
            let response = self
                .api
                .dispatch("POST", "/api/v1/movie-match", &serde_json::to_vec(req)?)
                .await;
            anyhow::ensure!(response.status == 200, "Movie lookup failed");
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn summary(&self) -> Result<LibrarySummary> {
            self.api.library_summary().await
        }
        async fn recent(&self) -> Result<Vec<MediaItemRow>> {
            self.api.recent_items().await
        }
        async fn health(&self) -> Result<HealthStatus> {
            Ok(HealthStatus {
                ok: true,
                dry_run: true,
            })
        }
        async fn schemas(&self) -> Result<Vec<LoadedPlugin>> {
            Ok(self.api.schemas())
        }
        async fn tmdb_status(&self) -> Result<TmdbStatus> {
            self.api.tmdb_status()
        }
        async fn update_tmdb(&self, value: Option<&str>) -> Result<TmdbResult> {
            self.api.update_tmdb(value).await
        }
        async fn save_settings(&self, name: &str, values: &BTreeMap<String, String>) -> Result<()> {
            self.api.save_settings(name, values.clone()).await
        }
        async fn dormant_plugins(&self) -> Result<Vec<String>> {
            self.api.dormant_plugins().await
        }
        async fn purge_plugin(&self, name: &str, confirmation: &str) -> Result<()> {
            self.api.purge_plugin(name, confirmation).await
        }
        async fn plugins(&self) -> Result<Vec<PluginStatus>> {
            Ok(self.api.plugin_statuses())
        }
        async fn plugin_updates(
            &self,
        ) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot> {
            Ok(self.api.cached_plugin_updates())
        }
        async fn check_plugin_updates(
            &self,
        ) -> Result<annatarr_core::api::service::PluginUpdatesSnapshot> {
            self.api.check_plugin_updates().await
        }
        async fn update_plugin(
            &self,
            name: &str,
        ) -> Result<annatarr_core::api::service::PluginUpdateResult> {
            self.api.update_plugin(name).await
        }
        async fn update_all_plugins(
            &self,
        ) -> Result<annatarr_core::api::service::PluginUpdateAllResult> {
            self.api.update_all_plugins().await
        }
        async fn install_plugin(
            &self,
            name: &str,
            req: &annatarr_core::api::service::InstallPluginRequest,
        ) -> Result<annatarr_core::api::service::PluginUpdateResult> {
            self.api.install_plugin(name, req.clone()).await
        }
        async fn disable_plugin(&self, name: &str) -> Result<()> {
            self.api.disable_managed_plugin(name).await
        }
        async fn reload_plugin(&self, name: &str) -> Result<LoadedPlugin> {
            self.api.reload_plugin(name).await
        }
        async fn list_media(&self, plugin: Option<&str>) -> Result<Vec<MediaItemRow>> {
            let path = match plugin {
                Some(p) => format!("/api/v1/media?plugin={p}"),
                None => "/api/v1/media".to_owned(),
            };
            let resp = self.api.dispatch("GET", &path, &[]).await;
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn get_media(&self, id: i64) -> Result<MediaItemRow> {
            let resp = self
                .api
                .dispatch("GET", &format!("/api/v1/media/{id}"), &[])
                .await;
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn entities(&self, id: i64) -> Result<Vec<Entity>> {
            let response = self
                .api
                .dispatch("GET", &format!("/api/v1/media/{id}/entities"), &[])
                .await;
            Ok(serde_json::from_slice(&response.body)?)
        }
        async fn monitor_entity(&self, id: i64, child: i64, monitored: bool) -> Result<()> {
            let response = self
                .api
                .dispatch(
                    "PUT",
                    &format!("/api/v1/media/{id}/entities/{child}"),
                    &serde_json::to_vec(&serde_json::json!({"monitored":monitored}))?,
                )
                .await;
            anyhow::ensure!(response.status == 200, "monitoring update failed");
            Ok(())
        }
        async fn create_media(&self, req: &CreateMediaRequest) -> Result<MediaItemRow> {
            self.api.create_media(req.clone()).await
        }
        async fn update_media(&self, id: i64, req: &UpdateMediaRequest) -> Result<MediaItemRow> {
            self.api
                .update_media(id, req.clone())
                .await?
                .ok_or_else(|| anyhow::anyhow!("not found"))
        }
        async fn delete_media(&self, id: i64) -> Result<()> {
            let resp = self
                .api
                .dispatch("DELETE", &format!("/api/v1/media/{id}"), &[])
                .await;
            anyhow::ensure!(resp.status < 400);
            Ok(())
        }
        async fn enrich_media(&self, id: i64) -> Result<MediaItemRow> {
            let resp = self
                .api
                .dispatch("POST", &format!("/api/v1/media/{id}/enrich"), &[])
                .await;
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn list_candidates(&self) -> Result<Vec<CandidateView>> {
            self.api.list_candidate_views().await
        }
        async fn approve_candidate(&self, id: i64) -> Result<serde_json::Value> {
            self.api.approve_candidate(id).await
        }
        async fn reject_candidate(&self, id: i64) -> Result<serde_json::Value> {
            let resp = self
                .api
                .dispatch("POST", &format!("/api/v1/candidates/{id}/reject"), &[])
                .await;
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn list_grabs(&self) -> Result<Vec<GrabView>> {
            self.api.list_grab_views().await
        }
        async fn queue(&self) -> Result<QueueSnapshotResponse> {
            self.api.current_queue_snapshot().await
        }
        async fn list_file_events(&self) -> Result<Vec<FileEventRow>> {
            self.api.list_file_events().await
        }
        async fn list_indexers(&self) -> Result<Vec<DefinitionRow>> {
            self.api.list_definitions().await
        }
        async fn reload_indexers(&self) -> Result<Vec<DefinitionRow>> {
            let resp = self
                .api
                .dispatch("POST", "/api/v1/indexers/reload", &[])
                .await;
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn poll_feeds(&self) -> Result<PollResponse> {
            self.api.poll_sources(None).await
        }
        async fn list_libraries(&self) -> Result<Vec<LibraryView>> {
            self.api.list_libraries().await
        }
        async fn create_library(&self, req: &CreateLibraryRequest) -> Result<LibraryView> {
            self.api.create_library(req.clone()).await
        }
        async fn scan_library(&self, id: i64) -> Result<LibraryScanResponse> {
            self.api.scan_library(id).await
        }
        async fn import_library(&self, id: i64) -> Result<LibraryImportResponse> {
            self.api.import_library(id).await
        }
        async fn list_discovered_files(
            &self,
            plugin: Option<&str>,
        ) -> Result<Vec<DiscoveredFileView>> {
            self.api.list_discovered_files(plugin).await
        }
        async fn add_discovered_file(&self, file_id: i64) -> Result<MediaItemRow> {
            self.api.add_discovered_file(file_id).await
        }
        async fn delete_library(&self, id: i64) -> Result<()> {
            let removed = self.api.delete_library(id).await?;
            anyhow::ensure!(removed, "library not found");
            Ok(())
        }
        async fn list_api_keys(&self) -> Result<Vec<annatarr_core::api::ApiKeyInfo>> {
            let resp = self.api.dispatch("GET", "/api/v1/api-keys", &[]).await;
            anyhow::ensure!(resp.status < 400, "failed to list api keys");
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn create_api_key(
            &self,
            req: &annatarr_core::api::CreateApiKeyRequest,
        ) -> Result<annatarr_core::api::CreatedApiKey> {
            let resp = self
                .api
                .dispatch("POST", "/api/v1/api-keys", &serde_json::to_vec(req)?)
                .await;
            if resp.status >= 400 {
                let msg = serde_json::from_slice::<serde_json::Value>(&resp.body)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "failed to create api key".into());
                anyhow::bail!("{msg}");
            }
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn revoke_api_key(&self, id: i64) -> Result<annatarr_core::api::ApiKeyInfo> {
            let resp = self
                .api
                .dispatch("POST", &format!("/api/v1/api-keys/{id}/revoke"), &[])
                .await;
            anyhow::ensure!(resp.status < 400, "API key not found");
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn delete_api_key(&self, id: i64) -> Result<()> {
            let resp = self
                .api
                .dispatch("DELETE", &format!("/api/v1/api-keys/{id}"), &[])
                .await;
            anyhow::ensure!(resp.status < 400, "API key not found");
            Ok(())
        }
        async fn verify_api_key(
            &self,
            raw_key: &str,
        ) -> Result<annatarr_core::api::VerifyApiKeyResponse> {
            self.api.verify_api_key(raw_key).await
        }
        async fn dispatch_raw(
            &self,
            method: &str,
            path_and_query: &str,
            body: &[u8],
        ) -> Result<annatarr_core::api::ApiResponse> {
            Ok(self.api.dispatch(method, path_and_query, body).await)
        }
    }

    async fn setup_web_app() -> Router {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cfg = Config::default();
        cfg.plugins = vec![
            PluginConfig {
                name: "show-plugin".to_owned(),
                path: root.join("plugins/show-plugin/show_plugin.wasm"),
                enabled: true,
                settings: Default::default(),
                grants: PluginGrantsConfig::default(),
            },
            PluginConfig {
                name: "movie-plugin".to_owned(),
                path: root.join("plugins/movie-plugin/movie_plugin.wasm"),
                enabled: true,
                settings: Default::default(),
                grants: PluginGrantsConfig {
                    proxy_url: None,
                    http_hosts: vec!["api.themoviedb.org".to_owned()],
                    credentials: BTreeMap::new(),
                },
            },
        ];
        let db = Database::open_in_memory().await.expect("in-memory db");
        let ctx = AppContext::with_database(cfg, db)
            .await
            .expect("app context with real wasm plugins");
        assert!(
            ctx.api
                .purge_plugin("show-plugin", "show-plugin")
                .await
                .is_err()
        );
        router_for_context(&ctx)
    }

    fn router_for_context(ctx: &AppContext) -> Router {
        let client = Arc::new(InMemoryCoreClient {
            api: Arc::clone(&ctx.api),
        });
        let state = WebState::new(
            client,
            WebAuthConfig {
                username: "admin".to_owned(),
                password: "test-password".to_owned(),
                cookie_secure: false,
            },
        );
        build_router(state)
    }

    async fn login_and_get_cookie_and_csrf(app: &Router, path: &str) -> (String, String) {
        let req = Request::builder()
            .method("POST")
            .uri("/login")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(
                "username=admin&password=test-password",
            ))
            .expect("req");
        let resp = app.clone().oneshot(req).await.expect("login resp");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = resp
            .headers()
            .get(SET_COOKIE)
            .expect("cookie header")
            .to_str()
            .expect("cookie str")
            .to_owned();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        let cookie_pair = set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .to_owned();

        let get_req = Request::builder()
            .method("GET")
            .uri(path)
            .header(COOKIE, &cookie_pair)
            .body(axum::body::Body::empty())
            .expect("get req");
        let get_resp = app.clone().oneshot(get_req).await.expect("get resp");
        assert_eq!(get_resp.status(), StatusCode::OK);
        let body = String::from_utf8(
            get_resp
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .to_vec(),
        )
        .expect("utf8");
        let marker = r#"name="_csrf" value=""#;
        let idx = body.find(marker).expect("csrf hidden input present");
        let rest = &body[idx + marker.len()..];
        let end = rest.find('"').expect("closing quote");
        (cookie_pair, rest[..end].to_owned())
    }

    #[tokio::test]
    async fn connection_pages_and_write_only_key() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::default();
        cfg.app.data_dir = temp.path().into();
        let ctx = AppContext::with_database(cfg, Database::open_in_memory().await?).await?;
        let app = router_for_context(&ctx);
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/download-clients")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(unauth.status(), StatusCode::SEE_OTHER);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/download-clients").await;
        let get = async |path: &str| -> Result<String> {
            let req = Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };
        assert!(
            get("/indexers?add=nzbgeek")
                .await?
                .contains("https://api.nzbgeek.info/api")
        );
        assert!(get("/indexers?add=torznab").await?.contains("Add torznab"));
        assert!(get("/download-clients").await?.contains("Add SABnzbd"));
        for (token, expected) in [
            ("bad", StatusCode::FORBIDDEN),
            (&csrf[..], StatusCode::SEE_OTHER),
        ] {
            let req=Request::builder().uri("/download-clients").method("POST").header(COOKIE,&cookie).header(CONTENT_TYPE,"application/x-www-form-urlencoded").body(axum::body::Body::from(format!("_csrf={token}&name=SABnzbd&kind=sabnzbd&action=save&url=http%3A%2F%2Flocalhost%3A8080&key=secret-value&category=movies&interval=30&import_method=copy&import_cleanup=false")))?;
            assert_eq!(app.clone().oneshot(req).await?.status(), expected);
        }
        let saved = get("/download-clients").await?;
        assert!(saved.contains(r#"value="copy" selected"#));
        assert!(saved.contains(r#"value="false" selected"#));
        assert!(!saved.contains("secret-value"));
        assert!(saved.contains("movies") && saved.contains("Disabled"));
        Ok(())
    }

    #[cfg(feature = "search")]
    #[tokio::test]
    async fn standalone_search_auth_and_stream() -> Result<()> {
        let ctx =
            AppContext::with_database(Config::default(), Database::open_in_memory().await?).await?;
        let app = router_for_context(&ctx);
        let req = || Request::builder().uri("/search?q=test");
        let res = app
            .clone()
            .oneshot(req().body(axum::body::Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/").await;
        let res = app
            .clone()
            .oneshot(
                req()
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let html = String::from_utf8(res.into_body().collect().await?.to_bytes().to_vec())?;
        for marker in [
            r#"name="indexer""#,
            "&lt;test&gt;",
            "Test grab",
            "opaque",
            "Search failed.",
            "</html>",
        ] {
            assert!(html.contains(marker), "Missing {marker} in {html}");
        }
        for (key, expected) in [
            ("bad", StatusCode::FORBIDDEN),
            (&csrf, StatusCode::SEE_OTHER),
        ] {
            let req = Request::builder()
                .uri("/search")
                .method("POST")
                .header(COOKIE, &cookie)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!("_csrf={key}&save=q%3Dtest")))?;
            assert_eq!(app.clone().oneshot(req).await?.status(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn zero_plugins_supports_dashboard_and_confirmed_cleanup() -> Result<()> {
        let db = Database::open_in_memory().await?;
        db.upsert_library("/kept", "paused").await?;
        let ctx = AppContext::with_database(Config::default(), db).await?;
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;
        for (path, expected) in [
            ("/", "No plugins are active"),
            ("/system/status", "Poll feeds now"),
            ("/settings", "This cannot be undone"),
            ("/libraries", "Enable a plugin"),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(COOKIE, &cookie)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(res.status(), StatusCode::OK);
            assert!(
                String::from_utf8(res.into_body().collect().await?.to_bytes().to_vec())?
                    .contains(expected)
            );
        }
        for (token, name, expected) in [
            ("invalid", "paused", StatusCode::FORBIDDEN),
            (csrf.as_str(), "wrong", StatusCode::BAD_REQUEST),
            (csrf.as_str(), "paused", StatusCode::SEE_OTHER),
        ] {
            assert_eq!(ctx.api.dormant_plugins().await?, ["paused"]);
            let req = Request::builder()
                .method("POST")
                .uri("/settings/data/purge")
                .header(COOKIE, &cookie)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!(
                    "_csrf={token}&name=paused&confirmation={name}"
                )))?;
            assert_eq!(app.clone().oneshot(req).await?.status(), expected);
        }
        assert!(ctx.api.dormant_plugins().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn seerr_requires_session_csrf_and_configuration() -> Result<()> {
        let app = setup_web_app().await;
        let req = Request::builder()
            .uri("/requests")
            .body(axum::body::Body::empty())?;
        assert_eq!(
            app.clone().oneshot(req).await?.status(),
            StatusCode::SEE_OTHER
        );
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/").await;
        for (action, token, expected) in [
            ("approve", "wrong", StatusCode::FORBIDDEN),
            ("approve", csrf.as_str(), StatusCode::NOT_FOUND),
            ("decline", csrf.as_str(), StatusCode::NOT_FOUND),
            ("remove", csrf.as_str(), StatusCode::BAD_REQUEST),
        ] {
            let req = Request::builder()
                .method("POST")
                .uri(format!("/requests/1/{action}"))
                .header(COOKIE, &cookie)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!("_csrf={token}")))?;
            assert_eq!(app.clone().oneshot(req).await?.status(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn discovery_requires_auth_and_shows_movie_preview() -> anyhow::Result<()> {
        let app = setup_web_app().await;
        let request = || Request::builder().uri("/discover");
        let response = app
            .clone()
            .oneshot(request().body(axum::body::Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/").await;
        let response = app
            .oneshot(
                request()
                    .header(COOKIE, cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        for expected in [
            "discover-banner",
            "Trending &lt;today&gt;",
            "&lt;Arrakis&gt;",
            "/movies/match",
            "438631",
            "page=2",
            &csrf,
        ] {
            assert!(html.contains(expected), "missing {expected}");
        }
        assert!(!html.contains("untrusted.invalid"));
        Ok(())
    }

    #[tokio::test]
    async fn web_ui_enforces_auth_csrf_csp_and_renders_schemas_safely() {
        let app = setup_web_app().await;

        // 1. Unauthenticated request redirects to /login
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(axum::body::Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(unauth.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            unauth.headers().get(LOCATION).and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        // 2. Wrong password returns 401
        let bad_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("username=admin&password=wrong"))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);

        // 3. Valid login sets HttpOnly SameSite=Strict cookie and renders both reference plugins from schemas
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/library/movies").await;

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/missing")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::OK);
        let html = String::from_utf8(
            missing
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(html.matches("<details open>").count(), 2);
        for group in ["Library", "Activity", "Wanted", "Settings", "System"] {
            assert!(html.contains(&format!("{group}</summary>")));
        }
        assert!(html.contains(r#"<a href="/missing" aria-current="page">Missing</a>"#));
        assert!(html.contains("No missing titles."));

        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/metadata")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("action=remove"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let settings_post = |body: String| {
            Request::builder()
                .method("POST")
                .uri("/settings/movie-plugin")
                .header(COOKIE, &cookie)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(body))
                .unwrap()
        };
        for (body, expected) in [
            ("language=de-DE".to_owned(), StatusCode::FORBIDDEN),
            (
                format!("_csrf={csrf}&language=invalid"),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!("_csrf={csrf}&language=de-DE"),
                StatusCode::SEE_OTHER,
            ),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(settings_post(body))
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
        let page = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("TMDB language"));
        assert!(html.contains(r#"value="de-DE" selected"#));
        let home = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let dashboard = String::from_utf8(
            home.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(dashboard.contains("Welcome to Annatarr"));
        assert!(!dashboard.contains("Poll feeds now"));
        assert!(!dashboard.contains("Quick Actions"));
        assert!(dashboard.contains("import a library"));
        // 4. POST without CSRF token is rejected with 403 Forbidden
        let no_csrf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/library/movies/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("title=Dune&prop_year=2021"))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

        // 5. POST with valid CSRF inserts XSS script payload; rendered HTML escapes it cleanly & sends CSP!
        let xss_payload = "title=%3Cscript%3Ealert%28%22xss%22%29%3C%2Fscript%3E&monitored=true&prop_year=2021&prop_release_date=2021-10-22&prop_overview=%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E&_csrf=";
        let with_csrf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/library/movies/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!("{xss_payload}{csrf}")))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(with_csrf.status(), StatusCode::SEE_OTHER);

        let calendar_request = || Request::builder().uri("/calendar?month=2021-10");
        let anonymous = app
            .clone()
            .oneshot(calendar_request().body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(anonymous.headers()[LOCATION], "/login");
        let calendar = app
            .clone()
            .oneshot(
                calendar_request()
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(calendar.status(), StatusCode::OK);
        let html = String::from_utf8(
            calendar
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("October 2021"));
        assert!(html.contains("Release Date"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));

        // Fetch movie-plugin and show-plugin pages and inspect rendered HTML + CSP
        for (path, expected_heading) in [
            ("/library/movies", "Movies"),
            ("/library/tv-shows", "TV Shows"),
        ] {
            let page_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(COOKIE, &cookie)
                        .body(axum::body::Body::empty())
                        .expect("req"),
                )
                .await
                .expect("resp");
            assert_eq!(page_resp.status(), StatusCode::OK);
            assert_eq!(
                page_resp
                    .headers()
                    .get(CONTENT_SECURITY_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some(STRICT_CSP)
            );
            let html = String::from_utf8(
                page_resp
                    .into_body()
                    .collect()
                    .await
                    .expect("body")
                    .to_bytes()
                    .to_vec(),
            )
            .expect("utf8");
            assert!(html.contains(expected_heading));
            assert!(html.contains(r#"value="poster_grid" aria-pressed="true""#));
            assert!(html.contains(&format!("href=\"{path}/add\"")));
            assert!(!html.contains("Discovered Files on Disk"));
            assert!(!html.contains("name=\"title\""));
            assert!(html.contains("TV Shows"));
            assert!(html.contains("Movies"));
            assert!(!html.contains("<script>alert"));
            if path == "/library/movies" {
                assert!(html.contains("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"));
                assert!(html.contains("collection posters"));
                assert!(!html.contains("/delete\""));
                assert!(!html.contains("/enrich\""));
            }
        }
    }

    #[tokio::test]
    async fn named_libraries_are_independent() -> Result<()> {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/libraries").await;
        let get = |path: &str| {
            Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let post = |path: &str, fields: &str| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(COOKIE, &cookie)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!("_csrf={csrf}&{fields}")))
                .unwrap()
        };
        let old = app
            .clone()
            .oneshot(get("/library/movie-plugin?view=data_table"))
            .await?;
        assert_eq!(old.headers()["location"], "/library/movies?view=data_table");
        let create = || {
            post(
                "/libraries/manage",
                "plugin=movie-plugin&name=Kids+Movies&layout=data_table",
            )
        };
        assert_eq!(
            app.clone().oneshot(create()).await?.status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            app.clone().oneshot(create()).await?.status(),
            StatusCode::BAD_REQUEST
        );
        for slug in ["movies", "kids-movies"] {
            let path = format!("/library/{slug}");
            let res = app
                .clone()
                .oneshot(post(&format!("{path}/add"), "title=Example&prop_year=2020"))
                .await?;
            assert_eq!(res.headers()["location"], path);
            let page = app.clone().oneshot(get(&path)).await?;
            let html = String::from_utf8(page.into_body().collect().await?.to_bytes().to_vec())?;
            assert!(html.contains(&format!("{path}/title/example")));
        }
        let wrong = app
            .oneshot(post("/library/kids-movies/1/delete", ""))
            .await?;
        assert_eq!(wrong.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn web_ui_can_add_and_scan_library_folder() {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/libraries").await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ep_file = tmp.path().join("Show.Name.S01E02.1080p.WEB-DL.mkv");
        std::fs::write(&ep_file, b"fake video bytes").expect("write episode file");

        // Missing CSRF must be rejected.
        let no_csrf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/libraries/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "path={}&plugin_name=show-plugin&scan=true",
                        tmp.path().display()
                    )))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

        // Valid CSRF adds library and scans existing file immediately.
        let body = format!(
            "path={}&plugin_name=show-plugin&scan=import&_csrf={}",
            tmp.path().display(),
            csrf
        );
        let add_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/libraries/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(body))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(add_resp.status(), StatusCode::SEE_OTHER);

        let page_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/libraries")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(page_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            page_resp
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .to_vec(),
        )
        .expect("utf8");
        let canonical = std::fs::canonicalize(tmp.path()).expect("canonical");
        assert!(html.contains(&canonical.to_string_lossy().into_owned()));
        assert!(html.contains("show-plugin"));
        assert!(html.contains("<td>1</td>"));

        let post = |uri: &str, body: String| {
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(COOKIE, &cookie)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(body))
                .unwrap()
        };
        let edit = || {
            Request::builder()
                .uri("/library/tv-shows/title/Show%20Name")
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.clone().oneshot(edit()).await.unwrap().status(),
            StatusCode::OK
        );
        std::fs::write(
            tmp.path().join("Winter.Station.S01E01.1080p.WEB-DL.mkv"),
            b"another series",
        )
        .unwrap();
        let imported = app
            .clone()
            .oneshot(post("/libraries/1/import", format!("_csrf={csrf}")))
            .await
            .unwrap();
        assert_eq!(imported.status(), StatusCode::SEE_OTHER);
        let legacy = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/library/tv-shows/1/edit")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            legacy.headers()["location"],
            "/library/tv-shows/title/show-name"
        );
        let page = app.clone().oneshot(edit()).await.unwrap();
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(!html.contains("Discovered Files on Disk"));
        assert!(html.contains(r#"class="file-button" commandfor="file-"#));
        assert!(html.contains("Show.Name.S01E02"));
        assert!(!html.contains("Winter.Station.S01E01"));
        assert!(html.contains("Season 1 / Episode 2"), "{html}");
        assert!(html.contains("<summary>Season 1<span"));
        assert!(html.contains(r#"commandfor="editor""#));
        assert!(html.contains(r#"name="prop_tags""#));
        assert!(!html.contains(r#"id="prop_episode""#));
        let uri = "/library/tv-shows/1/entities/2";
        assert_eq!(
            app.clone()
                .oneshot(post(uri, "monitored=false".into()))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(uri, format!("_csrf={csrf}&monitored=false")))
                .await
                .unwrap()
                .status(),
            StatusCode::SEE_OTHER
        );
        let page = app.clone().oneshot(edit()).await.unwrap();
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("Paused by parent"));
    }

    #[tokio::test]
    async fn movie_match_requires_single_use_confirmation() {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/libraries").await;
        let post = |body: &str| {
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/movies/match")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&plugin=movies&query=Dune&{body}"
                    )))
                    .unwrap(),
            )
        };
        let read = |response: Response| async move {
            String::from_utf8(
                response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
            )
            .unwrap()
        };
        let search = read(post("").await.unwrap()).await;
        assert!(search.contains("Dune (1984)") && search.contains("Dune (2021)"));
        let choice = percent_encoding::utf8_percent_encode(
            r#"{"id":438631,"title":"Dune","year":2021}"#,
            percent_encoding::NON_ALPHANUMERIC,
        );
        let preview = read(post(&format!("choice={choice}")).await.unwrap()).await;
        assert!(preview.contains("155 min") && preview.contains("&lt;Arrakis&gt;"));
        let token = preview
            .split_once(r#"name="confirm" value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let get = || {
            app.clone().oneshot(
                Request::builder()
                    .uri("/library/movies/title/dune")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(get().await.unwrap().status(), StatusCode::NOT_FOUND);
        let confirm = format!("confirm={token}");
        assert_eq!(
            post(&confirm).await.unwrap().status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(get().await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            post(&confirm).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn web_ui_shows_discovered_movie_and_adds_it() {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/libraries").await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let movie_dir = tmp.path().join("12 Angry Men (1957)");
        std::fs::create_dir_all(&movie_dir).expect("mkdir movie dir");
        let movie_file = movie_dir.join("12.Angry.Men.1957.1080p.BluRay.x264-CiNEFiLE.mkv");
        std::fs::write(&movie_file, b"movie bytes").expect("write movie file");
        let second = movie_dir.join("12.Angry.Men.1957.720p.mkv");
        let remake = movie_dir.join("12.Angry.Men.1997.1080p.mkv");
        std::fs::write(&remake, b"remake").unwrap();
        std::fs::write(&second, b"second movie").unwrap();

        let add_lib_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/libraries/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "path={}&plugin_name=movie-plugin&scan=true&_csrf={}",
                        tmp.path().display(),
                        csrf
                    )))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(add_lib_resp.status(), StatusCode::SEE_OTHER);

        // Review the parsed movie before importing.
        let movies_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/library/movies/add?mode=import")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(movies_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            movies_resp
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .to_vec(),
        )
        .expect("utf8");
        assert!(html.contains("Import and match"));
        assert!(html.contains("12 Angry Men"));
        assert!(html.contains("year=1957"));
        assert!(html.contains("/library/movies/discovered/1/add"));

        // Import both years and repeat one import to check link idempotence.
        let remake_id = (1..=3)
            .find(|id| {
                html.split("<tr>").any(|row| {
                    row.contains("year=1997") && row.contains(&format!("/discovered/{id}/add"))
                })
            })
            .unwrap();
        for id in (1..=3)
            .filter(|id| *id != remake_id)
            .chain([remake_id, remake_id])
        {
            let add_movie_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/library/movies/discovered/{id}/add"))
                        .header(COOKIE, &cookie)
                        .header("Content-Type", "application/x-www-form-urlencoded")
                        .body(axum::body::Body::from(format!("_csrf={csrf}")))
                        .expect("req"),
                )
                .await
                .expect("resp");
            assert_eq!(add_movie_resp.status(), StatusCode::SEE_OTHER);
        }

        // The library lists titles only.
        let movies_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/library/movies?view=data_table")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        let after_html = String::from_utf8(
            movies_after
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .to_vec(),
        )
        .expect("utf8");
        assert!(after_html.contains(r#"value="data_table" aria-pressed="true""#));
        assert!(after_html.contains("Refresh metadata"));
        assert!(after_html.contains("<details open><summary>"));
        assert!(after_html.contains("Library</summary>"));
        assert!(after_html.contains("/library/movies/title/12-angry-men"));
        assert_eq!(after_html.matches("<td>12 Angry Men</td>").count(), 1);
        assert!(after_html.contains("<td>1957</td>"));
        assert!(after_html.contains("<td>1997</td>"));
        assert_eq!(
            after_html.matches("<td>12 Angry Men (1997)</td>").count(),
            1
        );
        assert!(after_html.contains("/library/movies/title/12-angry-men-1997"));
        assert!(!after_html.contains("Discovered Files on Disk"));
        assert!(!after_html.contains("CiNEFiLE"));
        assert!(after_html.contains("/library/movies/add"));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/library/movies/title/12-angry-men")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let detail = String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(detail.contains("CiNEFiLE"));
        assert!(!detail.contains("1997.1080p"));
        assert!(detail.contains("<h2>File paths</h2>"));
        assert_eq!(detail.matches("<td>Linked</td>").count(), 2);
        for path in [&movie_file, &second] {
            assert!(detail.contains(&format!("<tr><td><code>{}</code>", path.display())));
        }
        let page = app
            .oneshot(
                Request::builder()
                    .uri("/library/movies/add?mode=import")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("No unlinked files found"));
        assert!(!html.contains("CiNEFiLE"));
    }

    #[tokio::test]
    async fn runtime_settings_and_new_connection_forms() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::default();
        cfg.app.data_dir = temp.path().into();
        let ctx = AppContext::with_database(cfg, Database::open_in_memory().await?).await?;
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;

        let get = async |path: &str| -> Result<String> {
            let req = Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };

        let settings_html = get("/settings").await?;
        assert!(settings_html.contains("General &amp; Imports"));
        assert!(settings_html.contains("imports.download_root"));

        // Invalid CSRF rejected.
        let req = Request::builder()
            .uri("/settings/general")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(
                "_csrf=bad&max_grabs_per_cycle=7&imports_method=copy",
            ))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::FORBIDDEN);

        // Enabling imports without download_root fails cleanly with 400.
        let req = Request::builder()
            .uri("/settings/general")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&max_grabs_per_cycle=7&imports_enabled=on&imports_method=copy"
            )))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Valid update turns dry_run off and updates max_grabs_per_cycle live.
        let req = Request::builder()
            .uri("/settings/general")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&max_grabs_per_cycle=9&imports_method=hardlink&imports_fallback_to_copy=on"
            )))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(!ctx.api.runtime_settings().dry_run);
        assert_eq!(ctx.api.runtime_settings().max_grabs_per_cycle, 9);
        assert_eq!(
            ctx.api.runtime_settings().imports_method,
            annatarr_core::importer::Method::Hardlink
        );

        // qBittorrent and RSS quick-add forms render properly.
        let qbit_html = get("/download-clients?add=qbittorrent").await?;
        assert!(qbit_html.contains("Add qBittorrent"));
        assert!(qbit_html.contains(r#"name="username""#));
        assert!(qbit_html.contains("Password"));
        let rss_html = get("/indexers?add=rss").await?;
        assert!(rss_html.contains("Add rss"));
        assert!(rss_html.contains("HTTPS feed URL"));
        assert!(!rss_html.contains(r#"name="key""#));

        // Save disabled RSS feed through form.
        let req = Request::builder()
            .uri("/indexers")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&kind=rss&editing=false&name=TestFeed&url=https%3A%2F%2Fexample.org%2Frss&interval=600&priority=10&action=save"
            )))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::SEE_OTHER);
        assert!(get("/indexers").await?.contains("TestFeed"));
        Ok(())
    }

    #[tokio::test]
    async fn plugin_updates_and_hot_reload_in_web_ui() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let initial_dir = root.join("initial/sandbox-test-plugin");
        let catalog_dir = root.join("catalog");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&initial_dir)?;
        std::fs::create_dir_all(&data_dir)?;

        let wasm_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/sandbox-test-plugin/sandbox_test_plugin.wasm");
        let wasm = std::fs::read(&wasm_path)?;
        let v1_manifest = "[plugin]\nname = \"sandbox-test-plugin\"\nversion = \"0.1.0\"\napi = \"0.2\"\nmedia_type = \"sandbox-test\"\n";
        let v2_manifest = "[plugin]\nname = \"sandbox-test-plugin\"\nversion = \"0.2.0\"\napi = \"0.2\"\nmedia_type = \"sandbox-test\"\n";
        std::fs::write(initial_dir.join("plugin.toml"), v1_manifest)?;
        std::fs::write(initial_dir.join("sandbox_test_plugin.wasm"), &wasm)?;

        let pubkey = annatarr_registry::write_signed_test_catalog(
            &catalog_dir,
            &[("sandbox-test-plugin", v2_manifest, &wasm)],
        )?;
        let source_path = root.join("source.toml");
        std::fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-plugins\"\nbranch = \"plugin-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                catalog_dir.display()
            ),
        )?;

        let mut cfg = Config::default();
        cfg.app.data_dir = data_dir;
        cfg.plugins = vec![PluginConfig {
            name: "sandbox-test-plugin".to_owned(),
            path: initial_dir.join("sandbox_test_plugin.wasm"),
            enabled: true,
            grants: Default::default(),
            settings: BTreeMap::new(),
        }];
        let ctx = AppContext::with_database(cfg, Database::open_in_memory().await?).await?;
        ctx.api.set_plugin_source(source_path);
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;

        let get = async |path: &str| -> Result<String> {
            let req = Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };

        let html = get("/settings").await?;
        assert!(html.contains("Plugin updates"));
        assert!(html.contains("Check for updates"));
        assert!(html.contains("No update check run yet"));

        // Invalid CSRF rejected on check and update.
        let req = Request::builder()
            .uri("/settings/plugins/check-updates")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("_csrf=wrong"))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::FORBIDDEN);

        let req = Request::builder()
            .uri("/settings/plugins/sandbox-test-plugin/update")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("_csrf=wrong"))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::FORBIDDEN);

        // Check for updates via Web UI.
        let req = Request::builder()
            .uri("/settings/plugins/check-updates")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);

        let checked_html = get("/settings?checked=1").await?;
        assert!(checked_html.contains("update available"));
        assert!(checked_html.contains("Update &amp; hot-reload"));

        // Apply update & hot-reload via Web UI.
        let req = Request::builder()
            .uri("/settings/plugins/sandbox-test-plugin/update")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            ctx.runtime
                .loaded_info("sandbox-test-plugin")
                .unwrap()
                .version,
            "0.2.0"
        );

        let updated_html = get("/settings?updated=sandbox-test-plugin&version=0.2.0&config_path_differs=1").await?;
        assert!(updated_html.contains("Updated and hot-reloaded"));
        assert!(updated_html.contains("current"));
        assert!(updated_html.contains("config.toml"));
        Ok(())
    }

    #[tokio::test]
    async fn api_keys_web_ui_and_rest_proxy() -> Result<()> {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;

        // Create a read-only API key via the Settings form.
        let req = Request::builder()
            .uri("/settings/api-keys/create")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&name=Reader+%3Cscript%3E&scope=read"
            )))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let html = String::from_utf8(resp.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(html.contains("Reader &lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("Copy it now"));

        let secret_start = html.find("<code>ann_").expect("secret code block") + 6;
        let secret_end = html[secret_start..].find("</code>").expect("end tag") + secret_start;
        let read_secret = html[secret_start..secret_end].to_owned();
        assert!(read_secret.starts_with("ann_"));

        // Revisiting /settings does not show the plaintext secret again.
        let settings_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        let settings_html =
            String::from_utf8(settings_resp.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(!settings_html.contains(&read_secret));
        assert!(settings_html.contains(&read_secret[..12]));

        // Extract revoke action id from the API keys table body (skipping /create form).
        let section_pos = settings_html
            .find("id=\"api-keys\"")
            .expect("api keys section");
        let tbody_pos = settings_html[section_pos..]
            .find("<tbody>")
            .expect("keys table body")
            + section_pos;
        let revoke_marker = "/settings/api-keys/";
        let revoke_pos = settings_html[tbody_pos..]
            .find(revoke_marker)
            .expect("revoke form")
            + tbody_pos;
        let id_rest = &settings_html[revoke_pos + revoke_marker.len()..];
        let read_id: i64 = id_rest[..id_rest.find('/').unwrap()].parse()?;

        // Browser session cookies alone are rejected on /api/v1/*.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Missing or invalid key -> 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header("x-api-key", "ann_invalid")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Valid read key works with both Authorization: Bearer and X-Api-Key.
        for req in [
            Request::builder()
                .uri("/api/v1/health")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {read_secret}"),
                )
                .body(axum::body::Body::empty())?,
            Request::builder()
                .uri("/api/v1/health")
                .header("x-api-key", &read_secret)
                .body(axum::body::Body::empty())?,
        ] {
            let resp = app.clone().oneshot(req).await?;
            assert_eq!(resp.status(), StatusCode::OK);
        }

        // Read key cannot POST.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/media")
                    .header("x-api-key", &read_secret)
                    .body(axum::body::Body::from("{}"))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Create a full-scope key via UI.
        let req = Request::builder()
            .uri("/settings/api-keys/create")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&name=Automation&scope=full"
            )))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let full_html = String::from_utf8(resp.into_body().collect().await?.to_bytes().to_vec())?;
        let s = full_html.find("<code>ann_").expect("full secret") + 6;
        let e = full_html[s..].find("</code>").expect("end") + s;
        let full_secret = full_html[s..e].to_owned();

        // Full key passes auth on POST /api/v1/media (hits validation -> 400).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/media")
                    .header(
                        axum::http::header::AUTHORIZATION,
                        format!("Bearer {full_secret}"),
                    )
                    .body(axum::body::Body::from("{}"))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Full key cannot access /api/v1/api-keys.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/api-keys")
                    .header("x-api-key", &full_secret)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Revoking the read key immediately blocks requests.
        let req = Request::builder()
            .uri(format!("/settings/api-keys/{read_id}/revoke"))
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header("x-api-key", &read_secret)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        Ok(())
    }

    #[tokio::test]
    async fn update_all_plugins_in_web_ui() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let initial_dir = root.join("initial/sandbox-test-plugin");
        let catalog_dir = root.join("catalog");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&initial_dir)?;
        std::fs::create_dir_all(&data_dir)?;

        let wasm_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/sandbox-test-plugin/sandbox_test_plugin.wasm");
        let wasm = std::fs::read(&wasm_path)?;
        let v1_manifest = "[plugin]\nname = \"sandbox-test-plugin\"\nversion = \"0.1.0\"\napi = \"0.2\"\nmedia_type = \"sandbox-test\"\n";
        let v2_manifest = "[plugin]\nname = \"sandbox-test-plugin\"\nversion = \"0.2.0\"\napi = \"0.2\"\nmedia_type = \"sandbox-test\"\n";
        std::fs::write(initial_dir.join("plugin.toml"), v1_manifest)?;
        std::fs::write(initial_dir.join("sandbox_test_plugin.wasm"), &wasm)?;

        let pubkey = annatarr_registry::write_signed_test_catalog(
            &catalog_dir,
            &[("sandbox-test-plugin", v2_manifest, &wasm)],
        )?;
        let source_path = root.join("source.toml");
        std::fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-plugins\"\nbranch = \"plugin-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                catalog_dir.display()
            ),
        )?;

        let mut cfg = Config::default();
        cfg.app.data_dir = data_dir;
        cfg.plugins = vec![PluginConfig {
            name: "sandbox-test-plugin".to_owned(),
            path: initial_dir.join("sandbox_test_plugin.wasm"),
            enabled: true,
            grants: Default::default(),
            settings: BTreeMap::new(),
        }];
        let ctx = AppContext::with_database(cfg, Database::open_in_memory().await?).await?;
        ctx.api.set_plugin_source(source_path);
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;

        let get = async |path: &str| -> Result<String> {
            let req = Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };

        // Check for updates so the "Update all" button appears.
        let req = Request::builder()
            .uri("/settings/plugins/check-updates")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::SEE_OTHER);

        let checked_html = get("/settings?checked=1").await?;
        assert!(checked_html.contains("Update all &amp; hot-reload"));

        // Invalid CSRF rejected on update-all.
        let req = Request::builder()
            .uri("/settings/plugins/update-all")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("_csrf=wrong"))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::FORBIDDEN);

        // Apply update-all & hot-reload.
        let req = Request::builder()
            .uri("/settings/plugins/update-all")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(location.contains("updated_all=1"), "location was {location}");
        assert_eq!(
            ctx.runtime
                .loaded_info("sandbox-test-plugin")
                .unwrap()
                .version,
            "0.2.0"
        );

        let updated_html = get(&location).await?;
        assert!(updated_html.contains("Updated and hot-reloaded 1 plugin(s)."));
        assert!(!updated_html.contains("Update all &amp; hot-reload"));
        Ok(())
    }

    #[tokio::test]
    async fn install_and_disable_plugin_from_web_ui_without_config() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let catalog_dir = root.join("catalog");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&data_dir)?;

        let wasm_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/sandbox-test-plugin/sandbox_test_plugin.wasm");
        let wasm = std::fs::read(&wasm_path)?;
        let manifest = "[plugin]\nname = \"sandbox-test-plugin\"\nversion = \"0.1.0\"\napi = \"0.2\"\nmedia_type = \"sandbox-test\"\ndescription = \"Sandbox test plugin\"\n";
        let pubkey = annatarr_registry::write_signed_test_catalog(
            &catalog_dir,
            &[("sandbox-test-plugin", manifest, &wasm)],
        )?;
        let source_path = root.join("source.toml");
        std::fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-plugins\"\nbranch = \"plugin-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                catalog_dir.display()
            ),
        )?;

        let mut cfg = Config::default();
        cfg.app.data_dir = data_dir;
        cfg.plugins = Vec::new();
        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(cfg.clone(), db.clone()).await?;
        ctx.api.set_plugin_source(source_path);
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/settings").await;

        let get = async |path: &str| -> Result<String> {
            let req = Request::builder()
                .uri(path)
                .header(COOKIE, &cookie)
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };

        // Check catalog with zero plugins in config.toml.
        let req = Request::builder()
            .uri("/settings/plugins/check-updates")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        assert_eq!(app.clone().oneshot(req).await?.status(), StatusCode::SEE_OTHER);

        let checked_html = get("/settings?checked=1").await?;
        assert!(checked_html.contains("not installed"));
        assert!(checked_html.contains("Review &amp; install"));
        assert!(checked_html.contains("Sandbox test plugin"));

        // Install & enable from Web UI without config.toml entry.
        let req = Request::builder()
            .uri("/settings/plugins/sandbox-test-plugin/install")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(ctx.runtime.loaded_info("sandbox-test-plugin").is_some());

        let installed_html = get("/settings?installed=sandbox-test-plugin").await?;
        assert!(installed_html.contains("Installed and enabled"));
        assert!(installed_html.contains("Disable"));

        // Verify the managed plugin auto-loads on restart without config.toml.
        let restarted = AppContext::with_database(cfg.clone(), db.clone()).await?;
        assert!(
            restarted
                .runtime
                .loaded_info("sandbox-test-plugin")
                .is_some()
        );

        // Disable & unload from Web UI.
        let req = Request::builder()
            .uri("/settings/plugins/sandbox-test-plugin/disable")
            .method("POST")
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("_csrf={csrf}")))?;
        let resp = app.clone().oneshot(req).await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(ctx.runtime.loaded_info("sandbox-test-plugin").is_none());

        Ok(())
    }
}
