use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use annatarr_core::config::{PluginConfig, PluginGrantsConfig};
use annatarr_core::plugin::wasmtime_runtime::{SandboxLimits, WasmtimeRuntime};
use annatarr_core::plugin::{MediaItem, PluginRuntime, ReleaseEntry};

fn sandbox_wasm_path() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir.join("../../plugins/sandbox-test-plugin/sandbox_test_plugin.wasm")
}

fn sandbox_config() -> PluginConfig {
    PluginConfig {
        name: "sandbox-test-plugin".to_owned(),
        path: sandbox_wasm_path(),
        enabled: true,
        settings: Default::default(),
        grants: PluginGrantsConfig::default(),
    }
}

#[tokio::test]
async fn sandbox_contains_infinite_loop_memory_bomb_and_invalid_outputs() {
    let wasm_path = sandbox_wasm_path();
    assert!(
        wasm_path.exists(),
        "missing built wasm plugin at '{}'; run `cargo build -p sandbox-test-plugin --target wasm32-wasip2 --release` first",
        wasm_path.display()
    );

    let limits = SandboxLimits {
        max_memory_bytes: 16 * 1024 * 1024,
        max_fuel: 2_000_000,
        epoch_ticks: 10,
        call_timeout: Duration::from_secs(2),
        max_consecutive_failures: 10,
    };
    let runtime = WasmtimeRuntime::with_limits(limits).expect("init wasmtime runtime");
    let loaded = runtime
        .load_plugin(&sandbox_config(), &BTreeMap::new())
        .await
        .expect("load sandbox test plugin");
    assert_eq!(loaded.schema.media_type, "sandbox-test");

    // 1. Normal call succeeds.
    let ok = runtime
        .parse_release("sandbox-test-plugin", "Clean.Release")
        .await
        .expect("normal release should parse");
    assert_eq!(ok.media_title, "Clean.Release");

    // 2. Undeclared property keys are stripped while valid keys remain.
    let filtered = runtime
        .parse_release("sandbox-test-plugin", "__UNDECLARED_PROPERTY__")
        .await
        .expect("undeclared properties should be dropped, not panic");
    assert_eq!(filtered.properties.len(), 1);
    assert_eq!(filtered.properties[0].key, "note");

    // 3. Undeclared quality label is rejected.
    let bad_q = runtime
        .parse_release("sandbox-test-plugin", "__UNDECLARED_QUALITY__")
        .await;
    assert!(bad_q.is_err(), "undeclared quality must be rejected");

    // 4. Oversized output (>64KiB string) is rejected.
    let huge = runtime
        .parse_release("sandbox-test-plugin", "__OVERSIZED_OUTPUT__")
        .await;
    assert!(huge.is_err(), "oversized output must be rejected");

    // 5. Bogus matched_item ID is rejected.
    let rel = ReleaseEntry {
        id: 1,
        title: "__BAD_MATCH_ID__".to_owned(),
        link: "https://example.com/1".to_owned(),
        published: "2026-11-26T00:00:00Z".to_owned(),
        indexer: "test".to_owned(),
        size_bytes: None,
    };
    let lib = vec![MediaItem {
        id: 42,
        title: "Real Item".to_owned(),
        monitored: true,
        properties: vec![],
    }];
    let bad_match = runtime
        .match_release("sandbox-test-plugin", &rel, &lib)
        .await;
    assert!(bad_match.is_err(), "bogus matched_item ID must be rejected");

    // 6. Infinite loop is trapped via fuel/epoch.
    let inf = runtime
        .parse_release("sandbox-test-plugin", "__INFINITE_LOOP__")
        .await;
    assert!(inf.is_err(), "infinite loop must trap");

    // 7. Memory bomb is contained by StoreLimits.
    let oom = runtime
        .parse_release("sandbox-test-plugin", "__MEMORY_BOMB__")
        .await;
    assert!(oom.is_err(), "memory bomb must be contained");
}

