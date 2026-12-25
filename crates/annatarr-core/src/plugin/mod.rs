//! Host-side plugin contract, manifest parsing, capability/grant intersection,
//! output validation, and the runtime-agnostic [`PluginRuntime`] trait.

pub mod discovery;
pub mod file_hashes;
pub mod lifecycle;
pub mod mkv_subtitles;
pub mod presentation;
pub mod sidecar;
pub mod wasmtime_runtime;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::PluginConfig;
use crate::secrets::SecretString;

/// Maximum length in bytes of any plugin-returned string.
pub const MAX_STRING_BYTES: usize = 64 * 1024;
/// Maximum number of elements in any plugin-returned list.
pub const MAX_LIST_LEN: usize = 256;
/// Maximum size in bytes of the opaque enrichment state blob.
pub const MAX_STATE_BYTES: usize = 256 * 1024;
/// Maximum number of headers per enrichment HTTP request.
pub const MAX_HEADERS_PER_REQ: usize = 32;
/// Maximum request body size in bytes for plugin POST requests.
pub const MAX_POST_BODY_BYTES: usize = 64 * 1024;

/// Typed property value exchanged across the WIT boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum PropValue {
    /// UTF-8 string value.
    Text(String),
    /// Signed 64-bit integer value.
    Int(i64),
    /// 64-bit floating-point value.
    Real(f64),
    /// Boolean flag value.
    Flag(bool),
    /// List of UTF-8 strings.
    Strings(Vec<String>),
}

/// Key/value property attached to a media item or parsed release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Property {
    /// Property key matching a field name declared in the schema.
    pub key: String,
    /// Typed property value.
    pub value: PropValue,
}

/// Schema field definition declared by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDef {
    /// Machine field identifier.
    pub name: String,
    /// Human-readable UI label.
    pub label: String,
    /// Field data kind (`text | int | real | flag | strings | date`).
    pub kind: String,
    /// Whether the field is required in forms/API creation.
    pub required: bool,
    /// Whether the field is searchable in UI/library views.
    pub searchable: bool,
    /// Optional UI section grouping hint.
    pub group: Option<String>,
    /// Optional UI widget hint (`text | select | date | textarea`).
    pub widget: Option<String>,
}

/// Quality label and numeric rank declared by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityDef {
    /// Opaque quality label (never interpreted by the host).
    pub label: String,
    /// Ordering rank used for UI sorting and comparison.
    pub rank: u32,
}

/// Complete schema exported by a plugin's `describe` function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MediaSchema {
    /// Opaque media type identifier (must match `plugin.toml`).
    pub media_type: String,
    /// Human-readable display name for UI navigation.
    pub display_name: String,
    /// Declared metadata fields.
    pub fields: Vec<FieldDef>,
    /// Ordered descendant keys supplied by the optional hierarchy export.
    #[serde(default)]
    pub hierarchy: Vec<String>,
    /// Validated UI hints, preference definitions and effective non-secret values.
    #[serde(default)]
    pub ui: presentation::Ui,
    #[serde(default)]
    pub settings: Vec<presentation::Setting>,
    #[serde(default)]
    pub values: presentation::Preferences,
    /// Ranked quality definitions.
    pub qualities: Vec<QualityDef>,
}

/// Library item passed into plugin `match_release`, `evaluate`, and `enrich_step`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaItem {
    /// Database primary key.
    pub id: u64,
    /// Item title.
    pub title: String,
    /// Monitoring flag.
    pub monitored: bool,
    /// Validated properties stored on this item.
    pub properties: Vec<Property>,
}

/// Feed/indexer release candidate passed to plugins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseEntry {
    /// Database primary key (`releases.id`).
    pub id: u64,
    /// Raw release title.
    pub title: String,
    /// Release download link (`.torrent`, `.nzb`, or `magnet:` URI).
    pub link: String,
    /// ISO 8601 published timestamp.
    pub published: String,
    /// Source indexer or feed name.
    pub indexer: String,
    /// Optional release size in bytes.
    pub size_bytes: Option<u64>,
}

/// Observed existing file info passed to `evaluate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    /// File path.
    pub path: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Optional quality label.
    pub quality: Option<String>,
}

/// Structured output from `parse_release`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedRelease {
    /// Parsed title without quality/group noise.
    pub media_title: String,
    /// Optional quality label (must exist in `schema.qualities`).
    pub quality: Option<String>,
    /// Optional release group tag.
    pub release_group: Option<String>,
    /// Domain-specific parsed properties.
    pub properties: Vec<Property>,
    /// Original raw release title.
    pub raw: String,
}

/// Decision returned by `match_release`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchDecision {
    /// Release did not match any monitored item.
    NoMatch,
    /// Release uniquely matched one monitored item.
    Matched,
    /// Release matched multiple candidates ambiguously.
    Ambiguous,
}

