//! Wasmtime Component Model implementation of [`PluginRuntime`].
//!
//! Enforces strict per-call isolation:
//! - Fresh `Store` and component instance on every call, run on `spawn_blocking`
//! - Zero-capability `WasiCtx` (no filesystem preopens, env vars, stdio, or sockets)
//! - Separate `Linker` per plugin exporting only `annatarr:plugin/host::log`
//! - Fuel metering, epoch-based deadline interruption, memory `StoreLimits`, and outer timeout
//! - Output validation and automatic disabling after consecutive plugin failures

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Config as WasmConfig, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use super::discovery::{self, wire};
use crate::config::PluginConfig;
use crate::plugin::{
    EffectivePolicy, EnrichStep, FetchError, FileInfo, HttpRequest, HttpResponse, LoadedPlugin,
    MatchDecision, MatchResult, MediaItem, MediaSchema, NeedMore, ParsedRelease, PluginManifest,
    PluginRuntime, PluginStatus, PropValue, Property, QualityDef, ReleaseEntry, Verdict,
    VerdictAction, validate_enrich_step, validate_match_result, validate_parsed_release,
    validate_schema, validate_verdict,
};
use crate::secrets::SecretString;

mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "media-plugin",
    });
}

use bindings::annatarr::plugin::{host as wit_host, types as wit_types};
use bindings::exports::annatarr::plugin::enrich as wit_enrich;

fn wt(context: impl std::fmt::Display, err: wasmtime::Error) -> anyhow::Error {
    anyhow::anyhow!("{context}: {err:#}")
}

/// Configurable sandbox resource caps applied to every plugin invocation.
#[derive(Debug, Clone)]
pub struct SandboxLimits {
    /// Maximum linear memory growth per call in bytes.
    pub max_memory_bytes: usize,
    /// Maximum Wasm instructions (fuel) per call.
    pub max_fuel: u64,
    /// Number of 50ms epoch ticks allowed per call before trapping.
    pub epoch_ticks: u64,
    /// Hard wall-clock timeout wrapping `spawn_blocking`.
    pub call_timeout: Duration,
    /// Consecutive failure count before a plugin is disabled automatically.
    pub max_consecutive_failures: u32,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 32 * 1024 * 1024,
            max_fuel: 50_000_000,
            epoch_ticks: 20, // 20 * 50ms = 1s
            call_timeout: Duration::from_secs(2),
            max_consecutive_failures: 3,
        }
    }
}

struct HostState {
    plugin_name: String,
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl wit_host::Host for HostState {
    fn log(&mut self, level: String, message: String) {
        let truncated: String = message.chars().take(1024).collect();
        match level.to_ascii_lowercase().as_str() {
            "error" => tracing::error!(plugin = %self.plugin_name, "{truncated}"),
            "warn" => tracing::warn!(plugin = %self.plugin_name, "{truncated}"),
            "debug" => tracing::debug!(plugin = %self.plugin_name, "{truncated}"),
            "trace" => tracing::trace!(plugin = %self.plugin_name, "{truncated}"),
            _ => tracing::info!(plugin = %self.plugin_name, "{truncated}"),
        }
    }
}

struct RegisteredPlugin {
    feeds: Vec<wire::Feed>,
    loaded: LoadedPlugin,
    policy: EffectivePolicy,
    tmdb_allowed: bool,
    external_tmdb: Option<super::EffectiveCredential>,
    component: Component,
    linker: Arc<Linker<HostState>>,
    consecutive_failures: u32,
    disabled_due_to_errors: bool,
    last_error: Option<String>,
}

/// Wasmtime-backed [`PluginRuntime`].
pub struct WasmtimeRuntime {
    engine: Engine,
    limits: SandboxLimits,
    plugins: RwLock<BTreeMap<String, RegisteredPlugin>>,
    order: RwLock<Vec<String>>,
    epoch_running: Arc<AtomicBool>,
    epoch_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WasmtimeRuntime {
    fn drop(&mut self) {
        self.epoch_running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.epoch_thread.take() {
            let _ = handle.join();
        }
    }
}

impl WasmtimeRuntime {
    /// Creates a new Wasmtime runtime with default sandbox limits.
    pub fn new() -> Result<Self> {
        Self::with_limits(SandboxLimits::default())
    }