#[tokio::test]
async fn repeated_failures_disable_plugin() {
    let limits = SandboxLimits {
        max_consecutive_failures: 2,
        max_fuel: 1_000_000,
        ..SandboxLimits::default()
    };
    let runtime = WasmtimeRuntime::with_limits(limits).expect("init wasmtime runtime");
    runtime
        .load_plugin(&sandbox_config(), &BTreeMap::new())
        .await
        .expect("load plugin");

    assert!(
        runtime
            .parse_release("sandbox-test-plugin", "__INFINITE_LOOP__")
            .await
            .is_err()
    );
    assert!(
        runtime
            .parse_release("sandbox-test-plugin", "__INFINITE_LOOP__")
            .await
            .is_err()
    );

    let statuses = runtime.plugin_statuses();
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].disabled_due_to_errors);
    assert!(!statuses[0].enabled);

    let after = runtime
        .parse_release("sandbox-test-plugin", "Clean.Release")
        .await;
    assert!(
        after.is_err(),
        "disabled plugin must refuse subsequent calls"
    );
}

#[tokio::test]
async fn discovery_is_independent_and_replays_tmdb() -> anyhow::Result<()> {
    use annatarr_core::plugin::{HttpResponse, discovery::DiscoveryStep};
    let runtime = WasmtimeRuntime::new()?;
    let mut cfg = sandbox_config();
    cfg.name = "tmdb-discover".into();
    cfg.path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/tmdb-discover/tmdb_discover.wasm");
    cfg.grants.http_hosts.push("api.themoviedb.org".into());
    runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
    assert!(runtime.list_loaded().is_empty());
    assert!(runtime.get_loaded(&cfg.name).is_none());
    assert!(runtime.discovery_sources().is_empty());
    assert!(
        runtime
            .discover(&cfg.name, "trending", 1, vec![], vec![])
            .await
            .is_err()
    );
    runtime
        .load_plugin(&sandbox_config(), &BTreeMap::new())
        .await?;
    assert!(runtime.discovery_sources().is_empty());
    let mut movie = sandbox_config();
    movie.name = "movie-plugin".into();
    movie.path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins/movie-plugin/movie_plugin.wasm");
    runtime.load_plugin(&movie, &BTreeMap::new()).await?;
    assert_eq!(runtime.discovery_sources().len(), 4);
    assert_eq!(runtime.discovery_policy(&cfg.name).unwrap().max_rounds, 2);
    let DiscoveryStep::Need(n) = runtime
        .discover(&cfg.name, "trending", 2, vec![], vec![])
        .await?
    else {
        panic!()
    };
    assert_eq!(
        n.requests[0].url,
        "https://api.themoviedb.org/3/trending/movie/week?page=2"
    );
    assert_eq!(n.requests[0].credential.as_deref(), Some("tmdb"));
    let response=HttpResponse{id:1,status:200,error:None,body:br#"{"results":[{"id":42,"title":"Test","release_date":"2000-01-02"},{"id":99,"title":"Hidden","adult":true}],"total_pages":3}"#.to_vec()};
    let DiscoveryStep::Done(page) = runtime
        .discover(&cfg.name, "trending", 2, vec![response], n.state)
        .await?
    else {
        panic!()
    };
    assert_eq!(page.next_page, Some(3));
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].year, Some(2000));
    Ok(())
}

#[tokio::test]
async fn concurrent_invalid_outputs_count_as_failures() -> anyhow::Result<()> {
    let runtime = WasmtimeRuntime::with_concurrency(
        SandboxLimits {
            max_consecutive_failures: 2,
            ..Default::default()
        },
        2,
    )?;
    let cfg = sandbox_config();
    runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
    let (a, b) = tokio::join!(
        runtime.parse_release(&cfg.name, "__UNDECLARED_QUALITY__"),
        runtime.parse_release(&cfg.name, "__UNDECLARED_QUALITY__"),
    );
    assert!(a.is_err() && b.is_err());
    assert!(runtime.plugin_statuses()[0].disabled_due_to_errors);
    Ok(())
}

#[test]
fn wasm_concurrency_has_a_bounded_default_and_rejects_zero() {
    use annatarr_core::config::Config;
    assert!((1..=4).contains(&Config::default().wasm.max_concurrent_calls));
    assert!(Config::from_toml_str("[wasm]\nmax_concurrent_calls = 0").is_err());
    assert!(WasmtimeRuntime::with_concurrency(Default::default(), 0).is_err());
    let cfg = Config::from_toml_str("[wasm]\nmax_concurrent_calls = 2").unwrap();
    assert_eq!(cfg.wasm.max_concurrent_calls, 2);
}
