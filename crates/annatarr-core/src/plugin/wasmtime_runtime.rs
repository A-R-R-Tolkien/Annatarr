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
use wasmtime::component::{Component, HasSelf, InstancePre, Linker, ResourceTable};
use wasmtime::{Config as WasmConfig, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use super::discovery::{self, wire};
use super::lifecycle::{Change, Event, Generation};
use super::sidecar;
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
    discovery_role: bool,
    feeds: Vec<wire::Feed>,
    sidecar: Option<sidecar::SidecarCapability>,
    loaded: Arc<LoadedPlugin>,
    policy: EffectivePolicy,
    tmdb_allowed: bool,
    external_tmdb: Option<super::EffectiveCredential>,
    pre: InstancePre<HostState>,
    consecutive_failures: u32,
    disabled_due_to_errors: bool,
    last_error: Option<String>,
}

/// Resolve against the same registry snapshot as the provider declaration.
/// Preserve declaration order even if several plugins own the same media type.
fn effective_media_types(
    cap: &sidecar::SidecarCapability,
    plugins: &BTreeMap<String, RegisteredPlugin>,
) -> Vec<String> {
    cap.media_types
        .iter()
        .filter(|ty| {
            plugins.values().any(|entry| {
                entry.is_media_plugin()
                    && !entry.disabled_due_to_errors
                    && entry.loaded.schema.media_type == **ty
            })
        })
        .cloned()
        .collect()
}

impl RegisteredPlugin {
    fn is_media_plugin(&self) -> bool {
        !self.discovery_role && self.sidecar.is_none()
    }
}