    /// Creates a new Wasmtime runtime with explicit sandbox limits.
    pub fn with_limits(limits: SandboxLimits) -> Result<Self> {
        let mut config = WasmConfig::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        config.epoch_interruption(true);

        let engine =
            Engine::new(&config).map_err(|e| wt("failed to initialize wasmtime Engine", e))?;
        let epoch_running = Arc::new(AtomicBool::new(true));
        let engine_clone = engine.clone();
        let running_clone = Arc::clone(&epoch_running);

        let epoch_thread = std::thread::Builder::new()
            .name("annatarr-wasm-epoch".to_owned())
            .spawn(move || {
                while running_clone.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    engine_clone.increment_epoch();
                }
            })
            .context("failed to spawn wasm epoch ticker thread")?;

        Ok(Self {
            engine,
            limits,
            plugins: RwLock::new(BTreeMap::new()),
            order: RwLock::new(Vec::new()),
            epoch_running,
            epoch_thread: Some(epoch_thread),
        })
    }

    fn build_store(&self, plugin_name: &str) -> Result<Store<HostState>> {
        // Zero-capability WasiCtx: no preopens, no env, no args, no network, null stdio.
        let wasi = WasiCtx::builder().build();
        let limits = StoreLimitsBuilder::new()
            .memory_size(self.limits.max_memory_bytes)
            .instances(16)
            .tables(16)
            .memories(4)
            .build();
        let state = HostState {
            plugin_name: plugin_name.to_owned(),
            wasi,
            table: ResourceTable::new(),
            limits,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(self.limits.max_fuel)
            .map_err(|e| wt("failed to set wasm fuel", e))?;
        store.set_epoch_deadline(self.limits.epoch_ticks);
        Ok(store)
    }

    fn build_plugin_linker(&self) -> Result<Linker<HostState>> {
        // Separate Linker per plugin; expose zero host capabilities besides log.
        let mut linker = Linker::new(&self.engine);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker)
            .map_err(|e| wt("failed to link minimal wasi p2 stubs", e))?;
        wit_host::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |s| s)
            .map_err(|e| wt("failed to link annatarr:plugin/host", e))?;
        Ok(linker)
    }

    fn record_success(&self, plugin_name: &str) {
        if let Ok(mut map) = self.plugins.write()
            && let Some(entry) = map.get_mut(plugin_name)
        {
            entry.consecutive_failures = 0;
            entry.last_error = None;
        }
    }

    fn record_failure(&self, plugin_name: &str, err_msg: &str) {
        if let Ok(mut map) = self.plugins.write()
            && let Some(entry) = map.get_mut(plugin_name)
        {
            entry.consecutive_failures += 1;
            entry.last_error = Some(err_msg.to_owned());
            if entry.consecutive_failures >= self.limits.max_consecutive_failures
                && !entry.disabled_due_to_errors
            {
                entry.disabled_due_to_errors = true;
                tracing::error!(
                    plugin = %plugin_name,
                    failures = entry.consecutive_failures,
                    error = %err_msg,
                    "disabling plugin after repeated errors/timeouts"
                );
            }
        }
    }

    fn snapshot_for_call(
        &self,
        plugin_name: &str,
    ) -> Result<(Component, Arc<Linker<HostState>>, MediaSchema)> {
        let map = self
            .plugins
            .read()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
        let entry = map
            .get(plugin_name)
            .with_context(|| format!("plugin '{plugin_name}' is not loaded"))?;
        if entry.disabled_due_to_errors {
            bail!(
                "plugin '{plugin_name}' is disabled due to repeated errors: {}",
                entry.last_error.as_deref().unwrap_or("unknown error")
            );
        }
        Ok((
            entry.component.clone(),
            Arc::clone(&entry.linker),
            entry.loaded.schema.clone(),
        ))
    }

