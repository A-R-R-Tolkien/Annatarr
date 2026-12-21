use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use annatarr_core::api::UnixApiClient;
use annatarr_core::clients::{ClientReader, Downloader, MockClient};
use annatarr_core::config::{Config, PluginConfig, PluginGrantsConfig};
use annatarr_core::daemon::run_daemon;
use annatarr_core::db::Database;
use annatarr_core::feeds::{parse_feed_bytes, store_parsed_items};
use annatarr_core::grab::Grabber;
use annatarr_core::http::SafeHttpFetcher;
use annatarr_core::pipeline::Pipeline;
use annatarr_core::plugin::PluginRuntime;
use annatarr_core::plugin::wasmtime_runtime::WasmtimeRuntime;
use annatarr_core::secrets::Redactor;

fn show_plugin_config() -> PluginConfig {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    PluginConfig {
        name: "show-plugin".to_owned(),
        path: root.join("plugins/show-plugin/show_plugin.wasm"),
        enabled: true,
        settings: Default::default(),
        grants: PluginGrantsConfig::default(),
    }
}

#[tokio::test]
async fn dry_run_records_candidate_without_grab() {
    let db = Database::open_in_memory().await.expect("in-memory db");
    let runtime = Arc::new(WasmtimeRuntime::new().expect("wasmtime runtime"));
    let loaded = runtime
        .load_plugin(&show_plugin_config(), &BTreeMap::new())
        .await
        .expect("load show-plugin.wasm");

    assert_eq!(loaded.schema.hierarchy, ["season", "episode"]);
    let item = db
        .insert_media_item(
            &loaded.name,
            &loaded.schema.media_type,
            "Show Name",
            true,
            "{}",
        )
        .await
        .expect("insert monitored show");

    let rss_bytes = include_bytes!("../../../tests/fixtures/rss_sample.xml");
    let parsed_feed = parse_feed_bytes("sample-rss", rss_bytes).expect("parse rss fixture");
    let releases = store_parsed_items(&db, "sample-rss", parsed_feed)
        .await
        .expect("store releases");
    assert_eq!(releases.len(), 2);

    let fetcher = Arc::new(SafeHttpFetcher::new(db.clone(), Redactor::new()));
    let mock = Arc::new(MockClient::new("mock"));
    let readers: Vec<Arc<dyn ClientReader>> = vec![mock.clone()];
    let downloaders: Vec<Arc<dyn Downloader>> = vec![mock.clone()];

    // dry_run = true -> no grabs dispatched!
    let grabber = Arc::new(Grabber::new(db.clone(), fetcher, downloaders, true));
    let pipeline = Pipeline::new(db.clone(), runtime, grabber, 5);

    let summary = pipeline
        .process_releases(&releases, None, &readers)
        .await
        .expect("run pipeline");
    assert_eq!(summary.releases_processed, 2);
    assert_eq!(summary.would_grabs, 1);
    assert_eq!(summary.grabs_dispatched, 0);

    let candidates = db.list_candidates(20).await.expect("list candidates");
    assert_eq!(candidates.len(), 2);
    let matched_cand = candidates
        .iter()
        .find(|c| c.media_id == Some(item.id))
        .expect("matched candidate row for Show Name");
    assert_eq!(matched_cand.plugin_name, "show-plugin");
    assert_eq!(matched_cand.action, "grab");

    db.upsert_library_file(
        "library",
        &loaded.name,
        "Show.Name.S01E01.mkv",
        1,
        Some("2160p-remux"),
    )
    .await
    .unwrap();
    let file = db
        .list_library_files_for_plugin(&loaded.name)
        .await
        .unwrap()
        .remove(0);
    let path = loaded
        .schema
        .entity_path(&serde_json::json!({"season":1,"episode":1}));
    db.link_entity_file(item.id, file.id, &path).await.unwrap();
    let season = db.media_entities(item.id).await.unwrap()[1].id;
    assert_eq!(
        pipeline
            .process_releases(&releases, None, &readers)
            .await
            .unwrap()
            .would_grabs,
        1
    );
    db.monitor_entity(item.id, season, false).await.unwrap();
    assert_eq!(
        pipeline
            .process_releases(&releases, None, &readers)
            .await
            .unwrap()
            .would_grabs,
        0
    );

    let grabs = db.list_grabs(20).await.expect("list grabs");
    assert!(grabs.is_empty(), "dry_run=true must not record grabs");
    assert!(
        mock.submitted_payloads().is_empty(),
        "dry_run=true must not call Downloader::add"
    );
}