/// Result returned by `match_release`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchResult {
    /// Match decision.
    pub decision: MatchDecision,
    /// Matched `MediaItem.id` when `decision == MatchDecision::Matched`.
    pub matched_item: Option<u64>,
    /// Human-readable match explanation.
    pub reason: String,
    /// Parsed release details.
    pub parsed: ParsedRelease,
}

/// Action returned by `evaluate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerdictAction {
    /// Skip this release.
    Skip,
    /// Grab this release for an item with no acceptable existing file.
    Grab,
    /// Upgrade an existing file with this release.
    Upgrade,
    /// Flag for manual user review.
    ManualReview,
}

impl VerdictAction {
    /// Returns the canonical database/WIT string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Grab => "grab",
            Self::Upgrade => "upgrade",
            Self::ManualReview => "manual-review",
        }
    }

    /// Priority rank used when multiple plugins match the same release.
    pub fn priority(self) -> u8 {
        match self {
            Self::Upgrade => 3,
            Self::Grab => 2,
            Self::ManualReview => 1,
            Self::Skip => 0,
        }
    }
}

/// Evaluation verdict returned by `evaluate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// Recommended action.
    pub action: VerdictAction,
    /// Explanation string.
    pub reason: String,
}

/// Supported outbound HTTP methods for sandboxed plugin requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    /// HTTP GET (default).
    #[default]
    Get,
    /// HTTP POST with a bounded optional request body.
    Post,
}

/// Outbound HTTP request requested by a plugin during sans-IO enrichment or sidecar fetching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRequest {
    /// Caller-assigned correlation ID.
    pub id: u32,
    /// HTTP method (`GET` or `POST`).
    #[serde(default)]
    pub method: HttpMethod,
    /// Target HTTPS URL.
    pub url: String,
    /// Extra non-auth request headers.
    pub headers: Vec<(String, String)>,
    /// Optional request body (permitted only for `POST`).
    #[serde(default)]
    pub body: Option<Vec<u8>>,
    /// Optional host-managed credential name.
    pub credential: Option<String>,
    /// Additional host-managed credential names (e.g. multi-field login).
    #[serde(default)]
    pub extra_credentials: Vec<String>,
    /// Optional dynamic session bearer token returned by a prior login step.
    #[serde(default)]
    pub session_bearer: Option<String>,
    /// Optional dynamic cookie pairs returned by a prior Set-Cookie header.
    #[serde(default)]
    pub cookies: Vec<(String, String)>,
}

/// Error classification returned to a plugin in `HttpResponse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FetchError {
    /// Request timed out.
    Timeout,
    /// Request was blocked by allowlist, SSRF guard, or header policy.
    Blocked,
    /// Response exceeded `max_response_bytes`.
    TooLarge,
    /// Network or DNS error.
    Network,
}

/// Response passed back into `enrich_step`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpResponse {
    /// Correlation ID matching [`HttpRequest::id`].
    pub id: u32,
    /// HTTP status code (0 on transport/policy error).
    pub status: u16,
    /// Lowercased UTF-8 response headers (bounded).
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// Optional fetch error classification.
    pub error: Option<FetchError>,
}

/// Continuation payload emitted by `enrich_step`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedMore {
    /// Batch of HTTPS requests to execute.
    pub requests: Vec<HttpRequest>,
    /// Opaque state blob stored by the host and echoed back on the next step.
    pub state: Vec<u8>,
}

/// Step result from `enrich_step`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EnrichStep {
    /// Plugin needs outbound HTTP fetches executed.
    Need(NeedMore),
    /// Enrichment succeeded with the returned properties.
    Done(Vec<Property>),
    /// Enrichment failed with an error message.
    Failed(String),
}

/// Parsed `plugin.toml` manifest residing next to a `.wasm` file.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PluginManifest {
    /// Core plugin identity block.
    pub plugin: ManifestPluginInfo,
    /// Requested capabilities.
    #[serde(default)]
    pub capabilities: ManifestCapabilities,
    /// Declared credential names and attachment rules.
    #[serde(default)]
    pub credentials: BTreeMap<String, ManifestCredential>,
}

/// `[plugin]` section of `plugin.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestPluginInfo {
    /// Plugin name.
    pub name: String,
    /// Plugin semantic version.
    pub version: String,
    /// Expected WIT API version (`0.2`).
    pub api: String,
    /// Opaque media type label (must match `describe().media_type`).
    #[serde(default)]
    pub media_type: String,
    /// Short description.
    #[serde(default)]
    pub description: String,
    /// Optional plugin author.
    #[serde(default)]
    pub author: String,
}

/// `[capabilities]` section of `plugin.toml`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ManifestCapabilities {
    #[serde(default)]
    pub discover: Option<ManifestEnrichCap>,
    /// Optional `[capabilities.enrich]` block.
    #[serde(default)]
    pub enrich: Option<ManifestEnrichCap>,
    /// Optional `[capabilities.sidecar]` block for standalone sidecar plugins.
    #[serde(default)]
    pub sidecar: Option<ManifestEnrichCap>,
}