    async fn run_sandboxed<T, F>(&self, plugin_name: &str, op_name: &str, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store<HostState>, &bindings::MediaPlugin) -> Result<T> + Send + 'static,
    {
        self.run_component(plugin_name, op_name, move |store, raw| {
            let instance = bindings::MediaPlugin::new(&mut *store, raw)
                .map_err(|e| wt("instantiate media plugin", e))?;
            f(store, &instance)
        })
        .await
    }

    async fn run_component<T, F>(&self, plugin_name: &str, op_name: &str, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store<HostState>, &wasmtime::component::Instance) -> Result<T>
            + Send
            + 'static,
    {
        let (component, linker, schema) = self.snapshot_for_call(plugin_name)?;
        let mut store = self.build_store(plugin_name)?;
        let timeout = self.limits.call_timeout;

        let join_handle = tokio::task::spawn_blocking(move || -> Result<T> {
            let raw = linker
                .instantiate(&mut store, &component)
                .map_err(|e| wt("instantiate component", e))?;
            if !schema.values.is_empty() {
                let configure = raw
                    .get_typed_func::<(Vec<(String, String)>,), ()>(&mut store, "configure")
                    .map_err(|e| wt("invalid configure export", e))?;
                configure
                    .call(&mut store, (schema.values.into_iter().collect(),))
                    .map_err(|e| wt("configure failed", e))?;
            }
            f(&mut store, &raw)
        });

        let result = match tokio::time::timeout(timeout, join_handle).await {
            Ok(Ok(inner)) => inner,
            Ok(Err(join_err)) => Err(anyhow::anyhow!(
                "plugin '{plugin_name}' {op_name} panicked: {join_err}"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "plugin '{plugin_name}' {op_name} timed out after {:?}",
                timeout
            )),
        };

        match &result {
            Ok(_) => self.record_success(plugin_name),
            Err(err) => self.record_failure(plugin_name, &err.to_string()),
        }

        result
    }
}

