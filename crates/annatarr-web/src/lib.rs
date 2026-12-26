//! Optional schema-driven web UI client (`annatarr-web`).
//!
//! `annatarr-web` is a standalone binary and pure client of the core Unix-socket
//! API. It knows zero domain semantics: navigation, library tables, and forms
//! are dynamically rendered from each plugin's [`MediaSchema`], and every
//! plugin/feed/user string is HTML-escaped.

mod api_keys;
mod html;
mod posters;

pub use html::escape_html;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use annatarr_core::api::UnixApiClient;
use annatarr_core::api::service::connections::{
    Reply as ConnectionReply, Request as ConnectionRequest,
};
use annatarr_core::api::service::search::{Reply as SearchReply, Request as SearchRequest};
use annatarr_core::api::service::seerr::{Reply as SeerrReply, Request as SeerrRequest};
use annatarr_core::api::service::{
    CandidateView, CreateLibraryRequest, CreateMediaRequest, GrabView, HealthStatus,
    LibraryImportResponse, LibraryScanResponse, LibrarySummary, PollResponse,
    QueueSnapshotResponse, UpdateMediaRequest,
};
use annatarr_core::catalog::Change;
use annatarr_core::db::{DefinitionRow, FileEventRow, LibraryView, MediaItemRow};
use annatarr_core::entities::Entity;
use annatarr_core::library_scan::DiscoveredFileView;
use annatarr_core::metadata::{TmdbResult, TmdbStatus};
use annatarr_core::movies::MovieRequest;
use annatarr_core::plugin::discovery::{Page, Source};
use annatarr_core::plugin::{LoadedPlugin, PluginStatus};
use anyhow::Result;
use async_trait::async_trait;
use axum::Router;
use axum::http::HeaderMap;
use axum::http::header::COOKIE;
use axum::routing::get;
use chrono::{DateTime, TimeDelta, Utc};
use constant_time_eq::constant_time_eq;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Only integrity-pinned UI scripts are allowed by default.
pub const STRICT_CSP: &str = "default-src 'self'; script-src 'sha256-aIlWCOf8wYkCye96F/TdxoMRIGcdxH5ca0YHZ9I7ODU=' 'sha256-/hdizVp4PFaokELSrGjLajcR0M7Ox4Ew3LENuSRYW04=' 'sha256-YmzZ2i8eG3WHyMJ+4ASXgHkN4W4fHznmoGcG8DgS9sk='; style-src 'self'; img-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

