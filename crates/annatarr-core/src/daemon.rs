//! Daemon orchestration, background poll schedulers, client state tracking,
//! signal handling (`SIGHUP`, `SIGINT`, `SIGTERM`), and graceful shutdown.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;

use crate::api::service::QueueSnapshotResponse;
use crate::api::{ApiService, unix};
use crate::clients::{ClientItemState, ClientReader, Downloader};
use crate::config::Config;
use crate::db::Database;
use crate::feeds::poll_feed;
use crate::grab::Grabber;
use crate::http::SafeHttpFetcher;
use crate::indexers::reload_definitions;
use crate::pipeline::Pipeline;
use crate::plugin::PluginRuntime;
use crate::plugin::wasmtime_runtime::WasmtimeRuntime;
use crate::secrets::{Redactor, SecretString, resolve_secret};

/// Fully initialized core runtime context shared by `annatarr watch` and standalone CLI commands.
pub struct AppContext {
    /// Validated configuration.
    pub config: Config,
    /// SQLite database handle.
    pub db: Database,
    /// WASM plugin runtime.
    pub runtime: Arc<dyn PluginRuntime>,
    /// Safe outbound HTTP fetcher.
    pub fetcher: Arc<SafeHttpFetcher>,
    /// Grabber (sole holder of [`Downloader`] handles).
    pub grabber: Arc<Grabber>,
    /// Release evaluation and policy pipeline.
    pub pipeline: Arc<Pipeline>,
    /// Read-only client handles.
    pub client_readers: Vec<Arc<dyn ClientReader>>,
    /// Core API service.
    pub api: Arc<ApiService>,
}

impl AppContext {
    /// Opens the database from `config.app.database_path()` and initializes all core components.
    pub async fn initialize(config: Config) -> Result<Self> {
        tracing::debug!(
            data_dir = %config.app.data_dir.display(),
            "initializing application context"
        );
        std::fs::create_dir_all(&config.app.data_dir).with_context(|| {
            format!(
                "failed to create data_dir '{}'",
                config.app.data_dir.display()
            )
        })?;
        let db = Database::open(&config.app.database_path()).await?;
        Self::with_database(config, db).await
    }