#[async_trait]
impl PluginRuntime for WasmtimeRuntime {
    fn discovery_sources(&self) -> Vec<discovery::Source> {
        let Ok(map) = self.plugins.read() else {
            return vec![];
        };
        // Resolve against live media schemas, including changes from sandbox failures.
        let active: std::collections::BTreeSet<_> = map
            .values()
            .filter(|p| !p.disabled_due_to_errors && p.feeds.is_empty())
            .map(|p| p.loaded.schema.media_type.as_str())
            .collect();
        map.values()
            .filter(|p| !p.disabled_due_to_errors)
            .flat_map(|p| {
                p.feeds
                    .iter()
                    .filter(|f| active.contains(f.media_type.as_str()))
                    .cloned()
                    .map(|feed| discovery::Source {
                        plugin: p.loaded.name.clone(),
                        feed,
                    })
            })
            .collect()
    }
    fn discovery_policy(&self, name: &str) -> Option<EffectivePolicy> {
        let map = self.plugins.read().ok()?;
        let p = map.get(name)?;
        (!p.disabled_due_to_errors && !p.feeds.is_empty()).then(|| p.policy.clone())
    }
    async fn discover(
        &self,
        name: &str,
        feed: &str,
        number: u32,
        responses: Vec<HttpResponse>,
        state: Vec<u8>,
    ) -> Result<wire::DiscoveryStep> {
        use wire::annatarr::plugin::enrich as d;
        anyhow::ensure!(
            self.discovery_sources()
                .iter()
                .any(|s| s.plugin == name && s.feed.id == feed),
            "feed has no active media plugin"
        );
        let feed = feed.to_owned();
        self.run_component(name, "discover", move |store, raw| {
            let provider = wire::DiscoveryPlugin::new(&mut *store, raw)
                .map_err(|e| wt("discovery exports", e))?;
            let responses = responses
                .into_iter()
                .map(|r| d::HttpResponse {
                    id: r.id,
                    status: r.status,
                    body: r.body,
                    error: r.error.map(|e| match e {
                        FetchError::Timeout => d::FetchError::Timeout,
                        FetchError::Blocked => d::FetchError::Blocked,
                        FetchError::Network => d::FetchError::Network,
                        FetchError::TooLarge => d::FetchError::TooLarge,
                    }),
                })
                .collect::<Vec<_>>();
            provider
                .call_discover(store, &feed, number, &responses, &state)
                .map_err(|e| wt("discover", e))
        })
        .await
    }
    async fn load_plugin(
        &self,
        cfg: &PluginConfig,
        secrets: &BTreeMap<String, SecretString>,
    ) -> Result<LoadedPlugin> {
        let manifest = PluginManifest::load_for_wasm(&cfg.path)?;
        if manifest.plugin.name != cfg.name {
            bail!(
                "config plugin name '{}' does not match manifest [plugin].name '{}' in '{}'",
                cfg.name,
                manifest.plugin.name,
                cfg.path.display()
            );
        }

        let policy = EffectivePolicy::intersect(&manifest, cfg, secrets)?;
        let tmdb_allowed = policy.allow_hosts.contains(crate::metadata::HOST)
            && cfg.grants.credentials.contains_key("tmdb")
            && manifest
                .credentials
                .get("tmdb")
                .is_some_and(|v| v.attach == "bearer");
        let engine = self.engine.clone();
        let wasm_path = cfg.path.clone();
        let component = tokio::task::spawn_blocking(move || {
            Component::from_file(&engine, &wasm_path).map_err(|e| {
                wt(
                    format!("failed to compile wasm component '{}'", wasm_path.display()),
                    e,
                )
            })
        })
        .await
        .context("component load task panicked")??;

        let linker = Arc::new(self.build_plugin_linker()?);
        let mut store = self.build_store(&cfg.name)?;
        let comp_clone = component.clone();
        let linker_clone = Arc::clone(&linker);
        let plugin_name = cfg.name.clone();

        let discovery_role = manifest.capabilities.discover.is_some();
        let (mut schema, feeds) = tokio::time::timeout(
            self.limits.call_timeout,
            tokio::task::spawn_blocking(move || -> Result<(MediaSchema, Vec<wire::Feed>)> {
                let component_instance = linker_clone
                    .instantiate(&mut store, &comp_clone)
                    .map_err(|e| wt("component instantiation failed", e))?;
                if discovery_role {
                    let provider = wire::DiscoveryPlugin::new(&mut store, &component_instance)
                        .map_err(|e| wt("invalid discovery exports", e))?;
                    let feeds = provider
                        .call_list_feeds(&mut store)
                        .map_err(|e| wt("list-feeds", e))?;
                    discovery::validate_feeds(&feeds)?;
                    return Ok((
                        MediaSchema {
                            display_name: plugin_name,
                            ..Default::default()
                        },
                        feeds,
                    ));
                }
                let instance = bindings::MediaPlugin::new(&mut store, &component_instance)
                    .map_err(|e| {
                        wt(
                            format!("failed to instantiate plugin '{plugin_name}' for describe"),
                            e,
                        )
                    })?;
                let raw = instance
                    .call_describe(&mut store)
                    .map_err(|e| wt(format!("plugin '{plugin_name}' describe() trapped"), e))?;
                let mut schema = from_wit_schema(raw);
                if component_instance
                    .get_func(&mut store, "describe-hierarchy")
                    .is_some()
                {
                    let describe = component_instance
                        .get_typed_func::<(), (Vec<String>,)>(&mut store, "describe-hierarchy")
                        .map_err(|e| wt("invalid hierarchy export", e))?;
                    schema.hierarchy = describe
                        .call(&mut store, ())
                        .map_err(|e| wt("hierarchy export failed", e))?
                        .0;
                }
                for export in ["describe-ui", "describe-settings"] {
                    if component_instance.get_func(&mut store, export).is_none() {
                        continue;
                    }
                    let read = component_instance
                        .get_typed_func::<(), (String,)>(&mut store, export)
                        .map_err(|e| wt(export, e))?;
                    let (doc,) = read.call(&mut store, ()).map_err(|e| wt(export, e))?;
                    anyhow::ensure!(doc.len() <= 65536, "{export} exceeds 64 KiB");
                    if export == "describe-ui" {
                        schema.ui = serde_json::from_str(&doc).context("invalid UI schema")?;
                    } else {
                        schema.settings =
                            serde_json::from_str(&doc).context("invalid settings schema")?;
                    }
                }
                if !schema.settings.is_empty() {
                    component_instance
                        .get_typed_func::<(Vec<(String, String)>,), ()>(&mut store, "configure")
                        .map_err(|e| wt("missing or incompatible configure export", e))?;
                }
                Ok((schema, vec![]))
            }),
        )
        .await
        .with_context(|| format!("plugin '{}' describe() timed out", cfg.name))?
        .with_context(|| format!("plugin '{}' describe() panicked", cfg.name))??;

        if !discovery_role {
            validate_schema(&schema, &manifest)?;
        }
        schema.values = schema.preferences(&cfg.settings)?;

        let loaded = LoadedPlugin {
            name: cfg.name.clone(),
            version: manifest.plugin.version,
            path: cfg.path.clone(),
            schema,
            effective_hosts: policy.allow_hosts.iter().cloned().collect(),
            effective_credentials: policy.credentials.keys().cloned().collect(),
            enrich_enabled: !discovery_role && !policy.allow_hosts.is_empty(),
            max_rounds: policy.max_rounds,
        };

        {
            let mut map = self
                .plugins
                .write()
                .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
            map.insert(
                cfg.name.clone(),
                RegisteredPlugin {
                    feeds,
                    loaded: loaded.clone(),
                    tmdb_allowed,
                    external_tmdb: policy.credentials.get("tmdb").cloned(),
                    policy,
                    component,
                    linker,
                    consecutive_failures: 0,
                    disabled_due_to_errors: false,
                    last_error: None,
                },
            );
        }
        {
            let mut order = self
                .order
                .write()
                .map_err(|_| anyhow::anyhow!("plugin order lock poisoned"))?;
            if !order.contains(&cfg.name) {
                order.push(cfg.name.clone());
            }
        }

        tracing::info!(
            plugin = %loaded.name,
            media_type = %loaded.schema.media_type,
            hosts = ?loaded.effective_hosts,
            "loaded WASM plugin"
        );

        Ok(loaded)
    }