const SESSION_COOKIE_NAME: &str = "annatarr_session";
const SESSION_TTL: TimeDelta = TimeDelta::hours(12);
const SESSION_STORE_VERSION: u32 = 1;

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
    /// Lists custom collections for a library.
    async fn list_collections(
        &self,
        library_slug: &str,
    ) -> Result<Vec<annatarr_core::db::CollectionRecord>>;
    /// Creates a new custom collection.
    async fn create_collection(
        &self,
        req: &annatarr_core::db::CreateCollectionRequest,
    ) -> Result<annatarr_core::db::CollectionRecord>;
    /// Updates a custom collection.
    async fn update_collection(
        &self,
        id: i64,
        req: &annatarr_core::db::UpdateCollectionRequest,
    ) -> Result<annatarr_core::db::CollectionRecord>;
    /// Deletes a custom collection.
    async fn delete_collection(&self, id: i64) -> Result<()>;
    /// Adds a media item to a custom collection.
    async fn add_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()>;
    /// Removes a media item from a custom collection.
    async fn remove_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()>;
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
    async fn list_collections(
        &self,
        library_slug: &str,
    ) -> Result<Vec<annatarr_core::db::CollectionRecord>> {
        UnixApiClient::list_collections(self, library_slug).await
    }
    async fn create_collection(
        &self,
        req: &annatarr_core::db::CreateCollectionRequest,
    ) -> Result<annatarr_core::db::CollectionRecord> {
        UnixApiClient::create_collection(self, req).await
    }
    async fn update_collection(
        &self,
        id: i64,
        req: &annatarr_core::db::UpdateCollectionRequest,
    ) -> Result<annatarr_core::db::CollectionRecord> {
        UnixApiClient::update_collection(self, id, req).await
    }
    async fn delete_collection(&self, id: i64) -> Result<()> {
        UnixApiClient::delete_collection(self, id).await
    }
    async fn add_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        UnixApiClient::add_collection_item(self, collection_id, media_id).await
    }
    async fn remove_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        UnixApiClient::remove_collection_item(self, collection_id, media_id).await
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
    expires_at: DateTime<Utc>,
    #[cfg(feature = "search")]
    searches: html::search::History,
    pending: Vec<html::matching::Pending>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSession {
    username: String,
    csrf_token: String,
    expires_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSessionStore {
    version: u32,
    sessions: HashMap<String, PersistedSession>,
}

#[derive(Clone)]
pub struct WebState {
    api: Arc<dyn CoreApiClient>,
    auth: WebAuthConfig,
    sessions: Arc<RwLock<HashMap<String, SessionEntry>>>,
    session_store: Option<PathBuf>,
    posters: Arc<posters::PosterCache>,
    backdrops: Arc<posters::PosterCache>,
    tvmaze_posters: Arc<posters::PosterCache>,
    tvdb_posters: Arc<posters::PosterCache>,
}

impl WebState {
    /// Creates a new [`WebState`] around a [`CoreApiClient`] and auth credentials.
    pub fn new(api: Arc<dyn CoreApiClient>, auth: WebAuthConfig) -> Self {
        Self {
            api,
            auth,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            session_store: None,
            posters: Arc::new(posters::PosterCache::new(None)),
            backdrops: Arc::new(posters::PosterCache::backdrops(None)),
            tvmaze_posters: Arc::new(posters::PosterCache::tvmaze(None)),
            tvdb_posters: Arc::new(posters::PosterCache::tvdb(None)),
        }
    }

    /// Configures a disk directory for caching proxied TMDB and TVmaze poster images.
    pub fn with_poster_cache_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.backdrops = Arc::new(posters::PosterCache::backdrops(Some(dir.join("w1280"))));
        self.tvmaze_posters = Arc::new(posters::PosterCache::tvmaze(Some(dir.join("tvmaze"))));
        self.tvdb_posters = Arc::new(posters::PosterCache::tvdb(Some(dir.join("tvdb"))));
        self.posters = Arc::new(posters::PosterCache::new(Some(dir)));
        self
    }

    /// Configures a disk path for persisting active login sessions across restarts.
    ///
    /// Loads any non-expired sessions already stored at `path` (keyed by SHA-256
    /// token hash). Missing or corrupt files log a warning and start with an empty
    /// session table; expired sessions found on load are pruned immediately.
    pub fn with_session_store(mut self, path: PathBuf) -> Self {
        let (loaded, pruned) = load_persisted_sessions(&path);
        if pruned && let Err(err) = save_persisted_sessions(&path, &loaded) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist pruned web sessions on startup"
            );
        }
        self.sessions = Arc::new(RwLock::new(loaded));
        self.session_store = Some(path);
        self
    }

    fn persist_sessions(&self, map: &HashMap<String, SessionEntry>) {
        if let Some(path) = &self.session_store
            && let Err(err) = save_persisted_sessions(path, map)
        {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to persist web sessions"
            );
        }
    }

    fn create_session(&self, username: &str) -> (String, String) {
        let sid = random_hex(32);
        let sid_hash = hash_session_token(&sid);
        let csrf = random_hex(32);
        let now = Utc::now();
        if let Ok(mut map) = self.sessions.write() {
            map.retain(|_, v| v.expires_at > now);
            map.insert(
                sid_hash,
                SessionEntry {
                    username: username.to_owned(),
                    csrf_token: csrf.clone(),
                    expires_at: now + SESSION_TTL,
                    #[cfg(feature = "search")]
                    searches: Default::default(),
                    pending: Vec::new(),
                },
            );
            self.persist_sessions(&map);
        }
        (sid, csrf)
    }

    fn validate_session(&self, headers: &HeaderMap) -> Option<(String, SessionEntry)> {
        let cookie_hdr = headers.get(COOKIE)?.to_str().ok()?;
        let sid = extract_cookie(cookie_hdr, SESSION_COOKIE_NAME)?;
        let sid_hash = hash_session_token(&sid);
        let now = Utc::now();
        let expired = {
            let map = self.sessions.read().ok()?;
            let entry = map.get(&sid_hash)?;
            if entry.expires_at > now {
                return Some((sid_hash, entry.clone()));
            }
            true
        };
        if expired && let Ok(mut map) = self.sessions.write() {
            let before = map.len();
            map.retain(|_, v| v.expires_at > now);
            if map.len() != before {
                self.persist_sessions(&map);
            }
        }
        None
    }

    fn destroy_session(&self, sid_hash: &str) {
        if let Ok(mut map) = self.sessions.write() {
            let removed = map.remove(sid_hash).is_some();
            let now = Utc::now();
            let before_prune = map.len();
            map.retain(|_, v| v.expires_at > now);
            if removed || map.len() != before_prune {
                self.persist_sessions(&map);
            }
        }
    }
}