/// Wasmtime-backed [`PluginRuntime`].
pub struct WasmtimeRuntime {
    engine: Engine,
    slots: Arc<tokio::sync::Semaphore>,
    concurrency: usize,
    limits: SandboxLimits,
    events: tokio::sync::broadcast::Sender<Event>,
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
        Self::with_concurrency(
            limits,
            crate::config::WasmConfig::default().max_concurrent_calls,
        )
    }

    /// Creates a runtime with a single admission limit across all plugins.
    pub fn with_concurrency(limits: SandboxLimits, concurrency: usize) -> Result<Self> {
        anyhow::ensure!(
            (1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&concurrency),
            "invalid Wasm concurrency"
        );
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
            slots: Arc::new(tokio::sync::Semaphore::new(concurrency)),
            concurrency,
            limits,
            events: tokio::sync::broadcast::channel(128).0,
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

    fn notify(&self, plugin: &LoadedPlugin, change: Change) {
        let _ = self.events.send(Event {
            plugin: plugin.name.clone(),
            generation: plugin.generation.id,
            change,
        });
    }

    fn record_success(&self, plugin_name: &str, generation: u64) {
        if let Ok(mut map) = self.plugins.write()
            && let Some(entry) = map.get_mut(plugin_name)
            && entry.loaded.generation.id == generation
            && !entry.disabled_due_to_errors
        {
            entry.consecutive_failures = 0;
            entry.last_error = None;
        }
    }

    fn record_failure(&self, plugin_name: &str, generation: u64, err_msg: &str) {
        if let Ok(mut map) = self.plugins.write()
            && let Some(entry) = map.get_mut(plugin_name)
            && entry.loaded.generation.id == generation
            && !entry.disabled_due_to_errors
        {
            entry.consecutive_failures += 1;
            entry.last_error = Some(err_msg.to_owned());
            if entry.consecutive_failures >= self.limits.max_consecutive_failures
                && !entry.disabled_due_to_errors
            {
                entry.disabled_due_to_errors = true;
                entry.loaded.generation.retire();
                self.notify(&entry.loaded, Change::Faulted);
                tracing::error!(
                    plugin = %plugin_name,
                    failures = entry.consecutive_failures,
                    error = %err_msg,
                    "disabling plugin after repeated errors/timeouts"
                );
            } else if !entry.disabled_due_to_errors {
                tracing::warn!(
                    plugin = %plugin_name,
                    consecutive_failures = entry.consecutive_failures,
                    max_failures = self.limits.max_consecutive_failures,
                    error = %err_msg,
                    "recorded WASM plugin failure"
                );
            }
        }
    }

    fn snapshot_for_call(
        &self,
        plugin_name: &str,
    ) -> Result<(InstancePre<HostState>, Arc<LoadedPlugin>)> {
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
        Ok((entry.pre.clone(), Arc::clone(&entry.loaded)))
    }

    async fn run_sandboxed<T, F>(
        &self,
        plugin_name: &str,
        op_name: &str,
        f: F,
        validate: impl FnOnce(&MediaSchema, &mut T) -> Result<()> + Send,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store<HostState>, &bindings::MediaPlugin) -> Result<T> + Send + 'static,
    {
        self.run_component(
            plugin_name,
            op_name,
            move |store, raw| {
                let instance = bindings::MediaPlugin::new(&mut *store, raw)
                    .map_err(|e| wt("instantiate media plugin", e))?;
                f(store, &instance)
            },
            validate,
        )
        .await
    }

    async fn run_component<T, F>(
        &self,
        plugin_name: &str,
        op_name: &str,
        f: F,
        validate: impl FnOnce(&MediaSchema, &mut T) -> Result<()> + Send,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store<HostState>, &wasmtime::component::Instance) -> Result<T>
            + Send
            + 'static,
    {
        // Wait outside the guest deadline. The worker owns the permit so timeout
        // or cancellation cannot free capacity while Wasm is still running.
        let (pre, loaded) = self.snapshot_for_call(plugin_name)?;
        let generation = &loaded.generation;
        let permit = generation
            .run(async { Ok(self.slots.clone().acquire_owned().await?) })
            .await?;
        let worker_generation = generation.clone();
        let values = loaded.schema.values.clone();
        let mut store = self.build_store(plugin_name)?;
        let timeout = self.limits.call_timeout;
        let started = std::time::Instant::now();
        tracing::trace!(plugin = %plugin_name, op = %op_name, "invoking WASM plugin");

        let join_handle = tokio::task::spawn_blocking(move || -> Result<T> {
            let _permit = permit;
            worker_generation.check()?;
            let raw = pre
                .instantiate(&mut store)
                .map_err(|e| wt("instantiate component", e))?;
            if !values.is_empty() {
                let configure = raw
                    .get_typed_func::<(Vec<(String, String)>,), ()>(&mut store, "configure")
                    .map_err(|e| wt("invalid configure export", e))?;
                configure
                    .call(&mut store, (values.into_iter().collect(),))
                    .map_err(|e| wt("configure failed", e))?;
            }
            f(&mut store, &raw)
        });

        let outcome = tokio::select! {
            biased;
            _ = generation.cancelled() => bail!("plugin '{plugin_name}' retired during {op_name}"),
            outcome = tokio::time::timeout(timeout, join_handle) => outcome,
        };
        generation.check()?;
        let result = match outcome {
            Ok(Ok(inner)) => inner,
            Ok(Err(join_err)) => Err(anyhow::anyhow!(
                "plugin '{plugin_name}' {op_name} panicked: {join_err}"
            )),
            Err(_) => Err(anyhow::anyhow!(
                "plugin '{plugin_name}' {op_name} timed out after {:?}",
                timeout
            )),
        };

        // Count a call as successful only after output validation.
        let result = result.and_then(|mut output| {
            validate(&loaded.schema, &mut output)?;
            Ok(output)
        });
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(_) => {
                tracing::debug!(
                    plugin = %plugin_name,
                    op = %op_name,
                    elapsed_ms,
                    "WASM plugin call succeeded"
                );
                self.record_success(plugin_name, generation.id);
                generation.check()?;
            }
            Err(err) => {
                tracing::warn!(
                    plugin = %plugin_name,
                    op = %op_name,
                    elapsed_ms,
                    error = %err,
                    "WASM plugin call failed"
                );
                self.record_failure(plugin_name, generation.id, &err.to_string());
            }
        }

        result
    }
}

#[async_trait]
impl PluginRuntime for WasmtimeRuntime {
    fn lifecycle_events(&self) -> tokio::sync::broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn concurrency(&self) -> usize {
        self.concurrency
    }