    async fn describe(&self, plugin: &str) -> Result<MediaSchema> {
        let map = self
            .plugins
            .read()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
        let entry = map
            .get(plugin)
            .with_context(|| format!("plugin '{plugin}' is not loaded"))?;
        anyhow::ensure!(entry.feeds.is_empty(), "not a media plugin");
        Ok(entry.loaded.schema.clone())
    }

    async fn parse_release(&self, plugin: &str, title: &str) -> Result<ParsedRelease> {
        let (_, _, schema) = self.snapshot_for_call(plugin)?;
        let title_owned = title.to_owned();
        let pname = plugin.to_owned();

        let mut parsed = self
            .run_sandboxed(plugin, "parse_release", move |store, instance| {
                let raw = instance
                    .call_parse_release(store, &title_owned)
                    .map_err(|e| wt(format!("plugin '{pname}' parse_release trapped"), e))?;
                Ok(from_wit_parsed(raw))
            })
            .await?;

        if let Err(err) = validate_parsed_release(plugin, &schema, &mut parsed) {
            self.record_failure(plugin, &err.to_string());
            return Err(err);
        }
        Ok(parsed)
    }

    async fn match_release(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        library: &[MediaItem],
    ) -> Result<MatchResult> {
        let (_, _, schema) = self.snapshot_for_call(plugin)?;
        let release_owned = release.clone();
        let library_owned = library.to_vec();
        let pname = plugin.to_owned();

        let mut matched = self
            .run_sandboxed(plugin, "match_release", move |store, instance| {
                let wit_rel = to_wit_release(&release_owned);
                let wit_lib: Vec<wit_types::MediaItem> =
                    library_owned.iter().map(to_wit_item).collect();
                let raw = instance
                    .call_match_release(store, &wit_rel, &wit_lib)
                    .map_err(|e| wt(format!("plugin '{pname}' match_release trapped"), e))?;
                Ok(from_wit_match(raw))
            })
            .await?;

        if let Err(err) = validate_match_result(plugin, &schema, library, &mut matched) {
            self.record_failure(plugin, &err.to_string());
            return Err(err);
        }
        Ok(matched)
    }