    /// Initializes core components against an existing [`Database`] (useful for in-memory tests).
    pub async fn with_database(config: Config, db: Database) -> Result<Self> {
        let mut redactor = Redactor::new();

        // Resolve plugin credentials per plugin.
        let mut plugin_secrets: BTreeMap<String, BTreeMap<String, SecretString>> = BTreeMap::new();
        for p in &config.plugins {
            if !p.enabled {
                tracing::debug!(plugin = %p.name, "skipping disabled plugin");
                continue;
            }
            let mut creds = BTreeMap::new();
            for (cred_name, grant) in &p.grants.credentials {
                if let Some(secret) = resolve_secret(
                    &format!("plugins.{}.grants.credentials.{cred_name}", p.name),
                    grant.secret_env.as_deref(),
                    grant.secret_file.as_deref(),
                )
                .ok()
                .flatten()
                {
                    redactor.register(&secret);
                    creds.insert(cred_name.clone(), secret);
                }
            }
            plugin_secrets.insert(p.name.clone(), creds);
        }

        // Resolve Torznab/Newznab indexer keys.
        let mut indexer_keys = BTreeMap::new();
        for idx in &config.indexers {
            if let Some(secret) = resolve_secret(
                &format!("indexers.{}", idx.name),
                idx.api_key_env.as_deref(),
                idx.api_key_file.as_deref(),
            )
            .ok()
            .flatten()
            {
                redactor.register(&secret);
                indexer_keys.insert(idx.name.clone(), secret);
            }
        }

        let fetcher = Arc::new(SafeHttpFetcher::new(db.clone(), redactor));

        let runtime_impl = Arc::new(WasmtimeRuntime::with_concurrency(
            Default::default(),
            config.wasm.max_concurrent_calls,
        )?);
        for p in &config.plugins {
            if p.enabled {
                let mut resolved_cfg = p.clone();
                resolved_cfg.path = config.resolve_plugin_path(p);
                let creds = plugin_secrets.get(&p.name).cloned().unwrap_or_default();
                let loaded = runtime_impl.load_plugin(&resolved_cfg, &creds).await?;
                apply_persisted_plugin_settings(&db, runtime_impl.as_ref(), &resolved_cfg, &loaded)
                    .await?;
            }
        }
        // Load Web-UI/API-managed plugins stored in SQLite (skipping any defined in config.toml).
        for mp in db.list_managed_plugins().await? {
            if !mp.enabled || config.plugins.iter().any(|p| p.name == mp.name) {
                continue;
            }
            let managed_cfg = crate::config::PluginConfig {
                name: mp.name.clone(),
                path: std::path::PathBuf::from(&mp.installed_path),
                enabled: true,
                settings: BTreeMap::new(),
                grants: crate::config::PluginGrantsConfig {
                    proxy_url: None,
                    http_hosts: mp.approved_hosts,
                    credentials: BTreeMap::new(),
                },
            };
            match runtime_impl.load_plugin(&managed_cfg, &BTreeMap::new()).await {
                Ok(loaded) => {
                    if let Err(err) = apply_persisted_plugin_settings(
                        &db,
                        runtime_impl.as_ref(),
                        &managed_cfg,
                        &loaded,
                    )
                    .await
                    {
                        tracing::warn!(
                            plugin = %mp.name,
                            error = %err,
                            "failed to apply persisted settings for managed plugin"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        plugin = %mp.name,
                        path = %mp.installed_path,
                        error = %err,
                        "failed to load managed plugin on startup"
                    );
                }
            }
        }
        if !runtime_impl.tmdb_consumers().is_empty() {
            if let Some(credential) = crate::metadata::read(&config.app.data_dir)? {
                fetcher.register_secret(&credential.secret);
                runtime_impl.set_tmdb(Some(credential))?;
                tracing::debug!("configured TMDB metadata credential for plugins");
            }
        }
        let runtime: Arc<dyn PluginRuntime> = runtime_impl;

        #[cfg_attr(
            not(any(feature = "qbittorrent", feature = "sabnzbd")),
            allow(unused_mut)
        )]
        let mut client_readers: Vec<Arc<dyn ClientReader>> = Vec::new();
        #[cfg_attr(
            not(any(feature = "qbittorrent", feature = "sabnzbd")),
            allow(unused_mut)
        )]
        let mut downloaders: Vec<Arc<dyn Downloader>> = Vec::new();

        #[cfg(feature = "qbittorrent")]
        if let Some(qbit_cfg) = &config.clients.qbittorrent
            && qbit_cfg.enabled
        {
            let password = resolve_secret(
                "clients.qbittorrent.password",
                qbit_cfg.password_env.as_deref(),
                qbit_cfg.password_file.as_deref(),
            )?
            .context("qBittorrent enabled without resolved password")?;
            fetcher.register_secret(&password);
            let client = Arc::new(
                crate::clients::qbittorrent::QbittorrentClient::new(
                    qbit_cfg.url.clone(),
                    qbit_cfg.username.clone(),
                    password,
                )?
                .with_plugins_dir(config.app.plugins_dir()),
            );
            client_readers.push(client.clone());
            downloaders.push(client);
            tracing::info!(
                client = "qbittorrent",
                url = %fetcher.redact_url(&qbit_cfg.url),
                "configured download client"
            );
        }

        #[cfg(feature = "sabnzbd")]
        if let Some(sab_cfg) = &config.clients.sabnzbd
            && sab_cfg.enabled
        {
            let api_key = resolve_secret(
                "clients.sabnzbd.api_key",
                sab_cfg.api_key_env.as_deref(),
                sab_cfg.api_key_file.as_deref(),
            )?
            .context("SABnzbd enabled without resolved api_key")?;
            fetcher.register_secret(&api_key);
            let client = Arc::new(
                crate::clients::sabnzbd::SabnzbdClient::new(sab_cfg.url.clone(), api_key)?
                    .with_category(sab_cfg.category.clone())
                    .with_plugins_dir(config.app.plugins_dir()),
            );
            client_readers.push(client.clone());
            downloaders.push(client);
            tracing::info!(
                client = "sabnzbd",
                url = %fetcher.redact_url(&sab_cfg.url),
                "configured download client"
            );
        }

        let runtime_settings = db
            .get_runtime_settings()
            .await?
            .unwrap_or_else(|| crate::config::RuntimeSettings::from_config(&config));
        let grabber = Arc::new(Grabber::new(
            db.clone(),
            Arc::clone(&fetcher),
            downloaders,
            runtime_settings.dry_run,
        ));
        let pipeline = Arc::new(Pipeline::new(
            db.clone(),
            Arc::clone(&runtime),
            Arc::clone(&grabber),
            runtime_settings.max_grabs_per_cycle,
        ));
        db.catalogs(&runtime.list_loaded()).await?;
        // Seed configured `[[library]]` folders into `libraries` table.
        for lib in &config.library {
            if runtime.get_loaded(&lib.plugin).is_none() {
                tracing::warn!(
                    path = %lib.path.display(),
                    plugin = %lib.plugin,
                    "skipping configured library: plugin not loaded"
                );
                continue;
            }
            let resolved = if lib.path.exists() {
                std::fs::canonicalize(&lib.path).unwrap_or_else(|_| lib.path.clone())
            } else {
                lib.path.clone()
            };
            let path_str = resolved.to_string_lossy().into_owned();
            db.upsert_library(&path_str, &lib.plugin).await?;
            tracing::debug!(
                path = %path_str,
                plugin = %lib.plugin,
                "seeded configured library"
            );
        }

        let mut api = ApiService::new(
            config.clone(),
            db.clone(),
            Arc::clone(&runtime),
            Arc::clone(&fetcher),
            Arc::clone(&grabber),
            Arc::clone(&pipeline),
            client_readers.clone(),
            indexer_keys,
        );
        api.set_initial_runtime_settings(runtime_settings);
        api.set_plugin_secrets(plugin_secrets);
        api.seerr = crate::api::service::seerr::Plugin::from_env()?;
        let api = Arc::new(api);
        api.load_connections()?;
        reload_definitions(&db, &config).await?;
        Ok(Self {
            config,
            db,
            runtime,
            fetcher,
            grabber,
            pipeline,
            client_readers,
            api,
        })
    }
}