    fn discovery_sources(&self) -> Vec<discovery::Source> {
        let Ok(map) = self.plugins.read() else {
            return vec![];
        };
        // Resolve against live media schemas, including changes from sandbox failures.
        let active: std::collections::BTreeSet<_> = map
            .values()
            .filter(|p| !p.disabled_due_to_errors && p.is_media_plugin())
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
        self.run_component(
            name,
            "discover",
            move |store, raw| {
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
            },
            |_, _| Ok(()),
        )
        .await
    }
    fn sidecar_providers(&self) -> Vec<sidecar::Provider> {
        let Ok(map) = self.plugins.read() else {
            return vec![];
        };
        let Ok(order) = self.order.read() else {
            return vec![];
        };
        order
            .iter()
            .filter_map(|name| map.get(name))
            .filter(|p| !p.disabled_due_to_errors)
            .filter_map(|p| {
                p.sidecar.as_ref().map(|cap| sidecar::Provider {
                    generation: p.loaded.generation.clone(),
                    effective_media_types: effective_media_types(cap, &map),
                    plugin: p.loaded.name.clone(),
                    capability: cap.clone(),
                })
            })
            .collect()
    }
    fn sidecar_policy(&self, name: &str) -> Option<EffectivePolicy> {
        let map = self.plugins.read().ok()?;
        let p = map.get(name)?;
        (!p.disabled_due_to_errors && p.sidecar.is_some()).then(|| p.policy.clone())
    }
    async fn fetch_sidecars(
        &self,
        name: &str,
        target: &sidecar::SidecarTarget,
        responses: Vec<HttpResponse>,
        state: Vec<u8>,
    ) -> Result<sidecar::SidecarStep> {
        use sidecar::wire::annatarr::plugin::enrich as s_enrich;
        let target = target.clone();
        self.run_component(
            name,
            "fetch_sidecars",
            move |store, raw| {
                let provider = sidecar::wire::SidecarPlugin::new(&mut *store, raw)
                    .map_err(|e| wt("sidecar exports", e))?;
                let responses = responses
                    .into_iter()
                    .map(|r| sidecar::wire::SidecarHttpResponse {
                        id: r.id,
                        status: r.status,
                        headers: r.headers,
                        body: r.body,
                        error: r.error.map(|e| match e {
                            FetchError::Timeout => s_enrich::FetchError::Timeout,
                            FetchError::Blocked => s_enrich::FetchError::Blocked,
                            FetchError::Network => s_enrich::FetchError::Network,
                            FetchError::TooLarge => s_enrich::FetchError::TooLarge,
                        }),
                    })
                    .collect::<Vec<_>>();
                provider
                    .call_fetch_sidecars(store, &target, &responses, &state)
                    .map_err(|e| wt("fetch-sidecars", e))
            },
            |_, step| {
                if let sidecar::SidecarStep::Done(files) = step {
                    sidecar::validate_files(files)?;
                }
                Ok(())
            },
        )
        .await
    }
    async fn load_plugin(
        &self,
        cfg: &PluginConfig,
        secrets: &BTreeMap<String, SecretString>,
    ) -> Result<LoadedPlugin> {
        tracing::debug!(plugin = %cfg.name, path = %cfg.path.display(), "loading WASM plugin");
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

        let pre = self
            .build_plugin_linker()?
            .instantiate_pre(&component)
            .map_err(|e| wt("link component", e))?;
        let permit = self.slots.clone().acquire_owned().await?;
        let mut store = self.build_store(&cfg.name)?;
        let prepared = pre.clone();
        let plugin_name = cfg.name.clone();

        let discovery_role = manifest.capabilities.discover.is_some();
        let sidecar_role = manifest.capabilities.sidecar.is_some();
        let allowed_hosts: Vec<String> = policy.allow_hosts.iter().cloned().collect();
        let (mut schema, feeds, sidecar_cap) = tokio::time::timeout(
            self.limits.call_timeout,
            tokio::task::spawn_blocking(
                move || -> Result<(MediaSchema, Vec<wire::Feed>, Option<sidecar::SidecarCapability>)> {
                    let _permit = permit;
                    let component_instance = prepared
                        .instantiate(&mut store)
                        .map_err(|e| wt("component instantiation failed", e))?;
                    if discovery_role {
                        let feeds = if component_instance
                            .get_func(&mut store, "list-feeds-for-hosts")
                            .is_some()
                        {
                            let provider = discovery::filtered_wire::FilteredDiscoveryPlugin::new(
                                &mut store,
                                &component_instance,
                            )
                            .map_err(|e| wt("invalid filtered discovery exports", e))?;
                            let feeds = provider
                                .call_list_feeds_for_hosts(&mut store, &allowed_hosts)
                                .map_err(|e| wt("list-feeds-for-hosts", e))?
                                .into_iter()
                                .map(|f| wire::Feed {
                                    id: f.id,
                                    title: f.title,
                                    media_type: f.media_type,
                                })
                                .collect::<Vec<_>>();
                            discovery::validate_feeds_allow_empty(&feeds)?;
                            feeds
                        } else {
                            let provider =
                                wire::DiscoveryPlugin::new(&mut store, &component_instance)
                                    .map_err(|e| wt("invalid discovery exports", e))?;
                            let feeds = provider
                                .call_list_feeds(&mut store)
                                .map_err(|e| wt("list-feeds", e))?;
                            discovery::validate_feeds(&feeds)?;
                            feeds
                        };
                        return Ok((
                            MediaSchema {
                                display_name: plugin_name,
                                ..Default::default()
                            },
                            feeds,
                            None,
                        ));
                    }
                    if sidecar_role {
                        let provider =
                            sidecar::wire::SidecarPlugin::new(&mut store, &component_instance)
                                .map_err(|e| wt("invalid sidecar exports", e))?;
                        let cap = provider
                            .call_describe_sidecar(&mut store)
                            .map_err(|e| wt("describe-sidecar", e))?;
                        sidecar::validate_capability(&cap)?;
                        let mut schema = MediaSchema {
                            display_name: cap.title.clone(),
                            ..Default::default()
                        };
                        if component_instance
                            .get_func(&mut store, "describe-settings")
                            .is_some()
                        {
                            let read = component_instance
                                .get_typed_func::<(), (String,)>(
                                    &mut store,
                                    "describe-settings",
                                )
                                .map_err(|e| wt("describe-settings", e))?;
                            let (doc,) = read
                                .call(&mut store, ())
                                .map_err(|e| wt("describe-settings", e))?;
                            anyhow::ensure!(doc.len() <= 65536, "describe-settings exceeds 64 KiB");
                            schema.settings = serde_json::from_str(&doc)
                                .context("invalid sidecar settings schema")?;
                        }
                        if !schema.settings.is_empty() {
                            component_instance
                                .get_typed_func::<(Vec<(String, String)>,), ()>(
                                    &mut store,
                                    "configure",
                                )
                                .map_err(|e| wt("missing or incompatible configure export", e))?;
                        }
                        return Ok((schema, vec![], Some(cap)));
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
                    Ok((schema, vec![], None))
                },
            ),
        )
        .await
        .with_context(|| format!("plugin '{}' describe() timed out", cfg.name))?
        .with_context(|| format!("plugin '{}' describe() panicked", cfg.name))??;

        if !discovery_role && !sidecar_role {
            validate_schema(&schema, &manifest)?;
        } else if sidecar_role {
            schema.validate_presentation()?;
        }
        schema.values = schema.preferences(&cfg.settings)?;

        let loaded = LoadedPlugin {
            generation: Generation::new(),
            name: cfg.name.clone(),
            version: manifest.plugin.version,
            author: manifest.plugin.author,
            path: cfg.path.clone(),
            schema,
            effective_hosts: policy.allow_hosts.iter().cloned().collect(),
            effective_credentials: policy.credentials.keys().cloned().collect(),
            enrich_enabled: !discovery_role && !sidecar_role && !policy.allow_hosts.is_empty(),
            max_rounds: policy.max_rounds,
        };

        {
            let mut map = self
                .plugins
                .write()
                .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
            let mut order = self
                .order
                .write()
                .map_err(|_| anyhow::anyhow!("plugin order lock poisoned"))?;
            let previous = map.insert(
                cfg.name.clone(),
                RegisteredPlugin {
                    discovery_role,
                    feeds,
                    sidecar: sidecar_cap,
                    loaded: Arc::new(loaded.clone()),
                    tmdb_allowed,
                    external_tmdb: policy.credentials.get("tmdb").cloned(),
                    policy,
                    pre,
                    consecutive_failures: 0,
                    disabled_due_to_errors: false,
                    last_error: None,
                },
            );
            if !order.contains(&cfg.name) {
                order.push(cfg.name.clone());
            }
            let change = if let Some(old) = previous {
                old.loaded.generation.retire();
                Change::Reloaded {
                    previous: old.loaded.generation.id,
                }
            } else {
                Change::Loaded
            };
            self.notify(&loaded, change);
        }

        tracing::info!(
            plugin = %loaded.name,
            version = %loaded.version,
            media_type = %loaded.schema.media_type,
            discovery = discovery_role,
            sidecar = sidecar_role,
            enrich_enabled = loaded.enrich_enabled,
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
        anyhow::ensure!(entry.is_media_plugin(), "not a media plugin");
        Ok(entry.loaded.schema.clone())
    }

    async fn parse_release(&self, plugin: &str, title: &str) -> Result<ParsedRelease> {
        let title_owned = title.to_owned();
        let pname = plugin.to_owned();

        self.run_sandboxed(
            plugin,
            "parse_release",
            move |store, instance| {
                let raw = instance
                    .call_parse_release(store, &title_owned)
                    .map_err(|e| wt(format!("plugin '{pname}' parse_release trapped"), e))?;
                Ok(from_wit_parsed(raw))
            },
            |schema, parsed| validate_parsed_release(plugin, schema, parsed),
        )
        .await
    }

    async fn match_release(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        library: &[MediaItem],
    ) -> Result<MatchResult> {
        let wit_rel = to_wit_release(release);
        let wit_lib: Vec<_> = library.iter().map(to_wit_item).collect();
        let pname = plugin.to_owned();

        self.run_sandboxed(
            plugin,
            "match_release",
            move |store, instance| {
                let raw = instance
                    .call_match_release(store, &wit_rel, &wit_lib)
                    .map_err(|e| wt(format!("plugin '{pname}' match_release trapped"), e))?;
                Ok(from_wit_match(raw))
            },
            |schema, matched| validate_match_result(plugin, schema, library, matched),
        )
        .await
    }

    async fn evaluate(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        parsed: &ParsedRelease,
        item: &MediaItem,
        existing: &[FileInfo],
    ) -> Result<Verdict> {
        let wit_rel = to_wit_release(release);
        let wit_parsed = to_wit_parsed(parsed);
        let wit_item = to_wit_item(item);
        let wit_files: Vec<_> = existing.iter().map(to_wit_file).collect();
        let pname = plugin.to_owned();

        self.run_sandboxed(
            plugin,
            "evaluate",
            move |store, instance| {
                let raw = instance
                    .call_evaluate(store, &wit_rel, &wit_parsed, &wit_item, &wit_files)
                    .map_err(|e| wt(format!("plugin '{pname}' evaluate trapped"), e))?;
                Ok(from_wit_verdict(raw))
            },
            |_, verdict| validate_verdict(verdict),
        )
        .await
    }

    async fn enrich_step(
        &self,
        plugin: &str,
        item: &MediaItem,
        state: Option<&[u8]>,
        responses: &[HttpResponse],
    ) -> Result<EnrichStep> {
        let wit_item = to_wit_item(item);
        let state_owned = state.map(|s| s.to_vec());
        let wit_resps: Vec<_> = responses.iter().map(to_wit_response).collect();
        let pname = plugin.to_owned();

        self.run_sandboxed(
            plugin,
            "enrich_step",
            move |store, instance| {
                let raw = instance
                    .annatarr_plugin_enrich()
                    .call_enrich_step(store, &wit_item, state_owned.as_deref(), &wit_resps)
                    .map_err(|e| wt(format!("plugin '{pname}' enrich_step trapped"), e))?;
                Ok(from_wit_step(raw))
            },
            |schema, step| validate_enrich_step(plugin, schema, step),
        )
        .await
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
            Arc::make_mut(&mut p.loaded).effective_credentials =
                p.policy.credentials.keys().cloned().collect();
        }
        Ok(())
    }

    fn configure(&self, name: &str, values: &super::presentation::Preferences) -> Result<()> {
        let mut map = self
            .plugins
            .write()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?;
        let entry = map.get_mut(name).context("unknown plugin")?;
        let schema = &mut Arc::make_mut(&mut entry.loaded).schema;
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
                effective_media_types: entry
                    .sidecar
                    .as_ref()
                    .filter(|_| !entry.disabled_due_to_errors)
                    .map(|cap| effective_media_types(cap, &map)),
                plugin_type: if entry.sidecar.is_some() {
                    super::PluginType::Sidecar
                } else if entry.is_media_plugin() {
                    super::PluginType::Media(entry.loaded.schema.media_type.clone())
                } else {
                    super::PluginType::Discovery
                },
                name: entry.loaded.name.clone(),
                author: entry.loaded.author.clone(),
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
        if entry.disabled_due_to_errors || !entry.is_media_plugin() {
            return None;
        }
        Some(((*entry.loaded).clone(), entry.policy.clone()))
    }

    fn loaded_info(&self, name: &str) -> Option<LoadedPlugin> {
        let map = self.plugins.read().ok()?;
        map.get(name).map(|entry| (*entry.loaded).clone())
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
            .filter(|entry| !entry.disabled_due_to_errors && entry.is_media_plugin())
            .map(|entry| (*entry.loaded).clone())
            .collect()
    }

    fn unload_plugin(&self, name: &str) -> bool {
        let Ok(mut map) = self.plugins.write() else {
            return false;
        };
        let Ok(mut order) = self.order.write() else {
            return false;
        };
        let Some(old) = map.remove(name) else {
            return false;
        };
        old.loaded.generation.retire();
        order.retain(|n| n != name);
        self.notify(&old.loaded, Change::Unloaded);
        true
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
                    method: crate::plugin::HttpMethod::Get,
                    url: r.url,
                    headers: r.headers,
                    body: None,
                    credential: r.credential,
                    extra_credentials: Vec::new(),
                    session_bearer: None,
                    cookies: Vec::new(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox_config() -> PluginConfig {
        PluginConfig {
            name: "sandbox-test-plugin".into(),
            path: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins/sandbox-test-plugin/sandbox_test_plugin.wasm"),
            enabled: true,
            settings: Default::default(),
            grants: Default::default(),
        }
    }

    #[tokio::test]
    async fn lifecycle_retires_only_committed_generations() -> Result<()> {
        let runtime = WasmtimeRuntime::new()?;
        let mut events = runtime.lifecycle_events();
        let cfg = sandbox_config();
        let first = runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
        assert_eq!(events.try_recv()?.change, Change::Loaded);
        let mut invalid = cfg.clone();
        invalid.path = "missing-plugin.wasm".into();
        assert!(
            runtime
                .load_plugin(&invalid, &BTreeMap::new())
                .await
                .is_err()
        );
        assert!(first.generation.active());
        assert!(events.try_recv().is_err());

        let next = runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
        assert_eq!(
            events.try_recv()?.change,
            Change::Reloaded {
                previous: first.generation.id
            }
        );
        assert!(!first.generation.active());
        assert_ne!(first.generation.id, next.generation.id);
        runtime.record_failure(&cfg.name, first.generation.id, "late failure");
        assert_eq!(runtime.plugin_statuses()[0].consecutive_failures, 0);
        for _ in 0..runtime.limits.max_consecutive_failures {
            runtime.record_failure(&cfg.name, next.generation.id, "test");
            runtime.record_success(&cfg.name, first.generation.id);
        }
        assert_eq!(events.try_recv()?.change, Change::Faulted);
        assert!(!next.generation.active());
        assert!(runtime.unload_plugin(&cfg.name));
        assert_eq!(events.try_recv()?.change, Change::Unloaded);
        Ok(())
    }

    #[tokio::test]
    async fn unload_cancels_running_and_queued_calls() -> Result<()> {
        let runtime = WasmtimeRuntime::with_concurrency(Default::default(), 1)?;
        let cfg = sandbox_config();
        runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let running = runtime.run_component(
            &cfg.name,
            "test",
            move |_, _| {
                let _ = started.send(());
                wait.recv_timeout(Duration::from_secs(10))?;
                Ok(())
            },
            |_, _| Ok(()),
        );
        tokio::pin!(running);
        tokio::select! {
            result = &mut running => panic!("early result: {result:?}"),
            result = ready => result?,
        }
        let queued = runtime.parse_release(&cfg.name, "Queued.Release");
        tokio::pin!(queued);
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert!(runtime.unload_plugin(&cfg.name));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), queued)
                .await?
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), running)
                .await?
                .is_err()
        );
        assert_eq!(runtime.slots.available_permits(), 0);
        finish.send(())?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_call_holds_slot_until_worker_exits() -> Result<()> {
        let runtime = WasmtimeRuntime::with_concurrency(Default::default(), 1)?;
        let cfg = sandbox_config();
        runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let call = runtime.run_component(
            &cfg.name,
            "test",
            move |_, _| {
                let _ = started.send(());
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            },
            |_, _| Ok(()),
        );
        tokio::select! {
            result = call => panic!("worker stopped early: {result:?}"),
            result = ready => result?,
        }
        // select! has dropped the caller, but spawn_blocking is still active.
        assert_eq!(runtime.slots.available_permits(), 0);
        finish.send(())?;
        runtime.parse_release(&cfg.name, "Clean.Release").await?;
        assert_eq!(runtime.slots.available_permits(), 1);
        Ok(())
    }
}