    async fn evaluate(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        parsed: &ParsedRelease,
        item: &MediaItem,
        existing: &[FileInfo],
    ) -> Result<Verdict> {
        let release_owned = release.clone();
        let parsed_owned = parsed.clone();
        let item_owned = item.clone();
        let existing_owned = existing.to_vec();
        let pname = plugin.to_owned();

        let verdict = self
            .run_sandboxed(plugin, "evaluate", move |store, instance| {
                let wit_rel = to_wit_release(&release_owned);
                let wit_parsed = to_wit_parsed(&parsed_owned);
                let wit_item = to_wit_item(&item_owned);
                let wit_files: Vec<wit_types::FileInfo> =
                    existing_owned.iter().map(to_wit_file).collect();
                let raw = instance
                    .call_evaluate(store, &wit_rel, &wit_parsed, &wit_item, &wit_files)
                    .map_err(|e| wt(format!("plugin '{pname}' evaluate trapped"), e))?;
                Ok(from_wit_verdict(raw))
            })
            .await?;

        if let Err(err) = validate_verdict(&verdict) {
            self.record_failure(plugin, &err.to_string());
            return Err(err);
        }
        Ok(verdict)
    }

    async fn enrich_step(
        &self,
        plugin: &str,
        item: &MediaItem,
        state: Option<&[u8]>,
        responses: &[HttpResponse],
    ) -> Result<EnrichStep> {
        let (_, _, schema) = self.snapshot_for_call(plugin)?;
        let item_owned = item.clone();
        let state_owned = state.map(|s| s.to_vec());
        let responses_owned = responses.to_vec();
        let pname = plugin.to_owned();

        let mut step = self
            .run_sandboxed(plugin, "enrich_step", move |store, instance| {
                let wit_item = to_wit_item(&item_owned);
                let wit_resps: Vec<wit_enrich::HttpResponse> =
                    responses_owned.iter().map(to_wit_response).collect();
                let raw = instance
                    .annatarr_plugin_enrich()
                    .call_enrich_step(store, &wit_item, state_owned.as_deref(), &wit_resps)
                    .map_err(|e| wt(format!("plugin '{pname}' enrich_step trapped"), e))?;
                Ok(from_wit_step(raw))
            })
            .await?;

        if let Err(err) = validate_enrich_step(plugin, &schema, &mut step) {
            self.record_failure(plugin, &err.to_string());
            return Err(err);
        }
        Ok(step)
    }

    fn tmdb_consumers(&self) -> Vec<(String, String, bool)> {
        let Ok(map) = self.plugins.read() else {
            return vec![];
        };
        map.values()
            .filter(|p| p.tmdb_allowed)
            .map(|p| {
                (
                    p.loaded.name.clone(),
                    p.loaded.schema.display_name.clone(),
                    p.external_tmdb.is_some(),
                )
            })
            .collect()
    }