/// `[capabilities.enrich]` section of `plugin.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestEnrichCap {
    /// Requested outbound HTTPS hostnames.
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Maximum enrichment round-trips per item.
    #[serde(default = "default_max_rounds")]
    pub max_rounds: usize,
    /// Maximum HTTP requests per step.
    #[serde(default = "default_max_requests_per_step")]
    pub max_requests_per_step: usize,
    /// Maximum response size in bytes.
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: usize,
}

fn default_max_rounds() -> usize {
    4
}

fn default_max_requests_per_step() -> usize {
    5
}

fn default_max_response_bytes() -> usize {
    2_000_000
}

/// `[credentials.<name>]` section of `plugin.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestCredential {
    /// Attachment strategy: `bearer`, `query:<param>`, `header:<name>`,
    /// `json-field:<key>`, or `form-field:<key>`.
    pub attach: String,
}

/// Parsed credential attachment method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialAttachment {
    /// `Authorization: Bearer <secret>`
    Bearer,
    /// Append `?<param>=<secret>` to URL query string.
    QueryParam(String),
    /// Set custom header `<name>: <secret>`.
    Header(String),
    /// Inject `<key>: <secret>` into a JSON POST request body.
    JsonField(String),
    /// Append URL-encoded `<key>=<secret>` to a form POST request body.
    FormField(String),
}

/// Resolved credential held strictly by the host.
#[derive(Clone)]
pub struct EffectiveCredential {
    /// Attachment mode from `plugin.toml`.
    pub attach: CredentialAttachment,
    /// Host-held secret loaded from env var or file.
    pub secret: SecretString,
}

/// Intersected effective HTTP/enrichment policy for a plugin.
#[derive(Clone)]
pub struct EffectivePolicy {
    /// A virtual plugin origin resolved by the host to the operator's proxy.
    pub proxy_url: Option<url::Url>,
    /// Owning plugin name.
    pub plugin_name: String,
    /// Effective allowlisted hostnames (lowercased).
    pub allow_hosts: BTreeSet<String>,
    /// Maximum enrichment rounds.
    pub max_rounds: usize,
    /// Maximum requests per enrichment step.
    pub max_requests_per_step: usize,
    /// Maximum HTTP response body bytes.
    pub max_response_bytes: usize,
    /// Effective host-held credentials available to this plugin.
    pub credentials: BTreeMap<String, EffectiveCredential>,
}

impl Default for EffectivePolicy {
    fn default() -> Self {
        Self {
            proxy_url: None,
            plugin_name: String::new(),
            allow_hosts: BTreeSet::new(),
            max_rounds: 0,
            max_requests_per_step: 0,
            max_response_bytes: 0,
            credentials: BTreeMap::new(),
        }
    }
}

/// Runtime metadata for a loaded plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedPlugin {
    #[serde(skip)]
    pub(crate) generation: lifecycle::Generation,
    /// Plugin name.
    pub name: String,
    /// Plugin version from manifest.
    pub version: String,
    /// Optional plugin author from manifest.
    #[serde(default)]
    pub author: String,
    /// Path to `.wasm` binary.
    pub path: PathBuf,
    /// Validated schema returned by `describe()`.
    pub schema: MediaSchema,
    /// Effective allowlisted hosts.
    pub effective_hosts: Vec<String>,
    /// Effective credential names (never values).
    pub effective_credentials: Vec<String>,
    /// Whether enrichment requests are permitted.
    pub enrich_enabled: bool,
    /// Maximum rounds allowed.
    pub max_rounds: usize,
}

/// Role declared by a plugin, including the schema label for media plugins.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginType {
    /// Library media type.
    Media(String),
    /// Discovery feed provider.
    Discovery,
    /// Sidecar file provider.
    Sidecar,
    /// Missing or unreadable manifest.
    #[default]
    Unknown,
}

/// Live health status of a registered plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginStatus {
    /// Active media types accepted by a healthy sidecar. Empty means idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_media_types: Option<Vec<String>>,
    /// Role of the loaded plugin.
    #[serde(default)]
    pub plugin_type: PluginType,
    /// Plugin name.
    pub name: String,
    /// Optional plugin author from manifest.
    #[serde(default)]
    pub author: String,
    /// Media type label from schema.
    pub media_type: String,
    /// Display name from schema.
    pub display_name: String,
    /// Whether the plugin is currently enabled and healthy.
    pub enabled: bool,
    /// Whether the plugin was auto-disabled due to repeated errors/timeouts.
    pub disabled_due_to_errors: bool,
    /// Consecutive error counter.
    pub consecutive_failures: u32,
    /// Most recent error message if any.
    pub last_error: Option<String>,
    /// Effective allowlisted hosts.
    pub effective_hosts: Vec<String>,
    /// Effective credential names.
    pub effective_credentials: Vec<String>,
}