/// Re-applies persisted non-secret preferences to a freshly loaded or reloaded plugin,
/// ignoring obsolete keys or options that no longer match the plugin's schema.
pub(crate) async fn apply_persisted_plugin_settings(
    db: &Database,
    runtime: &dyn PluginRuntime,
    cfg: &crate::config::PluginConfig,
    loaded: &crate::plugin::LoadedPlugin,
) -> Result<()> {
    if let Some(raw) = sqlx::query_scalar::<_, String>(
        "SELECT values_json FROM plugin_settings WHERE plugin_name=?",
    )
    .bind(&cfg.name)
    .fetch_optional(db.pool())
    .await?
    {
        let mut saved: crate::plugin::presentation::Preferences = serde_json::from_str(&raw)?;
        saved.retain(|key, value| {
            loaded
                .schema
                .settings
                .iter()
                .any(|s| &s.name == key && s.accepts(value))
        });
        let mut effective = cfg.settings.clone();
        effective.extend(saved);
        runtime.configure(&cfg.name, &effective)?;
        tracing::debug!(plugin = %cfg.name, "applied persisted plugin settings");
    }
    Ok(())
}

/// Runs the headless `annatarr` daemon until interrupted (`SIGINT`/`SIGTERM`)
/// or when `shutdown_rx` becomes `true`.
pub async fn run_daemon(
    config: Config,
    external_shutdown: Option<watch::Receiver<bool>>,
) -> Result<()> {
    if config.definitions.auto_update
        && let Err(err) = crate::indexers::update(&config.definitions, None, None).await
    {
        tracing::warn!(error = %err, "indexer update failed, keeping installed presets");
    }
    let ctx = Arc::new(AppContext::initialize(config.clone()).await?);

    let (internal_tx, internal_rx) = watch::channel(false);
    let shutdown_rx = external_shutdown.unwrap_or(internal_rx);

    // 1. Unix domain socket API server (default transport, zero TCP listeners).
    let unix_api = Arc::clone(&ctx.api);
    let unix_sock = ctx.config.api.unix_socket.clone();
    let unix_shutdown = shutdown_rx.clone();
    let unix_handle = tokio::spawn(async move {
        if let Err(err) = unix::serve_unix_socket(&unix_sock, unix_api, unix_shutdown).await {
            tracing::error!(error = %err, "Unix socket API server exited with error");
        }
    });

    // 2. Opt-in loopback HTTP API (only when compiled with `api-http` and configured).
    #[cfg(feature = "api-http")]
    let http_handle = if let Some(http_cfg) = &ctx.config.api.http {
        let addr: std::net::SocketAddr = http_cfg
            .bind
            .validate()
            .context("invalid api.http.bind address")?
            .into();
        let token = resolve_secret(
            "api.http.token",
            http_cfg.token_env.as_deref(),
            http_cfg.token_file.as_deref(),
        )?;
        if let Some(ref secret) = token {
            ctx.fetcher.register_secret(secret);
        }
        let http_api = Arc::clone(&ctx.api);
        let http_shutdown = shutdown_rx.clone();
        Some(tokio::spawn(async move {
            if let Err(err) =
                crate::api::http::serve_http_api(addr, token, http_api, http_shutdown).await
            {
                tracing::error!(error = %err, "HTTP API server exited with error");
            }
        }))
    } else {
        None
    };

    // 3. Read-only library filesystem watcher (covers both config.library and Web-UI-added libraries).
    #[cfg(feature = "fs-watch")]
    let watcher_handle = {
        let db_libs: Vec<crate::config::LibraryConfig> = ctx
            .db
            .list_libraries()
            .await?
            .into_iter()
            .filter(|l| ctx.runtime.get_loaded(&l.plugin_name).is_some())
            .map(|l| crate::config::LibraryConfig {
                path: std::path::PathBuf::from(l.path),
                plugin: l.plugin_name,
            })
            .collect();
        let scanned =
            crate::watcher::scan_libraries(&ctx.db, ctx.runtime.as_ref(), &db_libs).await?;
        tracing::info!(files_observed = scanned, "completed initial library scan");
        let (watcher_tx, watcher_rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.api.set_watcher_sender(watcher_tx);
        crate::watcher::spawn_library_watcher(
            ctx.db.clone(),
            Arc::clone(&ctx.runtime),
            db_libs,
            watcher_rx,
            shutdown_rx.clone(),
        )?
    };

    // 4. Per-feed poll tasks.
    let mut bg_handles = Vec::new();
    for feed in ctx.config.feeds.clone() {
        let ctx_c = Arc::clone(&ctx);
        let mut sd = shutdown_rx.clone();
        let interval = Duration::from_secs(feed.poll_interval_secs);
        bg_handles.push(tokio::spawn(async move {
            tracing::debug!(
                feed = %feed.name,
                interval_secs = interval.as_secs(),
                "started scheduled feed poller"
            );
            let mut ticker = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = sd.changed() => {
                        if *sd.borrow() { break; }
                    }
                    _ = ticker.tick() => {
                        if !ctx_c.api.source_active(&feed.plugins) { continue; }
                        match poll_feed(&ctx_c.db, &ctx_c.fetcher, &feed).await {
                            Ok(new_rows) => {
                                let bound = if feed.plugins.is_empty() { None } else { Some(feed.plugins.as_slice()) };
                                if let Err(err) = ctx_c.pipeline.process_releases(&new_rows, bound, &ctx_c.api.readers()).await {
                                    tracing::error!(feed = %feed.name, error = %err, "pipeline processing failed");
                                }
                            }
                            Err(err) => {
                                tracing::warn!(feed = %feed.name, error = %err, "scheduled feed poll failed");
                            }
                        }
                    }
                }
            }
        }));
    }

    // 5. Client queue/history poller updating `client_snapshots` and `grabs`.
    for reader in &ctx.client_readers {
        let reader = Arc::clone(reader);
        let db = ctx.db.clone();
        let mut sd = shutdown_rx.clone();
        let clients = &ctx.config.clients;
        let context = ctx.clone();
        let poll_secs = match reader.client_type() {
            "qbittorrent" => clients.qbittorrent.as_ref().map(|q| q.poll_interval_secs),
            "sabnzbd" => clients.sabnzbd.as_ref().map(|s| s.poll_interval_secs),
            _ => None,
        }
        .unwrap_or(30);

        bg_handles.push(tokio::spawn(async move {
            tracing::debug!(
                client = %reader.client_type(),
                interval_secs = poll_secs,
                "started download client poller"
            );
            let mut ticker = tokio::time::interval(Duration::from_secs(poll_secs));
            loop {
                tokio::select! {
                    _ = sd.changed() => {
                        if *sd.borrow() { break; }
                    }
                    _ = ticker.tick() => {
                        if let Err(err) = poll_clients(&db, std::slice::from_ref(&reader), Some(&context)).await {
                            tracing::warn!(error = %err, "client polling cycle failed");
                        }
                    }
                }
            }
        }));
    }

    // Refresh the schedule for connections changed through the web UI.
    {
        let ctx = ctx.clone();
        let mut sd = shutdown_rx.clone();
        bg_handles.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut due = BTreeMap::new();
            loop {
                tokio::select! {
                    _=sd.changed()=>break,
                    _=tick.tick()=>{}
                }
                let schedule = ctx.api.managed_schedule();
                due.retain(|name, _| schedule.iter().any(|s| &s.name == name));
                for s in schedule {
                    let now = tokio::time::Instant::now();
                    if due
                        .get(&s.name)
                        .is_some_and(|(interval, time)| *interval == s.interval && *time > now)
                    {
                        continue;
                    }
                    due.insert(
                        s.name.clone(),
                        (s.interval, now + Duration::from_secs(s.interval.into())),
                    );
                    if s.kind == "sabnzbd" || s.kind == "qbittorrent" {
                        if let Some(reader) = ctx
                            .grabber
                            .managed_readers()
                            .into_iter()
                            .find(|r| r.client_type() == s.kind)
                            && poll_clients(&ctx.db, &[reader], Some(&ctx)).await.is_err()
                        {
                            tracing::warn!(client = %s.name, "Managed download client poll failed");
                        }
                    } else if ctx.api.poll_sources(Some(&s.name)).await.is_err() {
                        tracing::warn!(source = %s.name, "Managed feed/indexer poll failed");
                    }
                }
            }
        }));
    }
    // 6. Signal listeners: SIGHUP reloads definitions; SIGINT/SIGTERM shuts down cleanly.
    let ctx_sig = Arc::clone(&ctx);
    let mut sd_wait = shutdown_rx.clone();
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .context("failed to register SIGHUP handler")?;
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to register SIGTERM handler")?;

    tracing::info!(
        dry_run = ctx.config.app.dry_run,
        plugins = ctx.runtime.list_loaded().len(),
        "annatarr daemon started"
    );

    loop {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received SIGINT, shutting down");
                let _ = internal_tx.send(true);
                break;
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM, shutting down");
                let _ = internal_tx.send(true);
                break;
            }
            _ = sighup.recv() => {
                tracing::info!("received SIGHUP, reloading indexer definitions");
                match reload_definitions(&ctx_sig.db, &ctx_sig.config).await {
                    Ok(defs) => tracing::info!(definitions = defs.len(), "reloaded indexer definitions"),
                    Err(err) => tracing::error!(error = %err, "SIGHUP definitions reload failed"),
                }
            }
            _ = sd_wait.changed() => {
                if *sd_wait.borrow() {
                    break;
                }
            }
        }
        #[cfg(not(unix))]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = internal_tx.send(true);
                break;
            }
            _ = sd_wait.changed() => {
                if *sd_wait.borrow() {
                    break;
                }
            }
        }
    }

    tracing::info!("waiting for background daemon tasks to stop");
    let _ = unix_handle.await;
    #[cfg(feature = "api-http")]
    if let Some(h) = http_handle {
        let _ = h.await;
    }
    #[cfg(feature = "fs-watch")]
    let _ = watcher_handle.await;
    for h in bg_handles {
        let _ = h.await;
    }

    tracing::info!("annatarr daemon stopped cleanly");
    Ok(())
}