    fn set_tmdb(&self, value: Option<super::EffectiveCredential>) -> Result<()> {
        let mut map = self
            .plugins
            .write()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
        for p in map.values_mut().filter(|p| p.tmdb_allowed) {
            if let Some(cred) = value.clone().or_else(|| p.external_tmdb.clone()) {
                p.policy.credentials.insert("tmdb".into(), cred);
            } else {
                p.policy.credentials.remove("tmdb");
            }
            p.loaded.effective_credentials = p.policy.credentials.keys().cloned().collect();
        }
        Ok(())
    }

    fn configure(&self, name: &str, values: &super::presentation::Preferences) -> Result<()> {
        let mut map = self
            .plugins
            .write()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
        let schema = &mut map.get_mut(name).context("unknown plugin")?.loaded.schema;
        schema.values = schema.preferences(values)?;
        Ok(())
    }

    fn plugin_statuses(&self) -> Vec<PluginStatus> {
        let Ok(map) = self.plugins.read() else {
            return Vec::new();
        };
        let Ok(order) = self.order.read() else {
            return Vec::new();
        };
        order
            .iter()
            .filter_map(|name| map.get(name))
            .map(|entry| PluginStatus {
                name: entry.loaded.name.clone(),
                media_type: entry.loaded.schema.media_type.clone(),
                display_name: entry.loaded.schema.display_name.clone(),
                enabled: !entry.disabled_due_to_errors,
                disabled_due_to_errors: entry.disabled_due_to_errors,
                consecutive_failures: entry.consecutive_failures,
                last_error: entry.last_error.clone(),
                effective_hosts: entry.loaded.effective_hosts.clone(),
                effective_credentials: entry.loaded.effective_credentials.clone(),
            })
            .collect()
    }

    fn get_loaded(&self, name: &str) -> Option<(LoadedPlugin, EffectivePolicy)> {
        let map = self.plugins.read().ok()?;
        let entry = map.get(name)?;
        if entry.disabled_due_to_errors || !entry.feeds.is_empty() {
            return None;
        }
        Some((entry.loaded.clone(), entry.policy.clone()))
    }

    fn list_loaded(&self) -> Vec<LoadedPlugin> {
        let Ok(map) = self.plugins.read() else {
            return Vec::new();
        };
        let Ok(order) = self.order.read() else {
            return Vec::new();
        };
        order
            .iter()
            .filter_map(|name| map.get(name))
            .filter(|entry| !entry.disabled_due_to_errors && entry.feeds.is_empty())
            .map(|entry| entry.loaded.clone())
            .collect()
    }
}

fn from_wit_schema(raw: wit_types::MediaSchema) -> MediaSchema {
    MediaSchema {
        hierarchy: Vec::new(),
        ui: Default::default(),
        settings: Vec::new(),
        values: Default::default(),
        media_type: raw.media_type,
        display_name: raw.display_name,
        fields: raw
            .fields
            .into_iter()
            .map(|f| crate::plugin::FieldDef {
                name: f.name,
                label: f.label,
                kind: f.kind,
                required: f.required,
                searchable: f.searchable,
                group: f.group,
                widget: f.widget,
            })
            .collect(),
        qualities: raw
            .qualities
            .into_iter()
            .map(|q| QualityDef {
                label: q.label,
                rank: q.rank,
            })
            .collect(),
    }
}

fn from_wit_prop(raw: wit_types::Property) -> Property {
    let value = match raw.value {
        wit_types::PropValue::Text(s) => PropValue::Text(s),
        wit_types::PropValue::Int(i) => PropValue::Int(i),
        wit_types::PropValue::Real(r) => PropValue::Real(r),
        wit_types::PropValue::Flag(b) => PropValue::Flag(b),
        wit_types::PropValue::Strings(v) => PropValue::Strings(v),
    };
    Property {
        key: raw.key,
        value,
    }
}

fn to_wit_prop(p: &Property) -> wit_types::Property {
    let value = match &p.value {
        PropValue::Text(s) => wit_types::PropValue::Text(s.clone()),
        PropValue::Int(i) => wit_types::PropValue::Int(*i),
        PropValue::Real(r) => wit_types::PropValue::Real(*r),
        PropValue::Flag(b) => wit_types::PropValue::Flag(*b),
        PropValue::Strings(v) => wit_types::PropValue::Strings(v.clone()),
    };
    wit_types::Property {
        key: p.key.clone(),
        value,
    }
}