fn hash_session_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn load_persisted_sessions(path: &Path) -> (HashMap<String, SessionEntry>, bool) {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                path = %path.display(),
                "web session store not found; starting with empty sessions"
            );
            return (HashMap::new(), false);
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to read web session store; starting with empty sessions"
            );
            return (HashMap::new(), false);
        }
    };

    let store: PersistedSessionStore = match serde_json::from_slice(&bytes) {
        Ok(store) => store,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "corrupt web session store; starting with empty sessions"
            );
            return (HashMap::new(), false);
        }
    };

    let now = Utc::now();
    let total = store.sessions.len();
    let active: HashMap<String, SessionEntry> = store
        .sessions
        .into_iter()
        .filter(|(_, entry)| entry.expires_at > now)
        .map(|(token_hash, entry)| {
            (
                token_hash,
                SessionEntry {
                    username: entry.username,
                    csrf_token: entry.csrf_token,
                    expires_at: entry.expires_at,
                    #[cfg(feature = "search")]
                    searches: Default::default(),
                    pending: Vec::new(),
                },
            )
        })
        .collect();
    let pruned = active.len() != total;
    (active, pruned)
}

fn save_persisted_sessions(path: &Path, sessions: &HashMap<String, SessionEntry>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let store = PersistedSessionStore {
        version: SESSION_STORE_VERSION,
        sessions: sessions
            .iter()
            .map(|(token_hash, entry)| {
                (
                    token_hash.clone(),
                    PersistedSession {
                        username: entry.username.clone(),
                        csrf_token: entry.csrf_token.clone(),
                        expires_at: entry.expires_at,
                    },
                )
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&store)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("web-sessions.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", random_hex(8)));

    let write_result = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Builds the Axum router for `annatarr-web`.
pub fn build_router(state: WebState) -> Router {
    html::routes()
        .route("/posters/tvmaze/{*path}", get(posters::serve_tvmaze))
        .route("/posters/tvdb/{*path}", get(posters::serve_tvdb))
        .route("/posters/{file}", get(posters::serve::<false>))
        .route("/backdrops/{file}", get(posters::serve::<true>))
        .route("/api/v1/{*rest}", axum::routing::any(api_keys::proxy_api))
        .with_state(state)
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use annatarr_core::api::ApiService;
    use annatarr_core::config::{Config, PluginConfig, PluginGrantsConfig};
    use annatarr_core::daemon::AppContext;
    use annatarr_core::db::Database;
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, LOCATION, SET_COOKIE};
    use axum::response::{IntoResponse, Response};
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
            Ok(vec![
                Source {
                    plugin: "test".into(),
                    feed: annatarr_core::plugin::discovery::Feed {
                        id: "trending".into(),
                        title: "Trending <today>".into(),
                        media_type: "movie".into(),
                    },
                },
                Source {
                    plugin: "tvmaze".into(),
                    feed: annatarr_core::plugin::discovery::Feed {
                        id: "schedule".into(),
                        title: "Airing today".into(),
                        media_type: "show".into(),
                    },
                },
                Source {
                    plugin: "music-feed".into(),
                    feed: annatarr_core::plugin::discovery::Feed {
                        id: "top-albums".into(),
                        title: "Top albums".into(),
                        media_type: "music".into(),
                    },
                },
            ])
        }
        async fn discover(&self, source: &Source, page: u32) -> Result<Page> {
            if source.feed.media_type == "show" {
                return Ok(Page {
                    items: vec![annatarr_core::plugin::discovery::Recommendation {
                        title: "Severance".into(),
                        year: Some(2022),
                        overview: "Macrodata refinement.".into(),
                        poster: Some(
                            "https://static.tvmaze.com/uploads/images/medium_portrait/1/2.jpg"
                                .into(),
                        ),
                        external_ids: vec![
                            ("tvmaze_id".into(), "44933".into()),
                            ("tvdb_id".into(), "371980".into()),
                        ],
                    }],
                    next_page: None,
                });
            }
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
        async fn list_collections(
            &self,
            library_slug: &str,
        ) -> Result<Vec<annatarr_core::db::CollectionRecord>> {
            let resp = self
                .api
                .dispatch(
                    "GET",
                    &format!("/api/v1/libraries/{library_slug}/collections"),
                    &[],
                )
                .await;
            anyhow::ensure!(resp.status < 400, "failed to list collections");
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn create_collection(
            &self,
            req: &annatarr_core::db::CreateCollectionRequest,
        ) -> Result<annatarr_core::db::CollectionRecord> {
            let resp = self
                .api
                .dispatch(
                    "POST",
                    &format!("/api/v1/libraries/{}/collections", req.library_slug),
                    &serde_json::to_vec(req)?,
                )
                .await;
            anyhow::ensure!(resp.status < 400, "failed to create collection");
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn update_collection(
            &self,
            id: i64,
            req: &annatarr_core::db::UpdateCollectionRequest,
        ) -> Result<annatarr_core::db::CollectionRecord> {
            let resp = self
                .api
                .dispatch(
                    "PATCH",
                    &format!("/api/v1/collections/{id}"),
                    &serde_json::to_vec(req)?,
                )
                .await;
            anyhow::ensure!(resp.status < 400, "failed to update collection");
            Ok(serde_json::from_slice(&resp.body)?)
        }
        async fn delete_collection(&self, id: i64) -> Result<()> {
            let resp = self
                .api
                .dispatch("DELETE", &format!("/api/v1/collections/{id}"), &[])
                .await;
            anyhow::ensure!(resp.status < 400, "failed to delete collection");
            Ok(())
        }
        async fn add_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
            let body = serde_json::to_vec(&annatarr_core::db::AddCollectionItemRequest { media_id })?;
            let resp = self
                .api
                .dispatch(
                    "POST",
                    &format!("/api/v1/collections/{collection_id}/items"),
                    &body,
                )
                .await;
            anyhow::ensure!(resp.status < 400, "failed to add collection item");
            Ok(())
        }
        async fn remove_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
            let resp = self
                .api
                .dispatch(
                    "DELETE",
                    &format!("/api/v1/collections/{collection_id}/items/{media_id}"),
                    &[],
                )
                .await;
            anyhow::ensure!(resp.status < 400, "failed to remove collection item");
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
                name: "saga".to_owned(),
                path: root.join("plugins/saga/saga.wasm"),
                enabled: true,
                settings: Default::default(),
                grants: PluginGrantsConfig::default(),
            },
            PluginConfig {
                name: "kino".to_owned(),
                path: root.join("plugins/kino/kino.wasm"),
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
                .purge_plugin("saga", "saga")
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
        cfg.definitions.dir = temp.path().join("indexers");
        std::fs::create_dir(&cfg.definitions.dir)?;
        std::fs::write(
            cfg.definitions.dir.join("extra.indexers.json"),
            r#"{"schema":1,"indexers":[{"id":"sample","kind":"torznab","name":"Sample",
                "endpoint":"https://example.org/api","version":"1","poll_interval_secs":1357}]}"#,
        )?;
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
        let sample = get("/indexers?add=sample").await?;
        assert!(sample.contains("+ Sample"));
        assert!(sample.contains("https://example.org/api"));
        assert!(sample.contains(r#"value="1357""#));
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
    async fn sidecar_activity_follows_loaded_media_in_settings() -> Result<()> {
        let ctx =
            AppContext::with_database(Config::default(), Database::open_in_memory().await?).await?;
        let app = router_for_context(&ctx);
        let (cookie, _) = login_and_get_cookie_and_csrf(&app, "/settings").await;
        let panel = async || -> Result<String> {
            let request = Request::builder()
                .uri("/settings")
                .header(COOKIE, &cookie)
                .header("X-Plugin-Panel", "1")
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            Ok(String::from_utf8(
                response.into_body().collect().await?.to_bytes().to_vec(),
            )?)
        };
        for (name, expected) in [
            ("babel", "Idle — no compatible media plugins"),
            ("kino", "Active — movie"),
            ("saga", "Active — movie, show"),
        ] {
            let plugin = PluginConfig {
                name: name.into(),
                path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../../plugins/{name}/{name}.wasm")),
                enabled: true,
                settings: Default::default(),
                grants: Default::default(),
            };
            ctx.runtime
                .load_plugin(&plugin, &Default::default())
                .await?;
            assert!(panel().await?.contains(expected));
        }
        assert!(ctx.runtime.unload_plugin("kino"));
        assert!(panel().await?.contains("Active — show"));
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
            "Trending &#60;today&#62;",
            "&#60;Arrakis&#62;",
            "/movies/match",
            "438631",
            "page=2",
            &csrf,
        ] {
            assert!(html.contains(expected), "missing {expected}");
        }
        assert!(!html.contains("untrusted.invalid"));
        assert!(!html.contains("Top albums"));
        Ok(())
    }

    #[tokio::test]
    async fn discovery_show_feed_renders_tvmaze_poster_and_add_form() -> anyhow::Result<()> {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/").await;
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/discover?plugin=tvmaze&feed=schedule")
                    .header(COOKIE, cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        for expected in [
            "Severance",
            r#"src="/posters/tvmaze/medium_portrait/1/2.jpg""#,
            r#"action="/library/tv-shows/add""#,
            r#"name="prop_tvmaze_id" value="44933""#,
            r#"name="prop_tvdb_id" value="371980""#,
            "Add to library",
            &csrf,
        ] {
            assert!(html.contains(expected), "missing {expected}");
        }
        assert!(!html.contains("Top albums"));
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
        assert_eq!(html.matches("<details open>").count(), 1);
        assert!(html.contains(r#"<div class="nav-library-head">"#));
        assert!(html.contains("<span>Library</span>"));
        for group in ["Activity", "Wanted", "Settings", "System"] {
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
                .uri("/settings/kino")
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
        assert!(html.contains("&#60;script&#62;"));
        assert!(!html.contains("<script>"));

        // Fetch kino and saga pages and inspect rendered HTML + CSP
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
                assert!(html.contains("&#60;script&#62;alert(&#34;xss&#34;)&#60;/script&#62;"));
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
            .oneshot(get("/library/kino?view=data_table"))
            .await?;
        assert_eq!(old.headers()["location"], "/library/movies?view=data_table");
        let create = || {
            post(
                "/libraries/manage",
                "plugin=kino&name=Kids+Movies&layout=data_table",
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
                        "path={}&plugin_name=saga&scan=true",
                        tmp.path().display()
                    )))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

        // Valid CSRF adds library and scans existing file immediately.
        let body = format!(
            "path={}&plugin_name=saga&scan=import&_csrf={}",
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
        assert!(html.contains("saga"));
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
        assert!(preview.contains("155 min") && preview.contains("&#60;Arrakis&#62;"));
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
                        "path={}&plugin_name=kino&scan=true&_csrf={}",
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
        assert!(after_html.contains(r#"<div class="nav-library-head">"#));
        assert!(after_html.contains("<span>Library</span>"));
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
        let request = Request::builder()
            .uri("/settings?checked=1")
            .header(COOKIE, &cookie)
            .header("X-Plugin-Panel", "1")
            .body(axum::body::Body::empty())?;
        let response = app.clone().oneshot(request).await?;
        let panel = String::from_utf8(response.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(panel.contains("Checked signed plugin catalog"));
        assert!(panel.contains("update available"));
        assert_eq!(panel.matches("<th>Type</th>").count(), 1);
        assert_eq!(panel.matches("Media (sandbox-test)").count(), 1);
        assert!(!panel.contains("Loaded plugins"));
        assert!(panel.contains("Reload"));
        assert!(panel.contains("<time datetime="));
        assert!(!panel.contains("General settings"));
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
        assert!(html.contains("Reader &#60;script&#62;"));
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
        assert!(checked_html.contains(r#"command="show-modal">Install</button>"#));
        assert!(checked_html.contains(r#"<dialog class="plugin-install-dialog""#));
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

    #[tokio::test]
    async fn poster_route_auth_validation_caching_and_404() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let payload = b"fake-jpeg-data".to_vec();
        let payload_clone = payload.clone();
        let upstream = Router::new().route(
            "/{file}",
            get(move |Path(file): Path<String>| {
                let hits = Arc::clone(&hits_clone);
                let payload = payload_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if file == "missing.jpg" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (StatusCode::OK, [(CONTENT_TYPE, "image/jpeg")], payload).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        let dir = tempfile::tempdir()?;
        let mut state = WebState::new(
            Arc::new(UnixApiClient::new(dir.path().join("unused.sock"))),
            WebAuthConfig {
                username: "admin".to_owned(),
                password: "test-password".to_owned(),
                cookie_secure: false,
            },
        );
        state.posters = Arc::new(posters::PosterCache::with_upstream(
            format!("http://{addr}"),
            Some(dir.path().to_path_buf()),
        ));
        state.backdrops = Arc::new(posters::PosterCache::with_upstream(
            format!("http://{addr}"),
            Some(dir.path().join("w1280")),
        ));
        let app = build_router(state);

        // 1. Unauthenticated request returns 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/abc.jpg")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let (cookie, _) = login_and_get_cookie_and_csrf(&app, "/").await;

        // 2. Invalid filename returns 400.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/bad.svg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 3. Valid request fetches upstream once and returns immutable cache headers.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/abc.jpg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("image/jpeg")
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=31536000, immutable")
        );
        assert_eq!(
            resp.headers()
                .get("X-Content-Type-Options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let body = resp.into_body().collect().await?.to_bytes();
        assert_eq!(body.as_ref(), payload.as_slice());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 4. Second request served from cache without hitting upstream.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/abc.jpg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await?.to_bytes();
        assert_eq!(body.as_ref(), payload.as_slice());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 5. Upstream 404 returns 404.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/missing.jpg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // A backdrop must never reuse a cached poster of the same name.
        for _ in 0..2 {
            let resp = app.clone().oneshot(
                Request::builder()
                    .uri("/backdrops/abc.jpg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            ).await?;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(hits.load(Ordering::SeqCst), 3);
        }

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn tvmaze_poster_route_auth_validation_caching_and_404() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let payload = b"fake-tvmaze-jpeg".to_vec();
        let payload_clone = payload.clone();
        let upstream = Router::new().route(
            "/{*path}",
            get(move |Path(path): Path<String>| {
                let hits = Arc::clone(&hits_clone);
                let payload = payload_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if path.ends_with("missing.jpg") {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (StatusCode::OK, [(CONTENT_TYPE, "image/jpeg")], payload).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream).await;
        });

        let dir = tempfile::tempdir()?;
        let mut state = WebState::new(
            Arc::new(UnixApiClient::new(dir.path().join("unused.sock"))),
            WebAuthConfig {
                username: "admin".to_owned(),
                password: "test-password".to_owned(),
                cookie_secure: false,
            },
        );
        state.tvmaze_posters = Arc::new(posters::PosterCache::with_upstream(
            format!("http://{addr}"),
            Some(dir.path().join("tvmaze")),
        ));
        let app = build_router(state);

        // Unauthenticated returns 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/tvmaze/medium_portrait/1/2.jpg")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let (cookie, _) = login_and_get_cookie_and_csrf(&app, "/").await;

        // Invalid extension and traversal return 400.
        for bad in [
            "/posters/tvmaze/medium_portrait/1/bad.svg",
            "/posters/tvmaze/..%2Fsecret.jpg",
            "/posters/tvmaze/medium_portrait/../1/2.jpg",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(bad)
                        .header(COOKIE, &cookie)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "path {bad}");
        }

        // Valid request fetches once and caches flat on disk.
        for _ in 0..2 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/posters/tvmaze/medium_portrait/1/2.jpg")
                        .header(COOKIE, &cookie)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
                Some("image/jpeg")
            );
            assert_eq!(
                resp.headers()
                    .get("X-Content-Type-Options")
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            let body = resp.into_body().collect().await?.to_bytes();
            assert_eq!(body.as_ref(), payload.as_slice());
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }

        // Upstream 404 returns 404.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/posters/tvmaze/medium_portrait/1/missing.jpg")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn find_page_requires_auth_and_searches_library_and_online() -> anyhow::Result<()> {
        let app = setup_web_app().await;
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/find?q=Dune")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(unauth.status(), StatusCode::SEE_OTHER);

        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/library/movies/add").await;
        let add_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/library/movies/add")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&title=Dune+Part+Two&monitored=true&prop_year=2024"
                    )))?,
            )
            .await?;
        assert_eq!(add_resp.status(), StatusCode::SEE_OTHER);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/find?q=Dune")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let html = String::from_utf8(resp.into_body().collect().await?.to_bytes().to_vec())?;
        assert!(html.contains("In your library"));
        assert!(html.contains("Dune Part Two"));
        assert!(html.contains("/library/movies/title/dune-part-two"));
        assert!(html.contains("Online results"));
        assert!(html.contains("438631"));
        assert!(html.contains("841"));
        assert!(html.contains("Preview &amp; add"));
        assert!(html.contains("/static/movie-add-modal.js"));
        Ok(())
    }

    #[tokio::test]
    async fn movie_match_modal_preview_and_confirm_with_options() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cfg = Config::default();
        cfg.plugins = vec![PluginConfig {
            name: "kino".to_owned(),
            path: root.join("plugins/kino/kino.wasm"),
            enabled: true,
            settings: Default::default(),
            grants: PluginGrantsConfig {
                proxy_url: None,
                http_hosts: vec!["api.themoviedb.org".to_owned()],
                credentials: BTreeMap::new(),
            },
        }];
        let db = Database::open_in_memory().await.expect("in-memory db");
        let ctx = AppContext::with_database(cfg, db)
            .await
            .expect("app context with kino plugin");
        let app = router_for_context(&ctx);
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/libraries").await;

        let choice = percent_encoding::utf8_percent_encode(
            r#"{"id":438631,"title":"Dune","year":2021}"#,
            percent_encoding::NON_ALPHANUMERIC,
        );
        let preview_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/movies/match")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header("X-Movie-Modal", "1")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&plugin=movies&choice={choice}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview_resp.status(), StatusCode::OK);
        let preview = String::from_utf8(
            preview_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(!preview.contains("<!doctype html>"));
        assert!(preview.contains(r#"class="movie-add-modal-content""#));
        assert!(preview.contains("Dune"));
        assert!(preview.contains("(2021)"));
        assert!(preview.contains("&#60;Arrakis&#62;"));
        assert!(preview.contains(r#"name="library""#));
        assert!(preview.contains(r#"name="monitored""#));
        assert!(preview.contains(r#"name="quality_cutoff""#));
        assert!(preview.contains(r#"name="search_missing""#));
        assert!(preview.contains("Add Movie"));
        assert!(preview.contains("1080p-bluray"));

        let token = preview
            .split_once(r#"name="confirm" value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let confirm_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/movies/match")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&confirm={token}&monitored=false&quality_cutoff=1080p-bluray"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(confirm_resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            confirm_resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/library/movies/title/dune")
        );

        let items = ctx.db.list_media_items(None).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Dune");
        assert_eq!(items[0].monitored, 0);
        let props: serde_json::Value = serde_json::from_str(&items[0].properties_json).unwrap();
        assert_eq!(props["quality_cutoff"], "1080p-bluray");
    }

    #[tokio::test]
    async fn movie_add_modal_script_matches_csp_and_sri() {
        let app = setup_web_app().await;
        let script_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/static/movie-add-modal.js")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(script_resp.status(), StatusCode::OK);
        let script_bytes = script_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(!script_bytes.is_empty());

        let (cookie, _) = login_and_get_cookie_and_csrf(&app, "/libraries").await;
        let find_resp = app
            .oneshot(
                Request::builder()
                    .uri("/find?q=Dune")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(find_resp.status(), StatusCode::OK);
        let html = String::from_utf8(
            find_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        let integrity = html
            .split_once(r#"<script defer src="/static/movie-add-modal.js" integrity=""#)
            .expect("find page must include movie-add-modal.js with integrity")
            .1
            .split('"')
            .next()
            .unwrap();
        assert!(integrity.starts_with("sha256-"));
        assert!(
            STRICT_CSP.contains(&format!("'{integrity}'")),
            "STRICT_CSP must pin {integrity}"
        );
    }

    fn router_with_session_store(ctx: &AppContext, session_store: PathBuf) -> Router {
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
        )
        .with_session_store(session_store);
        build_router(state)
    }

    #[tokio::test]
    async fn session_persists_across_restart_preserving_csrf_and_hashing_token() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("web-sessions.json");

        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(Config::default(), db).await?;

        let app1 = router_with_session_store(&ctx, store_path.clone());
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app1, "/").await;
        let raw_token = cookie
            .strip_prefix(&format!("{SESSION_COOKIE_NAME}="))
            .expect("session cookie prefix");

        // Verify persisted file exists, has 0o600 permissions on Unix, and stores only the hash.
        let disk_contents = fs::read_to_string(&store_path)?;
        assert!(
            !disk_contents.contains(raw_token),
            "raw session token must never be stored in plaintext on disk"
        );
        assert!(
            disk_contents.contains(&hash_session_token(raw_token)),
            "hashed session token must be stored on disk"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&store_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "session store must have 0o600 permissions");
        }

        // Simulate server restart with a brand-new WebState pointed at the same file.
        let app2 = router_with_session_store(&ctx, store_path.clone());
        let resp = app2
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);

        // Verify the CSRF token was preserved across restart by submitting a CSRF-protected POST.
        let bad_csrf_resp = app2
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("_csrf=wrong-token"))?,
            )
            .await?;
        assert_eq!(bad_csrf_resp.status(), StatusCode::FORBIDDEN);

        let good_csrf_resp = app2
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!("_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(good_csrf_resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            good_csrf_resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );
        Ok(())
    }

    #[tokio::test]
    async fn logout_removes_persisted_session_across_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("web-sessions.json");

        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(Config::default(), db).await?;

        let app1 = router_with_session_store(&ctx, store_path.clone());
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app1, "/").await;

        let logout_resp = app1
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/logout")
                    .header(COOKIE, &cookie)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!("_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(logout_resp.status(), StatusCode::SEE_OTHER);

        // Construct a fresh WebState after logout and verify the session does not survive.
        let app2 = router_with_session_store(&ctx, store_path);
        let resp = app2
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()),
            Some("/login")
        );
        Ok(())
    }

    #[tokio::test]
    async fn expired_persisted_sessions_are_pruned_on_reload_and_rejected() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("web-sessions.json");

        let expired_token = "expired-session-token-1234";
        let valid_token = "valid-session-token-5678";
        let expired_hash = hash_session_token(expired_token);
        let valid_hash = hash_session_token(valid_token);

        let mut sessions = HashMap::new();
        sessions.insert(
            expired_hash.clone(),
            PersistedSession {
                username: "admin".to_owned(),
                csrf_token: "expired-csrf".to_owned(),
                expires_at: Utc::now() - TimeDelta::minutes(5),
            },
        );
        sessions.insert(
            valid_hash.clone(),
            PersistedSession {
                username: "admin".to_owned(),
                csrf_token: "valid-csrf".to_owned(),
                expires_at: Utc::now() + TimeDelta::hours(1),
            },
        );
        let store = PersistedSessionStore {
            version: SESSION_STORE_VERSION,
            sessions,
        };
        fs::write(&store_path, serde_json::to_vec(&store)?)?;

        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(Config::default(), db).await?;
        let app = router_with_session_store(&ctx, store_path.clone());

        // Expired session must be rejected.
        let expired_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, format!("{SESSION_COOKIE_NAME}={expired_token}"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(expired_resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            expired_resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        // Valid session must still be accepted.
        let valid_resp = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, format!("{SESSION_COOKIE_NAME}={valid_token}"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(valid_resp.status(), StatusCode::OK);

        // Expired session must have been pruned from disk on reload.
        let on_disk: PersistedSessionStore = serde_json::from_slice(&fs::read(&store_path)?)?;
        assert!(!on_disk.sessions.contains_key(&expired_hash));
        assert!(on_disk.sessions.contains_key(&valid_hash));
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_session_store_starts_cleanly_with_empty_sessions() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store_path = dir.path().join("web-sessions.json");
        fs::write(&store_path, b"{not valid json")?;

        let db = Database::open_in_memory().await?;
        let ctx = AppContext::with_database(Config::default(), db).await?;
        let app = router_with_session_store(&ctx, store_path);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(COOKIE, format!("{SESSION_COOKIE_NAME}=anything"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()),
            Some("/login")
        );
        Ok(())
    }

    #[tokio::test]
    async fn media_monitor_action_toggles_and_enforces_csrf() -> anyhow::Result<()> {
        let app = setup_web_app().await;
        let (cookie, csrf) = login_and_get_cookie_and_csrf(&app, "/library/movies/add").await;

        // Create an unmonitored movie via the web form.
        let create_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/library/movies/add")
                    .header(COOKIE, &cookie)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&title=Solaris&monitored=false&prop_year=1972"
                    )))?,
            )
            .await?;
        assert_eq!(create_resp.status(), StatusCode::SEE_OTHER);

        // Find the created item ID by loading the detail page.
        let detail_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/library/movies/title/solaris")
                    .header(COOKIE, &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(detail_resp.status(), StatusCode::OK);
        let detail_html = String::from_utf8(
            detail_resp.into_body().collect().await?.to_bytes().to_vec(),
        )?;
        let id: i64 = detail_html
            .split_once("/monitor\"")
            .and_then(|(before, _)| before.rsplit_once("/library/movies/"))
            .map(|(_, id)| id)
            .expect("monitor form action in detail HTML")
            .parse()?;

        // Missing CSRF must be rejected with 403.
        let bad_csrf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/library/movies/{id}/monitor"))
                    .header(COOKIE, &cookie)
                    .header("Accept", "application/json")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("monitored=true"))?,
            )
            .await?;
        assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);

        // Toggle false -> true with JSON response.
        let to_true = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/library/movies/{id}/monitor"))
                    .header(COOKIE, &cookie)
                    .header("Accept", "application/json")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&monitored=true"
                    )))?,
            )
            .await?;
        assert_eq!(to_true.status(), StatusCode::OK);
        let body_true: serde_json::Value =
            serde_json::from_slice(&to_true.into_body().collect().await?.to_bytes())?;
        assert_eq!(body_true, serde_json::json!({ "monitored": true }));

        // Toggle true -> false with JSON response.
        let to_false = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/library/movies/{id}/monitor"))
                    .header(COOKIE, &cookie)
                    .header("Accept", "application/json")
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from(format!(
                        "_csrf={csrf}&monitored=false"
                    )))?,
            )
            .await?;
        assert_eq!(to_false.status(), StatusCode::OK);
        let body_false: serde_json::Value =
            serde_json::from_slice(&to_false.into_body().collect().await?.to_bytes())?;
        assert_eq!(body_false, serde_json::json!({ "monitored": false }));

        Ok(())
    }
}