/// Polls active [`ClientReader`] instances once, records snapshots, and updates grab states.
pub async fn poll_clients_once(db: &Database, readers: &[Arc<dyn ClientReader>]) -> Result<()> {
    poll_clients(db, readers, None).await
}

async fn poll_clients(
    db: &Database,
    readers: &[Arc<dyn ClientReader>],
    context: Option<&AppContext>,
) -> Result<()> {
    let grabs = db.active_grabs().await?;
    let mut failures = Vec::new();

    for reader in readers {
        let client_type = reader.client_type();
        let queue = match reader.queue().await {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(client = %client_type, error = %err, "client queue poll failed");
                failures.push(client_type);
                continue;
            }
        };
        let history = match reader.history().await {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(client = %client_type, error = %err, "client history poll failed");
                failures.push(client_type);
                continue;
            }
        };
        tracing::debug!(
            client = %client_type,
            queue = queue.len(),
            history = history.len(),
            active_grabs = grabs.len(),
            "polled download client"
        );

        let snap = QueueSnapshotResponse {
            queue: queue.clone(),
            history: history.clone(),
        };
        if let Ok(json) = serde_json::to_string(&snap) {
            db.insert_client_snapshot(reader.client_type(), &json)
                .await?;
        }

        let items: std::collections::HashMap<_, _> = history
            .iter()
            .chain(&queue)
            .map(|item| (&item.client_ref, item))
            .collect();
        for g in &grabs {
            if g.client_type != reader.client_type() {
                continue;
            }
            let Some(ref cref) = g.client_ref else {
                continue;
            };
            if let Some(item) = items.get(cref) {
                let target_state = match item.state {
                    ClientItemState::Completed => "completed",
                    ClientItemState::Failed => "failed",
                    ClientItemState::Downloading
                    | ClientItemState::Queued
                    | ClientItemState::Paused => "downloading",
                };
                if g.state != target_state {
                    if let Some(ctx) = context.filter(|ctx| {
                        let rt = ctx.api.runtime_settings();
                        target_state == "completed"
                            && rt.imports_enabled
                            && !rt.dry_run
                            && g.dry_run == 0
                            && g.media_id.is_some()
                    }) {
                        if let Err(error) = crate::importer::run(ctx, g, item).await {
                            tracing::warn!(grab=g.id, error=?error,"Import deferred, will retry on next poll");
                        }
                    } else if db.reconcile_grab(g, target_state).await? {
                        tracing::info!(
                            grab_id = g.id,
                            client = %reader.client_type(),
                            from = %g.state,
                            to = %target_state,
                            "updated grab state from download client"
                        );
                    }
                }
            }
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "Client polling failed for {}",
        failures.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod optional_plugin_tests {
    use super::*;

    #[tokio::test]
    async fn dormant_data_survives_startup_until_confirmed_cleanup() -> Result<()> {
        let cfg = Config::from_toml_str(
            r#"
            [[plugins]]
            name = "paused"
            enabled = false
            [[feeds]]
            name = "test"
            url = "https://example.org/feed"
            plugins = ["removed", "paused"]
            [[library]]
            path = "/not-installed"
            plugin = "removed"
        "#,
        )?;
        let db = Database::open_in_memory().await?;
        db.upsert_library("/paused", "paused").await?;
        db.insert_media_item("removed", "type", "Title", true, "{}")
            .await?;
        sqlx::raw_sql("
            INSERT INTO plugin_settings VALUES ('removed','{}');
            INSERT INTO releases VALUES (1,'feed','release','url','now','now','{}');
            INSERT INTO candidates SELECT 1,1,id,'removed','skip',NULL,'{}','now' FROM media_items;
            INSERT INTO grabs SELECT 1,1,id,'test',NULL,'completed',1,'now','now',1 FROM media_items;
        ").execute(db.pool()).await?;
        let ctx = AppContext::with_database(cfg, db.clone()).await?;
        assert!(ctx.api.schemas().is_empty());
        assert!(!ctx.api.source_active(&[]));
        assert!(!ctx.api.source_active(&ctx.config.feeds[0].plugins));
        assert!(ctx.api.list_libraries().await?.is_empty());
        assert_eq!(db.list_libraries().await?.len(), 1);
        assert_eq!(ctx.api.dormant_plugins().await?, ["paused", "removed"]);
        assert!(ctx.api.purge_plugin("removed", "paused").await.is_err());
        assert_eq!(db.list_media_items(None).await?.len(), 1);
        let response = ctx
            .api
            .dispatch(
                "POST",
                "/api/v1/plugins/purge",
                br#"{"name":"removed","confirmation":"removed"}"#,
            )
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(ctx.api.dormant_plugins().await?, ["paused"]);
        assert!(db.list_grabs(10).await?.is_empty());
        assert!(db.get_release(1).await?.is_some());
        Ok(())
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use crate::clients::{ClientItem, MockClient};
    use std::{fs, os::unix::fs::MetadataExt};

    #[tokio::test]
    async fn completed_downloads_import_and_retry_safely() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let downloads = temp.path().join("downloads");
        let library = temp.path().join("tv");
        fs::create_dir(&library)?;
        fs::create_dir(&downloads)?;
        let mut config = Config::from_toml_str(&format!(
            r#"
            [app]
            dry_run=false
            [imports]
            enabled=true
            download_root="{}"
            [[plugins]]
            name="saga"
            path="{}/../../plugins/saga/saga.wasm"
        "#,
            downloads.display(),
            env!("CARGO_MANIFEST_DIR")
        ))?;
        let db = Database::open_in_memory().await?;
        db.upsert_library(library.to_str().unwrap(), "saga")
            .await?;
        let media = db
            .insert_media_item(
                "saga",
                "show",
                "Example",
                true,
                r#"{"first_air_date":"2008-01-01","status":"Ended"}"#,
            )
            .await?;
        sqlx::query("INSERT INTO media_entities(media_id,parent_id,kind,value,air_date) SELECT media_id,id,'episode','99','2013-10-01' FROM media_entities WHERE media_id=? AND parent_id IS NULL").bind(media.id).execute(db.pool()).await?;
        config.app.data_dir = temp.path().to_owned();
        let ctx = AppContext::with_database(config, db.clone()).await?;
        for (i, client) in ["sabnzbd", "qbittorrent"].into_iter().enumerate() {
            let job = downloads.join(client);
            fs::create_dir(&job)?;
            let name = format!("Example.S01E0{}.1080p.mkv", i + 1);
            let src = job.join(&name);
            let sub = src.with_extension("en.srt");
            fs::write(&src, b"video")?;
            fs::write(&sub, b"subtitles")?;
            let ino = src.metadata()?.ino();
            let id = db
                .insert_release_if_new("feed", &name, client, "now", "{}")
                .await?
                .unwrap();
            db.insert_grab(id, media.id, client, Some(client), "grabbed", false)
                .await?;
            let reader = Arc::new(MockClient::new(client));
            reader.set_history(vec![ClientItem {
                content_path: Some(job.clone()),
                client_type: client.into(),
                client_ref: client.into(),
                title: name.clone(),
                state: ClientItemState::Completed,
                progress: 1.0,
            }]);
            let readers: Vec<Arc<dyn ClientReader>> = vec![reader];
            let dst = library.join("Example (2008-2013)/Season 01").join(&name);
            if i == 0 {
                fs::create_dir_all(dst.parent().unwrap())?;
                fs::write(&dst, b"other")?;
                poll_clients(&db, &readers, Some(&ctx)).await?;
                assert_eq!(fs::read(&dst)?, b"other");
                assert!(src.exists() && sub.exists());
                assert_eq!(db.active_grabs().await?.len(), 1);
                fs::remove_file(&dst)?;
            }
            poll_clients(&db, &readers, Some(&ctx)).await?;
            assert_eq!(fs::read(&dst)?, b"video");
            assert_eq!(dst.metadata()?.ino(), ino);
            assert_eq!(fs::read(dst.with_extension("en.srt"))?, b"subtitles");
            assert_eq!(job.exists(), i == 1);
            assert_eq!(src.exists(), i == 1);
            assert!(db.active_grabs().await?.is_empty());
        }
        assert_eq!(db.list_library_files(None).await?.len(), 2);
        assert_eq!(
            db.media_entities(media.id)
                .await?
                .iter()
                .filter(|e| e.kind == "episode" && e.file_count == 1)
                .count(),
            2
        );
        Ok(())
    }
}