/// Runtime-agnostic plugin execution interface.
///
/// Wasmtime is the sole v1 implementation; a subprocess runtime for untrusted
/// third-party plugins can implement this trait later without changing callers.
#[async_trait]
pub trait PluginRuntime: Send + Sync {
    /// Subscribe to successful registry changes and automatic fault isolation.
    fn lifecycle_events(&self) -> tokio::sync::broadcast::Receiver<lifecycle::Event>;

    /// Maximum useful parallelism for independent operations in one batch.
    fn concurrency(&self) -> usize {
        1
    }

    fn discovery_sources(&self) -> Vec<discovery::Source> {
        vec![]
    }
    fn discovery_policy(&self, _name: &str) -> Option<EffectivePolicy> {
        None
    }
    async fn discover(
        &self,
        _name: &str,
        _feed: &str,
        _number: u32,
        _responses: Vec<HttpResponse>,
        _state: Vec<u8>,
    ) -> Result<discovery::DiscoveryStep> {
        bail!("unsupported discovery provider")
    }

    fn sidecar_providers(&self) -> Vec<sidecar::Provider> {
        vec![]
    }
    fn sidecar_policy(&self, _name: &str) -> Option<EffectivePolicy> {
        None
    }
    async fn fetch_sidecars(
        &self,
        _name: &str,
        _target: &sidecar::SidecarTarget,
        _responses: Vec<HttpResponse>,
        _state: Vec<u8>,
    ) -> Result<sidecar::SidecarStep> {
        bail!("unsupported sidecar provider")
    }

    /// Loads, validates, and caches a plugin from its `.wasm` and sibling `plugin.toml`.
    async fn load_plugin(
        &self,
        cfg: &PluginConfig,
        secrets: &BTreeMap<String, SecretString>,
    ) -> Result<LoadedPlugin>;

    /// Returns loaded metadata for any registered plugin, including discovery
    /// providers and error-disabled plugins.
    fn loaded_info(&self, name: &str) -> Option<LoadedPlugin> {
        self.get_loaded(name).map(|(loaded, _)| loaded)
    }

    /// Returns the cached validated [`MediaSchema`] for a loaded plugin.
    async fn describe(&self, plugin: &str) -> Result<MediaSchema>;

    /// Runs `parse_release` inside a fresh sandboxed Store.
    async fn parse_release(&self, plugin: &str, title: &str) -> Result<ParsedRelease>;

    /// Runs `match_release` inside a fresh sandboxed Store.
    async fn match_release(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        library: &[MediaItem],
    ) -> Result<MatchResult>;

    /// Runs `evaluate` inside a fresh sandboxed Store.
    async fn evaluate(
        &self,
        plugin: &str,
        release: &ReleaseEntry,
        parsed: &ParsedRelease,
        item: &MediaItem,
        existing: &[FileInfo],
    ) -> Result<Verdict>;

    /// Runs one `enrich_step` call inside a fresh sandboxed Store.
    async fn enrich_step(
        &self,
        plugin: &str,
        item: &MediaItem,
        state: Option<&[u8]>,
        responses: &[HttpResponse],
    ) -> Result<EnrichStep>;

    /// Eligible plugin names, display names and whether an external credential exists.
    fn tmdb_consumers(&self) -> Vec<(String, String, bool)>;
    /// Override credentials for plugins granted access to TMDB only.
    fn set_tmdb(&self, value: Option<EffectiveCredential>) -> Result<()>;

    /// Publish validated settings for subsequent sandbox calls.
    fn configure(&self, name: &str, values: &presentation::Preferences) -> Result<()>;

    /// Returns live status for all loaded plugins.
    fn plugin_statuses(&self) -> Vec<PluginStatus>;

    /// Looks up loaded plugin metadata and policy by name.
    fn get_loaded(&self, name: &str) -> Option<(LoadedPlugin, EffectivePolicy)>;

    /// Lists loaded plugins in config registration order.
    fn list_loaded(&self) -> Vec<LoadedPlugin>;

    /// Unloads a plugin from the runtime, returning `true` if it was present.
    fn unload_plugin(&self, _name: &str) -> bool {
        false
    }
}