#[tokio::test]
async fn live_grab_with_mock_client_and_repeat_poll_idempotency() {
    let db = Database::open_in_memory().await.expect("in-memory db");
    let runtime = Arc::new(WasmtimeRuntime::new().expect("wasmtime runtime"));
    let loaded = runtime
        .load_plugin(&show_plugin_config(), &BTreeMap::new())
        .await
        .expect("load show-plugin.wasm");

    // Match the magnet release in tests/fixtures/rss_sample.xml ("Magnet.Show.S01E04.720p.WEB-DL").
    let item = db
        .insert_media_item(
            &loaded.name,
            &loaded.schema.media_type,
            "Magnet Show",
            true,
            "{}",
        )
        .await
        .expect("insert monitored show");

    let rss_bytes = include_bytes!("../../../tests/fixtures/rss_sample.xml");
    let parsed_feed = parse_feed_bytes("sample-rss", rss_bytes).expect("parse rss fixture");
    let releases = store_parsed_items(&db, "sample-rss", parsed_feed)
        .await
        .expect("store releases");

    let fetcher = Arc::new(SafeHttpFetcher::new(db.clone(), Redactor::new()));
    let mock = Arc::new(MockClient::new("mock"));
    let readers: Vec<Arc<dyn ClientReader>> = vec![mock.clone()];
    let downloaders: Vec<Arc<dyn Downloader>> = vec![mock.clone()];

    // dry_run = false -> exactly one grab dispatched!
    let grabber = Arc::new(Grabber::new(db.clone(), fetcher, downloaders, false));
    let pipeline = Pipeline::new(db.clone(), runtime, grabber, 5);

    let first = pipeline
        .process_releases(&releases, None, &readers)
        .await
        .expect("first pipeline run");
    assert_eq!(first.grabs_dispatched, 1);
    assert_eq!(mock.submitted_payloads().len(), 1);

    let grabs = db.list_grabs(20).await.expect("list grabs");
    assert_eq!(grabs.len(), 1);
    assert_eq!(grabs[0].media_id, Some(item.id));
    assert_eq!(grabs[0].state, "grabbed");
    assert_eq!(grabs[0].dry_run, 0);

    // Repeat poll with same fixture -> zero new releases inserted, and re-running pipeline triggers zero extra grabs.
    let parsed_repeat = parse_feed_bytes("sample-rss", rss_bytes).expect("parse rss repeat");
    let new_on_repeat = store_parsed_items(&db, "sample-rss", parsed_repeat)
        .await
        .expect("repeat store");
    assert!(
        new_on_repeat.is_empty(),
        "duplicate releases must be ignored"
    );

    let second = pipeline
        .process_releases(&releases, None, &readers)
        .await
        .expect("second pipeline run");
    assert_eq!(second.grabs_dispatched, 0);
    assert_eq!(mock.submitted_payloads().len(), 1);
    assert_eq!(db.list_grabs(20).await.expect("grabs").len(), 1);
}

