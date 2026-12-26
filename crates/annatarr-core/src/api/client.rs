//! Typed API client connecting to a running `annatarr` daemon over its Unix socket.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http::Request;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::api::service::{
    ApiError, CandidateView, CreateLibraryRequest, CreateMediaRequest, GrabView, HealthStatus,
    LibraryImportResponse, LibraryScanResponse, PollRequest, PollResponse, QueueSnapshotResponse,
    UpdateMediaRequest,
};
use crate::db::{
    AddCollectionItemRequest, CollectionRecord, CreateCollectionRequest, DefinitionRow,
    FileEventRow, LibraryView, MediaItemRow, ReleaseRow, UpdateCollectionRequest,
};
use crate::library_scan::DiscoveredFileView;
use crate::plugin::{LoadedPlugin, PluginStatus};

/// Client for communicating with the local `annatarr` daemon over a Unix domain socket.
#[derive(Debug, Clone)]
pub struct UnixApiClient {
    socket_path: PathBuf,
}

impl UnixApiClient {
    /// Search, preview, or explicitly link a movie.
    pub async fn movie_match(
        &self,
        req: &crate::movies::MovieRequest,
    ) -> Result<serde_json::Value> {
        self.call_json("POST", "/api/v1/movie-match", Some(req))
            .await
    }

    /// Creates a client targeting `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    /// Returns the socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns `true` if the Unix socket exists and responds to `/api/v1/health`.
    pub async fn is_available(&self) -> bool {
        self.socket_path.exists() && self.health().await.is_ok()
    }