fn to_wit_item(item: &MediaItem) -> wit_types::MediaItem {
    wit_types::MediaItem {
        id: item.id,
        title: item.title.clone(),
        monitored: item.monitored,
        properties: item.properties.iter().map(to_wit_prop).collect(),
    }
}

fn to_wit_release(r: &ReleaseEntry) -> wit_types::ReleaseEntry {
    wit_types::ReleaseEntry {
        id: r.id,
        title: r.title.clone(),
        link: r.link.clone(),
        published: r.published.clone(),
        indexer: r.indexer.clone(),
        size_bytes: r.size_bytes,
    }
}

fn to_wit_file(f: &FileInfo) -> wit_types::FileInfo {
    wit_types::FileInfo {
        path: f.path.clone(),
        size_bytes: f.size_bytes,
        quality: f.quality.clone(),
    }
}

fn from_wit_parsed(raw: wit_types::ParsedRelease) -> ParsedRelease {
    ParsedRelease {
        media_title: raw.media_title,
        quality: raw.quality,
        release_group: raw.release_group,
        properties: raw.properties.into_iter().map(from_wit_prop).collect(),
        raw: raw.raw,
    }
}

fn to_wit_parsed(p: &ParsedRelease) -> wit_types::ParsedRelease {
    wit_types::ParsedRelease {
        media_title: p.media_title.clone(),
        quality: p.quality.clone(),
        release_group: p.release_group.clone(),
        properties: p.properties.iter().map(to_wit_prop).collect(),
        raw: p.raw.clone(),
    }
}

fn from_wit_match(raw: wit_types::MatchResult) -> MatchResult {
    let decision = match raw.decision {
        wit_types::MatchDecision::NoMatch => MatchDecision::NoMatch,
        wit_types::MatchDecision::Matched => MatchDecision::Matched,
        wit_types::MatchDecision::Ambiguous => MatchDecision::Ambiguous,
    };
    MatchResult {
        decision,
        matched_item: raw.matched_item,
        reason: raw.reason,
        parsed: from_wit_parsed(raw.parsed),
    }
}

fn from_wit_verdict(raw: wit_types::Verdict) -> Verdict {
    let action = match raw.action {
        wit_types::Action::Skip => VerdictAction::Skip,
        wit_types::Action::Grab => VerdictAction::Grab,
        wit_types::Action::Upgrade => VerdictAction::Upgrade,
        wit_types::Action::ManualReview => VerdictAction::ManualReview,
    };
    Verdict {
        action,
        reason: raw.reason,
    }
}

fn to_wit_response(r: &HttpResponse) -> wit_enrich::HttpResponse {
    wit_enrich::HttpResponse {
        id: r.id,
        status: r.status,
        body: r.body.clone(),
        error: r.error.map(|e| match e {
            FetchError::Timeout => wit_enrich::FetchError::Timeout,
            FetchError::Blocked => wit_enrich::FetchError::Blocked,
            FetchError::TooLarge => wit_enrich::FetchError::TooLarge,
            FetchError::Network => wit_enrich::FetchError::Network,
        }),
    }
}

fn from_wit_step(raw: wit_enrich::Step) -> EnrichStep {
    match raw {
        wit_enrich::Step::Need(n) => EnrichStep::Need(NeedMore {
            requests: n
                .requests
                .into_iter()
                .map(|r| HttpRequest {
                    id: r.id,
                    url: r.url,
                    headers: r.headers,
                    credential: r.credential,
                })
                .collect(),
            state: n.state,
        }),
        wit_enrich::Step::Done(props) => {
            EnrichStep::Done(props.into_iter().map(from_wit_prop).collect())
        }
        wit_enrich::Step::Failed(msg) => EnrichStep::Failed(msg),
    }
}