impl PluginManifest {
    /// Loads and validates `plugin.toml` (or `<wasm_stem>.toml`) adjacent to `wasm_path`.
    pub fn load_for_wasm(wasm_path: &Path) -> Result<Self> {
        let sibling = wasm_path.with_file_name("plugin.toml");
        let manifest_path = if sibling.exists() {
            sibling
        } else if let Some(stem) = wasm_path.file_stem().and_then(|s| s.to_str()) {
            let named = wasm_path.with_file_name(format!("{stem}.toml"));
            if named.exists() { named } else { sibling }
        } else {
            sibling
        };
        let raw = std::fs::read_to_string(&manifest_path).with_context(|| {
            format!(
                "failed to read plugin manifest '{}'",
                manifest_path.display()
            )
        })?;
        let manifest: Self = toml::from_str(&raw).with_context(|| {
            format!(
                "failed to parse plugin manifest '{}'",
                manifest_path.display()
            )
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Validates manifest fields and credential attachment syntax.
    pub fn validate(&self) -> Result<()> {
        if self.plugin.name.trim().is_empty() {
            bail!("plugin manifest [plugin].name must not be empty");
        }
        if self.plugin.api != "0.2" {
            bail!(
                "plugin '{}' targets unsupported WIT API '{}'; expected '0.2'",
                self.plugin.name,
                self.plugin.api
            );
        }
        if self.capabilities.discover.is_some() {
            anyhow::ensure!(
                self.plugin.media_type.is_empty()
                    && self.capabilities.enrich.is_none()
                    && self.capabilities.sidecar.is_none()
                    && discovery::valid_key(&self.plugin.name),
                "discovery requires a standalone provider"
            );
        } else if self.capabilities.sidecar.is_some() {
            anyhow::ensure!(
                self.plugin.media_type.is_empty()
                    && self.capabilities.enrich.is_none()
                    && self.capabilities.discover.is_none()
                    && discovery::valid_key(&self.plugin.name),
                "sidecar requires a standalone provider"
            );
        } else if self.plugin.media_type.trim().is_empty() {
            bail!(
                "plugin '{}' manifest [plugin].media_type must not be empty",
                self.plugin.name
            );
        }
        for (name, cred) in &self.credentials {
            parse_credential_attachment(&cred.attach).with_context(|| {
                format!("plugin '{}' credential '{name}' invalid", self.plugin.name)
            })?;
        }
        Ok(())
    }
}

/// Parses a `plugin.toml` credential `attach` directive.
pub fn parse_credential_attachment(spec: &str) -> Result<CredentialAttachment> {
    if spec == "bearer" {
        return Ok(CredentialAttachment::Bearer);
    }
    if let Some(param) = spec.strip_prefix("query:") {
        if param.trim().is_empty() {
            bail!("query credential attachment requires parameter name after 'query:'");
        }
        return Ok(CredentialAttachment::QueryParam(param.trim().to_owned()));
    }
    if let Some(header) = spec.strip_prefix("header:") {
        if header.trim().is_empty() {
            bail!("header credential attachment requires header name after 'header:'");
        }
        return Ok(CredentialAttachment::Header(header.trim().to_owned()));
    }
    if let Some(key) = spec.strip_prefix("json-field:") {
        if key.trim().is_empty() {
            bail!("json-field credential attachment requires key name after 'json-field:'");
        }
        return Ok(CredentialAttachment::JsonField(key.trim().to_owned()));
    }
    if let Some(key) = spec.strip_prefix("form-field:") {
        if key.trim().is_empty() {
            bail!("form-field credential attachment requires key name after 'form-field:'");
        }
        return Ok(CredentialAttachment::FormField(key.trim().to_owned()));
    }
    bail!(
        "unsupported attach directive '{spec}'; expected 'bearer', 'query:<param>', 'header:<name>', 'json-field:<key>', or 'form-field:<key>'"
    )
}

impl EffectivePolicy {
    /// Computes the intersection of manifest capability requests and config grants.
    pub fn intersect(
        manifest: &PluginManifest,
        cfg: &PluginConfig,
        secrets: &BTreeMap<String, SecretString>,
    ) -> Result<Self> {
        let Some(enrich_cap) = manifest
            .capabilities
            .enrich
            .as_ref()
            .or(manifest.capabilities.discover.as_ref())
            .or(manifest.capabilities.sidecar.as_ref())
        else {
            return Ok(Self {
                plugin_name: cfg.name.clone(),
                ..Self::default()
            });
        };

        let granted_hosts: BTreeSet<String> = cfg
            .grants
            .http_hosts
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();

        let requested_hosts: BTreeSet<String> = enrich_cap
            .allow_hosts
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();

        let mut allow_hosts: BTreeSet<String> = requested_hosts
            .intersection(&granted_hosts)
            .cloned()
            .collect();

        allow_hosts.remove(crate::metadata::PROXY);
        let proxy_url = if requested_hosts.contains(crate::metadata::PROXY) {
            cfg.grants
                .proxy_url
                .as_deref()
                .map(crate::metadata::proxy_base)
                .transpose()?
        } else {
            None
        };
        if proxy_url.is_some() {
            allow_hosts.insert(crate::metadata::PROXY.into());
        }
        let mut effective_creds = BTreeMap::new();
        for (cred_name, manifest_cred) in &manifest.credentials {
            if cfg.grants.credentials.contains_key(cred_name)
                && let Some(secret) = secrets.get(cred_name)
            {
                let attach = parse_credential_attachment(&manifest_cred.attach)?;
                effective_creds.insert(
                    cred_name.clone(),
                    EffectiveCredential {
                        attach,
                        secret: secret.clone(),
                    },
                );
            }
        }

        let enrich_active = !allow_hosts.is_empty();
        Ok(Self {
            plugin_name: cfg.name.clone(),
            allow_hosts,
            proxy_url,
            max_rounds: if enrich_active {
                enrich_cap.max_rounds.clamp(1, 10)
            } else {
                0
            },
            max_requests_per_step: if enrich_active {
                enrich_cap.max_requests_per_step.clamp(1, 16)
            } else {
                0
            },
            max_response_bytes: enrich_cap.max_response_bytes.clamp(1024, 10_000_000),
            credentials: effective_creds,
        })
    }
}

/// Validates the schema returned by `describe()` against the plugin manifest.
pub fn validate_schema(schema: &MediaSchema, manifest: &PluginManifest) -> Result<()> {
    schema.validate_presentation()?;
    check_str_cap("schema.media_type", &schema.media_type)?;
    check_str_cap("schema.display_name", &schema.display_name)?;
    if schema.media_type.trim().is_empty() {
        bail!("plugin schema media_type must not be empty");
    }
    if schema.media_type != manifest.plugin.media_type {
        bail!(
            "plugin '{}' schema media_type '{}' does not match manifest media_type '{}'",
            manifest.plugin.name,
            schema.media_type,
            manifest.plugin.media_type
        );
    }
    if schema.display_name.trim().is_empty() {
        bail!("plugin schema display_name must not be empty");
    }
    if schema.fields.len() > MAX_LIST_LEN {
        bail!(
            "plugin schema defines {} fields (max {MAX_LIST_LEN})",
            schema.fields.len()
        );
    }
    if schema.qualities.len() > MAX_LIST_LEN {
        bail!(
            "plugin schema defines {} qualities (max {MAX_LIST_LEN})",
            schema.qualities.len()
        );
    }

    let mut levels = BTreeSet::new();
    if schema.hierarchy.len() > 16 {
        bail!("hierarchy exceeds 16 levels");
    }
    for key in &schema.hierarchy {
        if !levels.insert(key)
            || !schema.fields.iter().any(|field| {
                field.name == *key && matches!(field.kind.as_str(), "int" | "text" | "date")
            })
        {
            bail!("invalid or duplicate hierarchy field '{key}'");
        }
    }

    let mut seen_fields = BTreeSet::new();
    for field in &schema.fields {
        check_str_cap("field.name", &field.name)?;
        check_str_cap("field.label", &field.label)?;
        if field.name.trim().is_empty() || !seen_fields.insert(field.name.clone()) {
            bail!("invalid or duplicate schema field name '{}'", field.name);
        }
        if !matches!(
            field.kind.as_str(),
            "text" | "int" | "real" | "flag" | "strings" | "date"
        ) {
            bail!(
                "schema field '{}' has unsupported kind '{}'",
                field.name,
                field.kind
            );
        }
        if let Some(widget) = &field.widget
            && !matches!(widget.as_str(), "text" | "select" | "date" | "textarea")
        {
            bail!(
                "schema field '{}' has unsupported widget '{}'",
                field.name,
                widget
            );
        }
    }

    let mut seen_qualities = BTreeSet::new();
    for quality in &schema.qualities {
        check_str_cap("quality.label", &quality.label)?;
        if quality.label.trim().is_empty() || !seen_qualities.insert(quality.label.clone()) {
            bail!("invalid or duplicate quality label '{}'", quality.label);
        }
    }
    Ok(())
}

/// Validates `ParsedRelease` against size caps and declared schema qualities/fields.
///
/// Unknown property keys are dropped and logged via `tracing`.
pub fn validate_parsed_release(
    plugin_name: &str,
    schema: &MediaSchema,
    parsed: &mut ParsedRelease,
) -> Result<()> {
    check_str_cap("parsed.media_title", &parsed.media_title)?;
    check_str_cap("parsed.raw", &parsed.raw)?;
    if let Some(group) = &parsed.release_group {
        check_str_cap("parsed.release_group", group)?;
    }
    if let Some(q) = &parsed.quality {
        check_str_cap("parsed.quality", q)?;
        if !schema.qualities.iter().any(|def| &def.label == q) {
            bail!("plugin '{plugin_name}' returned undeclared quality '{q}' not present in schema");
        }
    }
    validate_and_filter_properties(plugin_name, schema, &mut parsed.properties)?;
    Ok(())
}

/// Validates `MatchResult` against schema, size caps, and the library IDs passed to the plugin.
pub fn validate_match_result(
    plugin_name: &str,
    schema: &MediaSchema,
    library: &[MediaItem],
    result: &mut MatchResult,
) -> Result<()> {
    check_str_cap("match.reason", &result.reason)?;
    validate_parsed_release(plugin_name, schema, &mut result.parsed)?;

    match result.decision {
        MatchDecision::Matched => {
            let Some(id) = result.matched_item else {
                bail!("plugin '{plugin_name}' returned decision=matched with matched_item=none");
            };
            if !library.iter().any(|item| item.id == id) {
                bail!(
                    "plugin '{plugin_name}' returned matched_item={id} which was not in the passed library"
                );
            }
        }
        MatchDecision::NoMatch | MatchDecision::Ambiguous => {
            if result.matched_item.is_some() {
                bail!("plugin '{plugin_name}' returned matched_item for non-matched decision");
            }
        }
    }
    Ok(())
}

/// Validates `Verdict` size bounds.
pub fn validate_verdict(verdict: &Verdict) -> Result<()> {
    check_str_cap("verdict.reason", &verdict.reason)
}

/// Validates `EnrichStep` bounds and filters output properties against the plugin schema.
pub fn validate_enrich_step(
    plugin_name: &str,
    schema: &MediaSchema,
    step: &mut EnrichStep,
) -> Result<()> {
    match step {
        EnrichStep::Done(props) => {
            validate_and_filter_properties(plugin_name, schema, props)?;
        }
        EnrichStep::Failed(msg) => {
            check_str_cap("enrich.failed", msg)?;
        }
        EnrichStep::Need(need) => validate_requests(plugin_name, need)?,
    }
    Ok(())
}

fn validate_requests(plugin_name: &str, need: &NeedMore) -> Result<()> {
    if need.state.len() > MAX_STATE_BYTES {
        bail!(
            "plugin '{plugin_name}' enrichment state ({} bytes) exceeds cap ({MAX_STATE_BYTES})",
            need.state.len()
        );
    }
    if need.requests.len() > MAX_LIST_LEN {
        bail!(
            "plugin '{plugin_name}' requested {} requests (max {MAX_LIST_LEN})",
            need.requests.len()
        );
    }
    for req in &need.requests {
        check_str_cap("enrich.request.url", &req.url)?;
        if let Some(cred) = &req.credential {
            check_str_cap("enrich.request.credential", cred)?;
        }
        if req.headers.len() > MAX_HEADERS_PER_REQ {
            bail!("plugin '{plugin_name}' request exceeded header cap ({MAX_HEADERS_PER_REQ})");
        }
        for (k, v) in &req.headers {
            check_str_cap("enrich.request.header.name", k)?;
            check_str_cap("enrich.request.header.value", v)?;
        }
    }
    Ok(())
}

/// Validates property lengths, drops undeclared keys (logging a warning), and checks value types.
pub fn validate_and_filter_properties(
    plugin_name: &str,
    schema: &MediaSchema,
    props: &mut Vec<Property>,
) -> Result<()> {
    if props.len() > MAX_LIST_LEN {
        bail!(
            "plugin '{plugin_name}' returned {} properties (max {MAX_LIST_LEN})",
            props.len()
        );
    }

    let mut kept = Vec::with_capacity(props.len());
    for prop in props.drain(..) {
        check_str_cap("property.key", &prop.key)?;
        match &prop.value {
            PropValue::Text(s) => check_str_cap("property.value", s)?,
            PropValue::Strings(list) => {
                if list.len() > MAX_LIST_LEN {
                    bail!(
                        "plugin '{plugin_name}' property '{}' list length ({}) exceeds max {MAX_LIST_LEN}",
                        prop.key,
                        list.len()
                    );
                }
                for item in list {
                    check_str_cap("property.value.item", item)?;
                }
            }
            PropValue::Int(_) | PropValue::Real(_) | PropValue::Flag(_) => {}
        }

        let Some(field) = schema.fields.iter().find(|f| f.name == prop.key) else {
            tracing::warn!(
                plugin = %plugin_name,
                key = %prop.key,
                "dropping undeclared property key from plugin output"
            );
            continue;
        };

        if !prop_matches_field_kind(&prop.value, &field.kind) {
            bail!(
                "plugin '{plugin_name}' property '{}' type does not match schema kind '{}'",
                prop.key,
                field.kind
            );
        }
        kept.push(prop);
    }

    *props = kept;
    Ok(())
}

/// Converts validated `Property` entries into a JSON object map for SQLite storage.
pub fn properties_to_json_value(props: &[Property]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for p in props {
        let val = match &p.value {
            PropValue::Text(s) => serde_json::Value::String(s.clone()),
            PropValue::Int(i) => serde_json::Value::Number((*i).into()),
            PropValue::Real(r) => serde_json::Number::from_f64(*r)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            PropValue::Flag(b) => serde_json::Value::Bool(*b),
            PropValue::Strings(list) => serde_json::Value::Array(
                list.iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
        };
        map.insert(p.key.clone(), val);
    }
    serde_json::Value::Object(map)
}

/// Converts a JSON object map from SQLite/API into typed [`Property`] entries using `schema`.
pub fn json_value_to_properties(
    schema: &MediaSchema,
    value: &serde_json::Value,
) -> Result<Vec<Property>> {
    let Some(map) = value.as_object() else {
        if value.is_null() {
            return Ok(Vec::new());
        }
        bail!("properties_json must be a JSON object");
    };

    let mut out = Vec::new();
    for (key, raw_val) in map {
        let Some(field) = schema.fields.iter().find(|f| &f.name == key) else {
            continue;
        };
        if raw_val.is_null() {
            continue;
        }
        let prop_val = match field.kind.as_str() {
            "text" | "date" => {
                let s = raw_val
                    .as_str()
                    .with_context(|| format!("property '{key}' must be a string"))?;
                PropValue::Text(s.to_owned())
            }
            "int" => {
                let n = raw_val
                    .as_i64()
                    .with_context(|| format!("property '{key}' must be an integer"))?;
                PropValue::Int(n)
            }
            "real" => {
                let n = raw_val
                    .as_f64()
                    .with_context(|| format!("property '{key}' must be a number"))?;
                PropValue::Real(n)
            }
            "flag" => {
                let b = raw_val
                    .as_bool()
                    .with_context(|| format!("property '{key}' must be a boolean"))?;
                PropValue::Flag(b)
            }
            "strings" => {
                let arr = raw_val
                    .as_array()
                    .with_context(|| format!("property '{key}' must be a string array"))?;
                let mut items = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item.as_str().with_context(|| {
                        format!("property '{key}' array elements must be strings")
                    })?;
                    items.push(s.to_owned());
                }
                PropValue::Strings(items)
            }
            other => bail!("unsupported schema field kind '{other}'"),
        };
        out.push(Property {
            key: key.clone(),
            value: prop_val,
        });
    }
    Ok(out)
}

/// Parses CLI `--prop key=value` pairs against a plugin schema into a validated JSON map.
pub fn parse_cli_properties(
    schema: &MediaSchema,
    pairs: &[(String, String)],
) -> Result<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for (key, raw) in pairs {
        let field = schema
            .fields
            .iter()
            .find(|f| &f.name == key)
            .with_context(|| {
                format!(
                    "unknown property '{key}' for media type '{}'",
                    schema.media_type
                )
            })?;
        let val = match field.kind.as_str() {
            "text" | "date" => serde_json::Value::String(raw.clone()),
            "int" => {
                let n: i64 = raw
                    .parse()
                    .with_context(|| format!("property '{key}' expects an integer, got '{raw}'"))?;
                serde_json::Value::Number(n.into())
            }
            "real" => {
                let f: f64 = raw
                    .parse()
                    .with_context(|| format!("property '{key}' expects a number, got '{raw}'"))?;
                let num = serde_json::Number::from_f64(f)
                    .with_context(|| format!("property '{key}' invalid float '{raw}'"))?;
                serde_json::Value::Number(num)
            }
            "flag" => {
                let b: bool = raw
                    .parse()
                    .with_context(|| format!("property '{key}' expects true/false, got '{raw}'"))?;
                serde_json::Value::Bool(b)
            }
            "strings" => {
                let arr: Vec<serde_json::Value> = raw
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| serde_json::Value::String(s.to_owned()))
                    .collect();
                serde_json::Value::Array(arr)
            }
            other => bail!("unsupported schema field kind '{other}'"),
        };
        map.insert(key.clone(), val);
    }

    // Verify all required fields are present when creating/validating an item.
    for field in &schema.fields {
        if field.required && !map.contains_key(&field.name) {
            bail!(
                "missing required property '{}' ({})",
                field.name,
                field.label
            );
        }
    }

    Ok(serde_json::Value::Object(map))
}

/// Validates a JSON object of properties (e.g. from the API or Web UI) against `schema`.
pub fn validate_item_properties_json(
    schema: &MediaSchema,
    value: &serde_json::Value,
    check_required: bool,
) -> Result<serde_json::Value> {
    let props = json_value_to_properties(schema, value)?;
    if check_required {
        for field in &schema.fields {
            if field.required && !props.iter().any(|p| p.key == field.name) {
                bail!(
                    "missing required property '{}' ({})",
                    field.name,
                    field.label
                );
            }
        }
    }
    Ok(properties_to_json_value(&props))
}

fn prop_matches_field_kind(value: &PropValue, kind: &str) -> bool {
    matches!(
        (value, kind),
        (PropValue::Text(_), "text" | "date")
            | (PropValue::Int(_), "int")
            | (PropValue::Real(_), "real")
            | (PropValue::Flag(_), "flag")
            | (PropValue::Strings(_), "strings")
    )
}

fn check_str_cap(label: &str, value: &str) -> Result<()> {
    if value.len() > MAX_STRING_BYTES {
        bail!(
            "{label} length ({} bytes) exceeds cap ({MAX_STRING_BYTES} bytes)",
            value.len()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_manifest_parses_optional_author() {
        let with_author: PluginManifest = toml::from_str(
            r#"[plugin]
name = "kino"
version = "0.1.0"
api = "0.2"
author = "A. R. R. Tolkien"
"#,
        )
        .unwrap();
        assert_eq!(with_author.plugin.author, "A. R. R. Tolkien");

        let without_author: PluginManifest = toml::from_str(
            r#"[plugin]
name = "kino"
version = "0.1.0"
api = "0.2"
"#,
        )
        .unwrap();
        assert_eq!(without_author.plugin.author, "");
    }
}