    async fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Vec<u8>)> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| {
                format!(
                    "failed to connect to annatarr socket '{}'",
                    self.socket_path.display()
                )
            })?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io)
            .await
            .context("unix socket HTTP handshake failed")?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let payload = body.unwrap_or_default();
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("Host", "localhost")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(payload)))
            .context("failed to build unix API request")?;

        let resp = sender
            .send_request(req)
            .await
            .context("unix socket request failed")?;
        let status = resp.status().as_u16();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .context("failed to read unix API response body")?
            .to_bytes()
            .to_vec();
        Ok((status, bytes))
    }

    async fn call_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
    ) -> Result<R> {
        let raw_body = body.map(serde_json::to_vec).transpose()?;
        let (status, resp_bytes) = self.request_raw(method, path, raw_body).await?;
        if status >= 400 {
            if let Ok(err) = serde_json::from_slice::<ApiError>(&resp_bytes) {
                bail!("API error ({status}): {}", err.error);
            }
            bail!(
                "API error ({status}): {}",
                String::from_utf8_lossy(&resp_bytes)
            );
        }
        serde_json::from_slice(&resp_bytes).context("failed to decode API JSON response")
    }

    pub async fn connections(
        &self,
        request: &super::service::connections::Request,
    ) -> Result<super::service::connections::Reply> {
        self.call_json("POST", "/api/v1/connections", Some(request))
            .await
    }
    pub async fn change_catalog(&self, change: &crate::catalog::Change) -> Result<bool> {
        self.call_json("POST", "/api/v1/catalogs", Some(change))
            .await
    }

    pub async fn seerr(
        &self,
        request: &super::service::seerr::Request,
    ) -> Result<super::service::seerr::Reply> {
        self.call_json("POST", "/api/v1/seerr", Some(request)).await
    }

    pub async fn search(
        &self,
        request: &super::service::search::Request,
    ) -> Result<super::service::search::Reply> {
        self.call_json("POST", "/api/v1/search", Some(request))
            .await
    }

    /// Queries `/api/v1/health`.
    pub async fn health(&self) -> Result<HealthStatus> {
        self.call_json::<(), _>("GET", "/api/v1/health", None).await
    }

    pub async fn summary(&self) -> Result<super::service::LibrarySummary> {
        self.call_json::<(), _>("GET", "/api/v1/summary", None)
            .await
    }

    pub async fn recent(&self) -> Result<Vec<MediaItemRow>> {
        self.call_json::<(), _>("GET", "/api/v1/recent", None).await
    }

    pub async fn discovery_sources(&self) -> Result<Vec<crate::plugin::discovery::Source>> {
        self.call_json::<(), _>("GET", "/api/v1/discovery/feeds", None)
            .await
    }
    pub async fn sidecar_providers(&self) -> Result<Vec<crate::plugin::sidecar::Provider>> {
        self.call_json::<(), _>("GET", "/api/v1/sidecars/providers", None)
            .await
    }
    pub async fn fetch_media_sidecars(
        &self,
        media_id: i64,
        plugin: Option<&str>,
        languages: &[String],
    ) -> Result<Vec<crate::plugin::sidecar::SidecarFetchReport>> {
        #[derive(Serialize)]
        struct Body<'a> {
            plugin: Option<&'a str>,
            languages: &'a [String],
        }
        self.call_json(
            "POST",
            &format!("/api/v1/media/{media_id}/sidecars"),
            Some(&Body { plugin, languages }),
        )
        .await
    }
    pub async fn discover(
        &self,
        source: &crate::plugin::discovery::Source,
        page: u32,
    ) -> Result<crate::plugin::discovery::Page> {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("plugin", &source.plugin)
            .append_pair("feed", &source.feed.id)
            .append_pair("page", &page.to_string())
            .finish();
        self.call_json::<(), _>("GET", &format!("/api/v1/discovery?{query}"), None)
            .await
    }

    /// Fetches all loaded plugin schemas.
    pub async fn schemas(&self) -> Result<Vec<LoadedPlugin>> {
        self.call_json::<(), _>("GET", "/api/v1/schemas", None)
            .await
    }

    /// Fetches live plugin health statuses.
    pub async fn plugins(&self) -> Result<Vec<PluginStatus>> {
        self.call_json::<(), _>("GET", "/api/v1/plugins", None)
            .await
    }

    /// Returns the most recent cached plugin update snapshot without hitting the network.
    pub async fn plugin_updates(
        &self,
    ) -> Result<crate::api::service::PluginUpdatesSnapshot> {
        self.call_json::<(), _>("GET", "/api/v1/plugins/updates", None)
            .await
    }

    /// Checks the signed plugin catalog for updates against configured/loaded plugins.
    pub async fn check_plugin_updates(
        &self,
    ) -> Result<crate::api::service::PluginUpdatesSnapshot> {
        self.call_json::<(), _>("POST", "/api/v1/plugins/updates/check", None)
            .await
    }

    /// Downloads, verifies, installs, and hot-reloads one plugin in the daemon.
    pub async fn update_plugin(
        &self,
        name: &str,
    ) -> Result<crate::api::service::PluginUpdateResult> {
        self.call_json::<(), _>("POST", &format!("/api/v1/plugins/{name}/update"), None)
            .await
    }

    /// Checks the signed catalog and updates/hot-reloads every eligible plugin.
    pub async fn update_all_plugins(
        &self,
    ) -> Result<crate::api::service::PluginUpdateAllResult> {
        self.call_json::<(), _>("POST", "/api/v1/plugins/updates/apply-all", None)
            .await
    }

    /// Installs, approves host grants for, and hot-loads a signed catalog plugin.
    pub async fn install_plugin(
        &self,
        name: &str,
        req: &crate::api::service::InstallPluginRequest,
    ) -> Result<crate::api::service::PluginUpdateResult> {
        self.call_json("POST", &format!("/api/v1/plugins/{name}/install"), Some(req))
            .await
    }

    /// Disables and unloads a SQLite-managed plugin.
    pub async fn disable_plugin(&self, name: &str) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>("POST", &format!("/api/v1/plugins/{name}/disable"), None)
            .await?;
        Ok(())
    }

    /// Hot-reloads an enabled plugin from disk in the running daemon.
    pub async fn reload_plugin(&self, name: &str) -> Result<LoadedPlugin> {
        self.call_json::<(), _>("POST", &format!("/api/v1/plugins/{name}/reload"), None)
            .await
    }

    /// Fetches live-editable operational settings and host policy status.
    pub async fn runtime_settings(&self) -> Result<crate::config::RuntimeSettingsView> {
        self.call_json::<(), _>("GET", "/api/v1/settings/runtime", None)
            .await
    }

    /// Saves live-editable operational settings without restarting the daemon.
    pub async fn save_runtime_settings(
        &self,
        settings: &crate::config::RuntimeSettings,
    ) -> Result<crate::config::RuntimeSettingsView> {
        self.call_json("PUT", "/api/v1/settings/runtime", Some(settings))
            .await
    }

    pub async fn tmdb_status(&self) -> Result<crate::metadata::TmdbStatus> {
        self.call_json::<(), _>("GET", "/api/v1/metadata/tmdb", None)
            .await
    }
    pub async fn update_tmdb(&self, value: Option<&str>) -> Result<crate::metadata::TmdbResult> {
        self.call_json(
            if value.is_some() { "PUT" } else { "DELETE" },
            "/api/v1/metadata/tmdb",
            value.as_ref(),
        )
        .await
    }

    /// List disabled or removed plugins with retained data.
    pub async fn dormant_plugins(&self) -> Result<Vec<String>> {
        self.call_json::<(), _>("GET", "/api/v1/plugins/dormant", None)
            .await
    }

    /// Delete retained records after explicit name confirmation.
    pub async fn purge_plugin(&self, name: &str, confirmation: &str) -> Result<()> {
        let _: bool = self
            .call_json(
                "POST",
                "/api/v1/plugins/purge",
                Some(&serde_json::json!({"name":name,"confirmation":confirmation})),
            )
            .await?;
        Ok(())
    }

    /// Replace non-secret plugin settings.
    pub async fn save_settings(
        &self,
        name: &str,
        values: &crate::plugin::presentation::Preferences,
    ) -> Result<()> {
        let _: bool = self
            .call_json(
                "PUT",
                &format!("/api/v1/plugins/{name}/settings"),
                Some(values),
            )
            .await?;
        Ok(())
    }

    /// Lists media items, optionally filtered by plugin name.
    pub async fn list_media(&self, plugin: Option<&str>) -> Result<Vec<MediaItemRow>> {
        let path = match plugin {
            Some(p) => {
                let encoded = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("plugin", p)
                    .finish();
                format!("/api/v1/media?{encoded}")
            }
            None => "/api/v1/media".to_owned(),
        };
        self.call_json::<(), _>("GET", &path, None).await
    }

    /// Fetches a single media item by ID.
    pub async fn get_media(&self, id: i64) -> Result<MediaItemRow> {
        self.call_json::<(), _>("GET", &format!("/api/v1/media/{id}"), None)
            .await
    }

    /// Read the hierarchy and effective monitoring states for one item.
    pub async fn entities(&self, id: i64) -> Result<Vec<crate::entities::Entity>> {
        self.call_json::<(), _>("GET", &format!("/api/v1/media/{id}/entities"), None)
            .await
    }

    /// Change a child switch while preserving descendant preferences.
    pub async fn monitor_entity(&self, id: i64, child: i64, monitored: bool) -> Result<()> {
        let _: serde_json::Value = self
            .call_json(
                "PUT",
                &format!("/api/v1/media/{id}/entities/{child}"),
                Some(&serde_json::json!({"monitored":monitored})),
            )
            .await?;
        Ok(())
    }

    /// Creates a media item.
    pub async fn create_media(&self, req: &CreateMediaRequest) -> Result<MediaItemRow> {
        self.call_json("POST", "/api/v1/media", Some(req)).await
    }

    /// Updates a media item.
    pub async fn update_media(&self, id: i64, req: &UpdateMediaRequest) -> Result<MediaItemRow> {
        self.call_json("PUT", &format!("/api/v1/media/{id}"), Some(req))
            .await
    }

    /// Deletes a media item.
    pub async fn delete_media(&self, id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>("DELETE", &format!("/api/v1/media/{id}"), None)
            .await?;
        Ok(())
    }

    /// Triggers sans-IO metadata enrichment for a media item.
    pub async fn enrich_media(&self, id: i64) -> Result<MediaItemRow> {
        self.call_json::<(), _>("POST", &format!("/api/v1/media/{id}/enrich"), None)
            .await
    }

    /// Lists releases.
    pub async fn list_releases(&self) -> Result<Vec<ReleaseRow>> {
        self.call_json::<(), _>("GET", "/api/v1/releases", None)
            .await
    }

    /// Lists candidate verdicts.
    pub async fn list_candidates(&self) -> Result<Vec<CandidateView>> {
        self.call_json::<(), _>("GET", "/api/v1/candidates", None)
            .await
    }

    /// Approves a candidate for grabbing.
    pub async fn approve_candidate(&self, id: i64) -> Result<serde_json::Value> {
        self.call_json::<(), _>("POST", &format!("/api/v1/candidates/{id}/approve"), None)
            .await
    }

    /// Rejects a candidate.
    pub async fn reject_candidate(&self, id: i64) -> Result<serde_json::Value> {
        self.call_json::<(), _>("POST", &format!("/api/v1/candidates/{id}/reject"), None)
            .await
    }

    /// Lists grabs.
    pub async fn list_grabs(&self) -> Result<Vec<GrabView>> {
        self.call_json::<(), _>("GET", "/api/v1/grabs", None).await
    }

    /// Fetches current client queue and history.
    pub async fn queue(&self) -> Result<QueueSnapshotResponse> {
        self.call_json::<(), _>("GET", "/api/v1/queue", None).await
    }

    /// Lists observed filesystem events.
    pub async fn list_file_events(&self) -> Result<Vec<FileEventRow>> {
        self.call_json::<(), _>("GET", "/api/v1/file-events", None)
            .await
    }

    /// Lists installed indexer definitions.
    pub async fn list_indexers(&self) -> Result<Vec<DefinitionRow>> {
        self.call_json::<(), _>("GET", "/api/v1/indexers", None)
            .await
    }

    /// Reloads indexer definitions from disk.
    pub async fn reload_indexers(&self) -> Result<Vec<DefinitionRow>> {
        self.call_json::<(), _>("POST", "/api/v1/indexers/reload", None)
            .await
    }

    /// Triggers a feed/indexer poll cycle.
    pub async fn poll_feeds(&self, name: Option<String>) -> Result<PollResponse> {
        self.call_json("POST", "/api/v1/feeds/poll", Some(&PollRequest { name }))
            .await
    }

    /// Lists configured and Web-UI-added libraries with file counts.
    pub async fn list_libraries(&self) -> Result<Vec<LibraryView>> {
        self.call_json::<(), _>("GET", "/api/v1/libraries", None)
            .await
    }

    /// Adds a watched library directory and optionally scans it.
    pub async fn create_library(&self, req: &CreateLibraryRequest) -> Result<LibraryView> {
        self.call_json("POST", "/api/v1/libraries", Some(req)).await
    }

    /// Scans an existing library directory by ID.
    pub async fn scan_library(&self, id: i64) -> Result<LibraryScanResponse> {
        self.call_json::<(), _>("POST", &format!("/api/v1/libraries/{id}/scan"), None)
            .await
    }

    /// Scans and imports untracked discovered items from a library directory.
    pub async fn import_library(&self, id: i64) -> Result<LibraryImportResponse> {
        self.call_json::<(), _>("POST", &format!("/api/v1/libraries/{id}/import"), None)
            .await
    }

    /// Lists observed files on disk parsed through their bound plugin.
    pub async fn list_discovered_files(
        &self,
        plugin: Option<&str>,
    ) -> Result<Vec<DiscoveredFileView>> {
        let path = match plugin {
            Some(p) => {
                let encoded = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("plugin", p)
                    .finish();
                format!("/api/v1/library-files?{encoded}")
            }
            None => "/api/v1/library-files".to_owned(),
        };
        self.call_json::<(), _>("GET", &path, None).await
    }

    /// Adds a single discovered library file into `media_items`.
    pub async fn add_discovered_file(&self, file_id: i64) -> Result<MediaItemRow> {
        self.call_json::<(), _>(
            "POST",
            &format!("/api/v1/library-files/{file_id}/add"),
            None,
        )
        .await
    }

    /// Deletes a library directory by ID.
    pub async fn delete_library(&self, id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>("DELETE", &format!("/api/v1/libraries/{id}"), None)
            .await?;
        Ok(())
    }

    /// Lists all collections belonging to a library slug.
    pub async fn list_collections(&self, library_slug: &str) -> Result<Vec<CollectionRecord>> {
        self.call_json::<(), _>(
            "GET",
            &format!("/api/v1/libraries/{library_slug}/collections"),
            None,
        )
        .await
    }

    /// Creates a new collection in `req.library_slug`.
    pub async fn create_collection(
        &self,
        req: &CreateCollectionRequest,
    ) -> Result<CollectionRecord> {
        self.call_json(
            "POST",
            &format!("/api/v1/libraries/{}/collections", req.library_slug),
            Some(req),
        )
        .await
    }

    /// Updates editable fields on an existing collection.
    pub async fn update_collection(
        &self,
        id: i64,
        req: &UpdateCollectionRequest,
    ) -> Result<CollectionRecord> {
        self.call_json("PATCH", &format!("/api/v1/collections/{id}"), Some(req))
            .await
    }

    /// Deletes a collection by ID.
    pub async fn delete_collection(&self, id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>("DELETE", &format!("/api/v1/collections/{id}"), None)
            .await?;
        Ok(())
    }

    /// Adds a media item to a collection.
    pub async fn add_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json(
                "POST",
                &format!("/api/v1/collections/{collection_id}/items"),
                Some(&AddCollectionItemRequest { media_id }),
            )
            .await?;
        Ok(())
    }

    /// Removes a media item from a collection.
    pub async fn remove_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>(
                "DELETE",
                &format!("/api/v1/collections/{collection_id}/items/{media_id}"),
                None,
            )
            .await?;
        Ok(())
    }

    /// Lists stored API keys (metadata only).
    pub async fn list_api_keys(&self) -> Result<Vec<crate::api::keys::ApiKeyInfo>> {
        self.call_json::<(), _>("GET", "/api/v1/api-keys", None)
            .await
    }

    /// Creates a new named API key and returns its plaintext secret once.
    pub async fn create_api_key(
        &self,
        req: &crate::api::keys::CreateApiKeyRequest,
    ) -> Result<crate::api::keys::CreatedApiKey> {
        self.call_json("POST", "/api/v1/api-keys", Some(req)).await
    }

    /// Revokes an API key by ID.
    pub async fn revoke_api_key(&self, id: i64) -> Result<crate::api::keys::ApiKeyInfo> {
        self.call_json::<(), _>("POST", &format!("/api/v1/api-keys/{id}/revoke"), None)
            .await
    }

    /// Permanently deletes an API key by ID.
    pub async fn delete_api_key(&self, id: i64) -> Result<()> {
        let _: serde_json::Value = self
            .call_json::<(), _>("DELETE", &format!("/api/v1/api-keys/{id}"), None)
            .await?;
        Ok(())
    }

    /// Verifies a plaintext API key against the daemon.
    pub async fn verify_api_key(
        &self,
        raw_key: &str,
    ) -> Result<crate::api::keys::VerifyApiKeyResponse> {
        self.call_json(
            "POST",
            "/api/v1/api-keys/verify",
            Some(&crate::api::keys::VerifyApiKeyRequest {
                key: raw_key.to_owned(),
            }),
        )
        .await
    }

    /// Forwards an arbitrary already-authorized REST request to the daemon over the Unix socket.
    pub async fn dispatch_raw(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> Result<crate::api::service::ApiResponse> {
        let payload = if body.is_empty() {
            None
        } else {
            Some(body.to_vec())
        };
        let (status, resp_bytes) = self.request_raw(method, path_and_query, payload).await?;
        Ok(crate::api::service::ApiResponse {
            status,
            body: resp_bytes,
        })
    }
}