#[tokio::test]
async fn daemon_opens_unix_socket_and_no_http_listener_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::default();
    cfg.app.data_dir = dir.path().join("data");
    cfg.api.unix_socket = dir.path().join("data/annatarr.sock");
    cfg.definitions.dir = dir.path().join("indexers");
    cfg.plugins = vec![show_plugin_config()];
    assert!(cfg.api.http.is_none());

    let (sd_tx, sd_rx) = tokio::sync::watch::channel(false);
    let sock_path = cfg.api.unix_socket.clone();
    let daemon_handle = tokio::spawn(async move { run_daemon(cfg, Some(sd_rx)).await });

    let client = UnixApiClient::new(&sock_path);
    let mut last_err = None;
    let mut ready = false;
    for _ in 0..300 {
        if daemon_handle.is_finished() {
            let res = daemon_handle.await.expect("daemon join");
            panic!("daemon exited unexpectedly before socket came up: {res:?}");
        }
        match client.health().await {
            Ok(_) => {
                ready = true;
                break;
            }
            Err(e) => {
                last_err = Some(format!("exists={} err={e:#}", sock_path.exists()));
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        ready,
        "daemon Unix socket failed to come up (last={last_err:?})"
    );

    let health = client.health().await.expect("unix health");
    assert!(health.ok);
    assert!(health.dry_run);

    let schemas = client.schemas().await.expect("unix schemas");
    assert_eq!(schemas.len(), 1);
    assert_eq!(schemas[0].schema.media_type, "show");

    let _ = sd_tx.send(true);
    daemon_handle
        .await
        .expect("daemon join")
        .expect("daemon clean shutdown");
}

#[tokio::test]
async fn embedded_settings_change_wasm_policy_and_survive_restart() -> anyhow::Result<()> {
    use annatarr_core::{
        daemon::AppContext,
        plugin::{FileInfo, MediaItem, ReleaseEntry, VerdictAction},
    };
    let mut plugin = show_plugin_config();
    plugin
        .settings
        .insert("quality_cutoff".into(), "2160p-bluray".into());
    let cfg = Config {
        plugins: vec![plugin],
        ..Default::default()
    };
    let db = Database::open_in_memory().await?;
    let ctx = AppContext::with_database(cfg.clone(), db.clone()).await?;
    let name = "show-plugin";
    let mut schema = ctx.runtime.describe(name).await?;
    assert_eq!(schema.ui.library.layout, "poster_grid");
    assert_eq!(schema.values["quality_cutoff"], "2160p-bluray");
    schema.ui.library.columns.push("unknown".into());
    assert!(schema.validate_presentation().is_err());
    let release = ReleaseEntry {
        id: 1,
        title: "Example.S01E01.1080p.WEB-DL".into(),
        link: String::new(),
        indexer: String::new(),
        published: String::new(),
        size_bytes: None,
    };
    let parsed = ctx.runtime.parse_release(name, &release.title).await?;
    let item = MediaItem {
        id: 1,
        title: "Example".into(),
        monitored: true,
        properties: vec![],
    };
    let files = [FileInfo {
        path: "sample".into(),
        size_bytes: 1,
        quality: Some("720p-webdl".into()),
    }];
    assert_eq!(
        ctx.runtime
            .evaluate(name, &release, &parsed, &item, &files)
            .await?
            .action,
        VerdictAction::Upgrade
    );
    for key in ["http_hosts", "allow_upgrades"] {
        assert!(
            ctx.api
                .save_settings(name, BTreeMap::from([(key.into(), "bad".into())]))
                .await
                .is_err()
        );
    }
    ctx.api
        .save_settings(
            name,
            BTreeMap::from([("allow_upgrades".into(), "false".into())]),
        )
        .await?;
    assert_eq!(
        ctx.runtime
            .evaluate(name, &release, &parsed, &item, &files)
            .await?
            .action,
        VerdictAction::Skip
    );
    drop(ctx);
    let restarted = AppContext::with_database(cfg, db).await?;
    assert_eq!(
        restarted.runtime.describe(name).await?.values["allow_upgrades"],
        "false"
    );
    restarted.api.save_settings(name, BTreeMap::new()).await?;
    assert_eq!(
        restarted.runtime.describe(name).await?.values["allow_upgrades"],
        "true"
    );
    Ok(())
}

#[tokio::test]
async fn scan_batches_preserve_quality_and_import_only_once() -> anyhow::Result<()> {
    use annatarr_core::library_scan::import_discovered_for_library;
    let db = Database::open_in_memory().await?;
    let runtime = WasmtimeRuntime::with_concurrency(Default::default(), 3)?;
    let cfg = show_plugin_config();
    runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
    let root = tempfile::tempdir()?;
    let library = db
        .upsert_library(root.path().to_str().unwrap(), &cfg.name)
        .await?;
    for episode in 1..=65 {
        std::fs::write(
            root.path()
                .join(format!("東京.S01E{episode:02}.720p.HDTV.mkv")),
            b"video",
        )?;
    }
    std::fs::write(root.path().join("東京.S01E01.720p.HDTV.nfo"), b"sidecar")?;
    assert_eq!(
        import_discovered_for_library(&db, &runtime, library.id).await?,
        (66, 1)
    );
    assert_eq!(
        import_discovered_for_library(&db, &runtime, library.id).await?,
        (66, 0)
    );
    let files = db.list_library_files_for_plugin(&cfg.name).await?;
    assert_eq!(files.len(), 66);
    for file in files {
        let expected = file.file_path.ends_with(".mkv").then_some("720p-hdtv");
        assert_eq!(file.quality.as_deref(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_matching_keeps_feed_order_and_grab_cap() -> anyhow::Result<()> {
    let db = Database::open_in_memory().await?;
    let runtime = Arc::new(WasmtimeRuntime::with_concurrency(Default::default(), 2)?);
    let show = show_plugin_config();
    let mut movie = show.clone();
    movie.name = "movie-plugin".into();
    movie.path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/movie-plugin/movie_plugin.wasm");
    runtime.load_plugin(&show, &BTreeMap::new()).await?;
    runtime.load_plugin(&movie, &BTreeMap::new()).await?;
    db.insert_media_item(&show.name, "show", "Magnet Show", true, "{}")
        .await?;
    let feed = parse_feed_bytes(
        "sample",
        include_bytes!("../../../tests/fixtures/rss_sample.xml"),
    )?;
    let mut releases = store_parsed_items(&db, "sample", feed).await?;
    // Both candidates qualify and use the mock client's local magnet path.
    let magnet = releases
        .iter()
        .find(|r| r.link.starts_with("magnet:"))
        .unwrap()
        .link
        .clone();
    for (i, row) in releases.iter_mut().enumerate() {
        row.link = magnet.clone();
        row.title = format!("Magnet.Show.S01E0{}.720p.WEB-DL", i + 1);
    }
    let fetcher = Arc::new(SafeHttpFetcher::new(db.clone(), Redactor::new()));
    let mock = Arc::new(MockClient::new("mock"));
    let grabber = Arc::new(Grabber::new(db.clone(), fetcher, vec![mock.clone()], false));
    let pipeline = Pipeline::new(db.clone(), runtime, grabber, 1);
    let summary = pipeline.process_releases(&releases, None, &[]).await?;
    assert_eq!(summary.candidates_recorded, 4);
    assert_eq!(db.list_candidates(10).await?.len(), 4);
    assert_eq!(summary.grabs_dispatched, 1);
    assert_eq!(mock.submitted_payloads().len(), 1);
    assert_eq!(db.list_grabs(10).await?[0].release_id, releases[0].id);
    Ok(())
}

#[tokio::test]
async fn runtime_settings_persist_toggle_live_and_guard_download_root() -> anyhow::Result<()> {
    use annatarr_core::config::RuntimeSettings;
    use annatarr_core::daemon::AppContext;
    use annatarr_core::importer::Method;

    let db = Database::open_in_memory().await?;
    let mut cfg = Config::default();
    assert!(cfg.app.dry_run);
    assert!(cfg.imports.download_root.is_none());

    let ctx = AppContext::with_database(cfg.clone(), db.clone()).await?;
    assert!(ctx.grabber.is_dry_run());
    let resp = ctx.api.dispatch("GET", "/api/v1/health", &[]).await;
    let health: serde_json::Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(health["dry_run"], true);
    assert!(!ctx.api.runtime_settings_view().download_root_configured);

    // Enabling imports without imports.download_root in config.toml must be rejected.
    let mut bad = ctx.api.runtime_settings();
    bad.imports_enabled = true;
    let err = ctx.api.save_runtime_settings(bad).await.unwrap_err();
    assert!(err.to_string().contains("imports.download_root"));

    // Max grabs out of range must be rejected.
    let mut zero = ctx.api.runtime_settings();
    zero.max_grabs_per_cycle = 0;
    assert!(ctx.api.save_runtime_settings(zero).await.is_err());

    // Live toggle of dry_run and max_grabs_per_cycle applies immediately without restart.
    let next = RuntimeSettings {
        dry_run: false,
        max_grabs_per_cycle: 12,
        imports_enabled: false,
        imports_method: Method::Copy,
        imports_fallback_to_copy: false,
    };
    let view = ctx.api.save_runtime_settings(next.clone()).await?;
    assert_eq!(view.settings, next);
    assert!(!ctx.grabber.is_dry_run());
    let resp = ctx.api.dispatch("GET", "/api/v1/health", &[]).await;
    let health: serde_json::Value = serde_json::from_slice(&resp.body)?;
    assert_eq!(health["dry_run"], false);

    // Persisted settings survive a simulated restart and override config.toml defaults.
    drop(ctx);
    cfg.imports.download_root = Some(PathBuf::from("/downloads"));
    let ctx2 = AppContext::with_database(cfg, db.clone()).await?;
    assert_eq!(ctx2.api.runtime_settings(), next);
    assert!(!ctx2.grabber.is_dry_run());
    assert!(ctx2.api.runtime_settings_view().download_root_configured);

    // Now that download_root is configured, imports_enabled can be turned on live.
    let mut enabled = next.clone();
    enabled.imports_enabled = true;
    let view2 = ctx2.api.save_runtime_settings(enabled.clone()).await?;
    assert!(view2.settings.imports_enabled);
    assert_eq!(db.get_runtime_settings().await?, Some(enabled));
    Ok(())
}

#[tokio::test]
async fn plugin_updates_install_and_hot_reload_in_place() -> anyhow::Result<()> {
    use annatarr_core::daemon::AppContext;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let initial_dir = root.join("initial/sandbox-test-plugin");
    let catalog_dir = root.join("catalog");
    let data_dir = root.join("data");
    std::fs::create_dir_all(&initial_dir)?;
    std::fs::create_dir_all(&data_dir)?;

    let wasm_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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

    let db = Database::open_in_memory().await?;
    let ctx = AppContext::with_database(cfg, db).await?;
    ctx.api.set_plugin_source(source_path);
    assert_eq!(
        ctx.runtime
            .loaded_info("sandbox-test-plugin")
            .unwrap()
            .version,
        "0.1.0"
    );

    let snapshot = ctx.api.check_plugin_updates().await?;
    assert!(snapshot.checked_at.is_some());
    assert_eq!(snapshot.plugins.len(), 1);
    assert_eq!(snapshot.plugins[0].name, "sandbox-test-plugin");
    assert_eq!(snapshot.plugins[0].installed_version.as_deref(), Some("0.1.0"));
    assert_eq!(snapshot.plugins[0].available_version, "0.2.0");
    assert_eq!(snapshot.plugins[0].status, "update available");
    assert!(snapshot.plugins[0].can_update);

    let result = ctx.api.update_plugin("sandbox-test-plugin").await?;
    assert!(result.reloaded);
    assert_eq!(result.version, "0.2.0");
    assert!(result.config_path_differs);
    assert_eq!(
        ctx.runtime
            .loaded_info("sandbox-test-plugin")
            .unwrap()
            .version,
        "0.2.0"
    );

    let after = ctx.api.check_plugin_updates().await?;
    assert_eq!(after.plugins[0].status, "current");
    assert!(!after.plugins[0].can_update);

    let reloaded = ctx.api.reload_plugin("sandbox-test-plugin").await?;
    assert_eq!(reloaded.version, "0.2.0");
    Ok(())
}
