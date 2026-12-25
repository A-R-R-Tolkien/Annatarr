//! Configuration structs, defaults, loading, and exhaustive validation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{AddrParseError, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

/// Validation error aggregating all detected configuration problems into one message.
#[derive(Debug, Clone)]
pub struct ConfigValidationError {
    /// List of individual validation failure descriptions.
    pub errors: Vec<String>,
}

impl fmt::Display for ConfigValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "configuration validation failed with {} error(s):",
            self.errors.len()
        )?;
        for err in &self.errors {
            writeln!(f, "  - {err}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigValidationError {}

/// Top-level `annatarr` configuration parsed from TOML.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    /// Preferred subtitle providers, followed by remaining providers in load order.
    #[serde(default)]
    pub subtitle_priority: Vec<String>,
    /// Runtime limits shared across plugins.
    #[serde(default)]
    pub wasm: WasmConfig,
    /// Completed download policy.
    #[serde(default, alias = "import")]
    pub imports: crate::importer::Imports,
    /// General application settings.
    #[serde(default)]
    pub app: AppConfig,
    /// Local API server settings.
    #[serde(default)]
    pub api: ApiConfig,
    /// Configured RSS/Atom feeds.
    #[serde(default)]
    pub feeds: Vec<FeedConfig>,
    /// Configured Torznab/Newznab indexers.
    #[serde(default)]
    pub indexers: Vec<IndexerConfig>,
    /// Watched local media library folders.
    #[serde(default)]
    pub library: Vec<LibraryConfig>,
    /// Runtime WASM plugins and capability grants.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// Download client integrations.
    #[serde(default)]
    pub clients: ClientsConfig,
    /// Indexer definition storage and update settings.
    #[serde(default)]
    pub definitions: DefinitionsConfig,
}

/// Non-secret operational settings editable live from the Web UI and stored in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeSettings {
    /// When `true`, candidates are evaluated without dispatching grabs to download clients.
    pub dry_run: bool,
    /// Maximum number of grabs dispatched per pipeline cycle.
    pub max_grabs_per_cycle: usize,
    /// Whether completed tracked downloads are imported into libraries.
    pub imports_enabled: bool,
    /// Default import transfer method (`auto`, `hardlink`, `move`, `copy`).
    pub imports_method: crate::importer::Method,
    /// Whether failed hardlinks/moves may fall back to copying.
    pub imports_fallback_to_copy: bool,
}

impl RuntimeSettings {
    /// Builds initial runtime settings from static configuration defaults.
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            dry_run: cfg.app.dry_run,
            max_grabs_per_cycle: cfg.app.max_grabs_per_cycle,
            imports_enabled: cfg.imports.enabled,
            imports_method: cfg.imports.method,
            imports_fallback_to_copy: cfg.imports.fallback_to_copy,
        }
    }
}

/// API view combining live runtime settings with read-only host policy status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSettingsView {
    /// Active operational settings.
    #[serde(flatten)]
    pub settings: RuntimeSettings,
    /// Whether `imports.download_root` is validly configured in `config.toml`.
    pub download_root_configured: bool,
    /// Configured `imports.download_root` path (read-only host policy).
    pub download_root: Option<String>,
}

/// Returns `true` when `path` is an absolute directory strictly below `/`.
pub fn valid_download_root(path: Option<&Path>) -> bool {
    path.is_some_and(|p| p.is_absolute() && p.parent().is_some())
}

/// Limits on simultaneous sandbox invocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WasmConfig {
    /// Number of calls allowed across all plugins, including timed-out workers.
    pub max_concurrent_calls: usize,
}

impl Default for WasmConfig {
    fn default() -> Self {
        Self {
            max_concurrent_calls: std::thread::available_parallelism()
                .map_or(1, |n| n.get().min(4)),
        }
    }
}

/// General daemon and policy settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Directory for SQLite database and runtime files.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// Default directory for managed plugin installs (defaults to `<data_dir>/plugins`).
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
    /// Tracing log level (`trace`, `debug`, `info`, `warn`, `error`).
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Safe default: when `true`, no grabs are sent to download clients.
    #[serde(default = "default_dry_run")]
    pub dry_run: bool,
    /// Maximum number of grabs dispatched per pipeline cycle.
    #[serde(default = "default_max_grabs_per_cycle")]
    pub max_grabs_per_cycle: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            plugins_dir: None,
            log_level: default_log_level(),
            dry_run: default_dry_run(),
            max_grabs_per_cycle: default_max_grabs_per_cycle(),
        }
    }
}

impl AppConfig {
    /// Returns the path to the SQLite database inside `data_dir`.
    pub fn database_path(&self) -> PathBuf {
        let current = self.data_dir.join("annatarr.db");
        let legacy = self.data_dir.join("mediamon.db");
        if !current.exists() && legacy.exists() {
            legacy
        } else {
            current
        }
    }

    /// Returns the effective managed plugin directory (`app.plugins_dir` or `<data_dir>/plugins`).
    pub fn plugins_dir(&self) -> PathBuf {
        self.plugins_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("plugins"))
    }
}

/// Local core API configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiConfig {
    /// Path to the local Unix domain socket.
    #[serde(default = "default_unix_socket")]
    pub unix_socket: PathBuf,
    /// Optional HTTP listener configuration (requires `api-http` feature).
    #[serde(default)]
    pub http: Option<ApiHttpConfig>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            unix_socket: default_unix_socket(),
            http: None,
        }
    }
}

/// Unvalidated socket address string parsed from configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NetAddress(pub String);

impl fmt::Display for NetAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl NetAddress {
    /// Validates and parses the address as an IPv4 or IPv6 socket address.
    pub fn validate(&self) -> Result<ValidAddress, AddrParseError> {
        match self.0.parse::<SocketAddr>()? {
            SocketAddr::V4(v4) => Ok(ValidAddress::Ipv4(v4)),
            SocketAddr::V6(v6) => Ok(ValidAddress::Ipv6(v6)),
        }
    }
}

/// A validated IPv4 or IPv6 socket address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidAddress {
    /// IPv4 socket address (`host:port`).
    Ipv4(SocketAddrV4),
    /// IPv6 socket address (`[host]:port`).
    Ipv6(SocketAddrV6),
}

impl ValidAddress {
    /// Returns `true` if the underlying IP address is a loopback address.
    pub fn is_loopback(&self) -> bool {
        match self {
            Self::Ipv4(addr) => addr.ip().is_loopback(),
            Self::Ipv6(addr) => addr.ip().is_loopback(),
        }
    }
}

impl From<ValidAddress> for SocketAddr {
    fn from(addr: ValidAddress) -> Self {
        match addr {
            ValidAddress::Ipv4(v4) => SocketAddr::V4(v4),
            ValidAddress::Ipv6(v6) => SocketAddr::V6(v6),
        }
    }
}

/// Optional HTTP API listener settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiHttpConfig {
    /// Local loopback socket address, e.g. `127.0.0.1:7878`.
    pub bind: NetAddress,
    /// Environment variable supplying the required bearer token.
    #[serde(default)]
    pub token_env: Option<String>,
    /// File path supplying the required bearer token.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// Forbidden inline token literal; rejected during validation.
    #[serde(default)]
    pub token: Option<String>,
}

/// Configuration for a single RSS/Atom feed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedConfig {
    /// Human-readable unique feed name.
    pub name: String,
    /// Feed URL (must use `https://`).
    pub url: String,
    /// Poll interval in seconds.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Optional plugin names bound to this feed (empty = all enabled plugins).
    #[serde(default)]
    pub plugins: Vec<String>,
}

/// Configuration for a Torznab/Newznab indexer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerConfig {
    /// Unique indexer name.
    pub name: String,
    /// Indexer base endpoint URL (must use `https://`).
    pub url: String,
    /// Indexer protocol kind: `torznab` or `newznab`.
    #[serde(default = "default_indexer_kind")]
    pub kind: String,
    /// Environment variable holding the indexer API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// File path holding the indexer API key.
    #[serde(default)]
    pub api_key_file: Option<PathBuf>,
    /// Forbidden inline API key literal; rejected during validation.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Poll interval in seconds.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Optional plugin names bound to this indexer (empty = all enabled plugins).
    #[serde(default)]
    pub plugins: Vec<String>,
}

/// Watched library directory bound to a plugin by name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryConfig {
    /// Local filesystem directory to observe read-only.
    pub path: PathBuf,
    /// Name of the plugin owning media in this library.
    pub plugin: String,
}

/// Configuration entry for one WASM plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginConfig {
    /// Unique plugin name (matches `plugin.toml`'s `[plugin].name`).
    pub name: String,
    /// Path to the `.wasm` component file.
    #[serde(default)]
    pub path: PathBuf,
    /// Whether the plugin is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Plugin-declared non-secret preferences.
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// User-approved capability grants intersected with the plugin manifest.
    #[serde(default)]
    pub grants: PluginGrantsConfig,
}

/// Capability grants assigned to a plugin in the application config.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PluginGrantsConfig {
    /// Operator-approved HTTPS base URL for the metadata proxy.
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// Allowed outbound HTTPS hostnames for sans-IO enrichment.
    #[serde(default)]
    pub http_hosts: Vec<String>,
    /// Named credential sources that the host may attach to requests.
    #[serde(default)]
    pub credentials: BTreeMap<String, CredentialGrantConfig>,
}

/// Source reference for a host-held plugin credential.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CredentialGrantConfig {
    /// Environment variable containing the credential value.
    #[serde(default)]
    pub secret_env: Option<String>,
    /// File path containing the credential value.
    #[serde(default)]
    pub secret_file: Option<PathBuf>,
    /// Forbidden inline credential literal; rejected during validation.
    #[serde(default)]
    pub secret: Option<String>,
}

/// Download client configurations.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientsConfig {
    /// Optional qBittorrent integration.
    #[serde(default)]
    pub qbittorrent: Option<QbittorrentConfig>,
    /// Optional SABnzbd integration.
    #[serde(default)]
    pub sabnzbd: Option<SabnzbdConfig>,
}

/// qBittorrent client configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QbittorrentConfig {
    /// Whether qBittorrent integration is active.
    #[serde(default)]
    pub enabled: bool,
    /// Base URL of qBittorrent WebUI API.
    pub url: String,
    /// qBittorrent username.
    #[serde(default)]
    pub username: String,
    /// Environment variable holding qBittorrent password.
    #[serde(default)]
    pub password_env: Option<String>,
    /// File path holding qBittorrent password.
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    /// Forbidden inline password literal; rejected during validation.
    #[serde(default)]
    pub password: Option<String>,
    /// Client polling interval in seconds.
    #[serde(default = "default_client_poll_interval_secs")]
    pub poll_interval_secs: u64,
}

/// SABnzbd client configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SabnzbdConfig {
    /// Whether SABnzbd integration is active.
    #[serde(default)]
    pub enabled: bool,
    /// Base URL of SABnzbd API.
    pub url: String,
    /// Optional category configured in SABnzbd.
    #[serde(default)]
    pub category: Option<String>,
    /// Environment variable holding SABnzbd API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// File path holding SABnzbd API key.
    #[serde(default)]
    pub api_key_file: Option<PathBuf>,
    /// Forbidden inline API key literal; rejected during validation.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Client polling interval in seconds.
    #[serde(default = "default_client_poll_interval_secs")]
    pub poll_interval_secs: u64,
}

/// Indexer definition storage and update settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefinitionsConfig {
    /// Directory containing runtime indexer definitions.
    #[serde(default = "default_definitions_dir")]
    pub dir: PathBuf,
    /// HTTPS URL of a signed indexer catalog.
    #[serde(default)]
    pub source: Option<String>,
    /// Environment variable containing the pinned public verification key.
    #[serde(default)]
    pub pinned_key_env: Option<String>,
    /// File path containing the pinned public verification key.
    #[serde(default)]
    pub pinned_key_file: Option<PathBuf>,
    /// Forbidden inline key literal; rejected during validation.
    #[serde(default)]
    pub pinned_key: Option<String>,
    /// Automatic application of pending updates (off by default).
    #[serde(default)]
    pub auto_update: bool,
}

impl Default for DefinitionsConfig {
    fn default() -> Self {
        Self {
            dir: default_definitions_dir(),
            source: None,
            pinned_key_env: None,
            pinned_key_file: None,
            pinned_key: None,
            auto_update: false,
        }
    }
}

impl Config {
    /// Loads and validates configuration from a TOML file on disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        tracing::debug!(path = %path.display(), format = "toml", "loading configuration");
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file '{}'", path.display()))?;
        let cfg = Self::from_toml_str(&raw)?;
        tracing::info!(
            path = %path.display(),
            plugins = cfg.plugins.len(),
            feeds = cfg.feeds.len(),
            indexers = cfg.indexers.len(),
            libraries = cfg.library.len(),
            dry_run = cfg.app.dry_run,
            "loaded configuration"
        );
        Ok(cfg)
    }

    /// Parses and validates configuration from a TOML string.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let mut table: toml::Table =
            toml::from_str(raw).context("failed to parse TOML configuration")?;
        crate::indexers::resolve(&mut table)?;
        let cfg: Self = table.try_into().context("failed to parse TOML configuration")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates all configuration sections and returns every problem in one error.
    pub fn validate(&self) -> std::result::Result<(), ConfigValidationError> {
        let mut errors = Vec::new();
        if self.imports.enabled && !valid_download_root(self.imports.download_root.as_deref()) {
            errors.push("imports.download_root must be an absolute directory below /".into());
        }

        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&self.wasm.max_concurrent_calls) {
            errors.push("wasm.max_concurrent_calls must be a positive semaphore capacity".into());
        }
        self.validate_app(&mut errors);
        self.validate_api(&mut errors);
        self.validate_plugins(&mut errors);
        self.validate_feeds(&mut errors);
        self.validate_indexers(&mut errors);
        self.validate_libraries(&mut errors);
        self.validate_clients(&mut errors);
        self.validate_definitions(&mut errors);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ConfigValidationError { errors })
        }
    }

    /// Resolves a plugin's `.wasm` path, falling back to `<plugins_dir>/<name>/<name_underscored>.wasm`
    /// when `plugin.path` is omitted or empty.
    pub fn resolve_plugin_path(&self, plugin: &PluginConfig) -> PathBuf {
        if !plugin.path.as_os_str().is_empty() {
            plugin.path.clone()
        } else {
            self.app
                .plugins_dir()
                .join(&plugin.name)
                .join(format!("{}.wasm", plugin.name.replace('-', "_")))
        }
    }

    fn validate_app(&self, errors: &mut Vec<String>) {
        if self.app.data_dir.as_os_str().is_empty() {
            errors.push("app.data_dir must not be empty".to_owned());
        }
        if let Some(dir) = &self.app.plugins_dir
            && dir.as_os_str().is_empty()
        {
            errors.push("app.plugins_dir must not be empty".to_owned());
        }
        let level = self.app.log_level.to_ascii_lowercase();
        if !matches!(
            level.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        ) {
            errors.push(format!(
                "app.log_level '{}' must be one of: trace, debug, info, warn, error",
                self.app.log_level
            ));
        }
        if self.app.max_grabs_per_cycle == 0 {
            errors.push("app.max_grabs_per_cycle must be greater than 0".to_owned());
        }
    }

    fn validate_api(&self, errors: &mut Vec<String>) {
        if self.api.unix_socket.as_os_str().is_empty() {
            errors.push("api.unix_socket must not be empty".to_owned());
        }
        if let Some(http) = &self.api.http {
            #[cfg(not(feature = "api-http"))]
            errors.push(
                "api.http is configured, but annatarr-core was built without the 'api-http' feature"
                    .to_owned(),
            );

            match http.bind.validate() {
                Ok(addr) => {
                    if !addr.is_loopback() {
                        errors.push(format!(
                            "api.http.bind '{}' must be a loopback address (e.g. 127.0.0.1:7878)",
                            http.bind
                        ));
                    }
                }
                Err(err) => {
                    errors.push(format!("api.http.bind '{}' is invalid: {err}", http.bind));
                }
            }
            validate_secret_ref(
                "api.http.token",
                http.token.as_deref(),
                http.token_env.as_deref(),
                http.token_file.as_deref(),
                false,
                errors,
            );
        }
    }

    fn validate_plugins(&self, errors: &mut Vec<String>) {
        let mut preferred = BTreeSet::new();
        for name in &self.subtitle_priority {
            if name.trim().is_empty()
                || name != name.trim()
                || name == "embedded"
                || !preferred.insert(name)
            {
                errors.push(format!(
                    "invalid or duplicate subtitle_priority entry '{name}'"
                ));
            }
        }
        let mut names = BTreeSet::new();
        for (idx, plugin) in self.plugins.iter().enumerate() {
            let label = format!("plugins[{idx}]");
            if plugin.name.trim().is_empty() {
                errors.push(format!("{label}.name must not be empty"));
            } else if !names.insert(plugin.name.clone()) {
                errors.push(format!("duplicate plugin name '{}'", plugin.name));
            }
            if !plugin.enabled {
                continue;
            }
            if let Some(raw) = &plugin.grants.proxy_url
                && crate::metadata::proxy_base(raw).is_err()
            {
                errors.push(format!("{label}.grants.proxy_url requires an HTTPS base URL without credentials, query or fragment"));
            }
            for host in &plugin.grants.http_hosts {
                if !is_valid_hostname(host) {
                    errors.push(format!(
                        "plugins['{}'].grants.http_hosts entry '{}' must be a bare hostname (no scheme or path)",
                        plugin.name, host
                    ));
                }
            }
            for (cred_name, grant) in &plugin.grants.credentials {
                let cred_label =
                    format!("plugins['{}'].grants.credentials.{cred_name}", plugin.name);
                validate_secret_ref(
                    &cred_label,
                    grant.secret.as_deref(),
                    grant.secret_env.as_deref(),
                    grant.secret_file.as_deref(),
                    true,
                    errors,
                );
            }
        }
    }

    fn validate_feeds(&self, errors: &mut Vec<String>) {
        let mut seen = BTreeSet::new();
        for (idx, feed) in self.feeds.iter().enumerate() {
            let label = format!("feeds[{idx}]");
            if feed.name.trim().is_empty() {
                errors.push(format!("{label}.name must not be empty"));
            } else if !seen.insert(feed.name.clone()) {
                errors.push(format!("duplicate feed name '{}'", feed.name));
            }
            validate_https_url(&format!("{label}.url"), &feed.url, errors);
            if feed.poll_interval_secs == 0 {
                errors.push(format!("{label}.poll_interval_secs must be greater than 0"));
            }
            for p in &feed.plugins {
                if p.trim().is_empty() {
                    errors.push(format!("{label}.plugins must not contain empty names"));
                }
            }
        }
    }

    fn validate_indexers(&self, errors: &mut Vec<String>) {
        let mut seen = BTreeSet::new();
        for (idx, indexer) in self.indexers.iter().enumerate() {
            let label = format!("indexers[{idx}]");
            if indexer.name.trim().is_empty() {
                errors.push(format!("{label}.name must not be empty"));
            } else if !seen.insert(indexer.name.clone()) {
                errors.push(format!("duplicate indexer name '{}'", indexer.name));
            }
            validate_https_url(&format!("{label}.url"), &indexer.url, errors);
            if !matches!(indexer.kind.as_str(), "torznab" | "newznab") {
                errors.push(format!(
                    "{label}.kind '{}' must be 'torznab' or 'newznab'",
                    indexer.kind
                ));
            }
            if indexer.poll_interval_secs == 0 {
                errors.push(format!("{label}.poll_interval_secs must be greater than 0"));
            }
            validate_secret_ref(
                &format!("{label}.api_key"),
                indexer.api_key.as_deref(),
                indexer.api_key_env.as_deref(),
                indexer.api_key_file.as_deref(),
                false,
                errors,
            );
            for p in &indexer.plugins {
                if p.trim().is_empty() {
                    errors.push(format!("{label}.plugins must not contain empty names"));
                }
            }
        }
    }

    fn validate_libraries(&self, errors: &mut Vec<String>) {
        for (idx, lib) in self.library.iter().enumerate() {
            let label = format!("library[{idx}]");
            if lib.path.as_os_str().is_empty() {
                errors.push(format!("{label}.path must not be empty"));
            }
            if lib.plugin.trim().is_empty() {
                errors.push(format!("{label}.plugin must not be empty"));
            }
        }
    }

    fn validate_clients(&self, errors: &mut Vec<String>) {
        if let Some(qbit) = &self.clients.qbittorrent {
            validate_secret_ref(
                "clients.qbittorrent.password",
                qbit.password.as_deref(),
                qbit.password_env.as_deref(),
                qbit.password_file.as_deref(),
                qbit.enabled,
                errors,
            );
            if qbit.enabled {
                validate_http_or_https_url("clients.qbittorrent.url", &qbit.url, errors);
                if qbit.username.trim().is_empty() {
                    errors.push(
                        "clients.qbittorrent.username must not be empty when enabled".to_owned(),
                    );
                }
                if qbit.poll_interval_secs == 0 {
                    errors.push(
                        "clients.qbittorrent.poll_interval_secs must be greater than 0".to_owned(),
                    );
                }
            }
        }

        if let Some(sab) = &self.clients.sabnzbd {
            validate_secret_ref(
                "clients.sabnzbd.api_key",
                sab.api_key.as_deref(),
                sab.api_key_env.as_deref(),
                sab.api_key_file.as_deref(),
                sab.enabled,
                errors,
            );
            if sab.enabled {
                validate_http_or_https_url("clients.sabnzbd.url", &sab.url, errors);
                if sab.poll_interval_secs == 0 {
                    errors.push(
                        "clients.sabnzbd.poll_interval_secs must be greater than 0".to_owned(),
                    );
                }
            }
        }
    }

    fn validate_definitions(&self, errors: &mut Vec<String>) {
        if self.definitions.dir.as_os_str().is_empty() {
            errors.push("definitions.dir must not be empty".to_owned());
        }
        if self.definitions.auto_update && self.definitions.source.is_none() {
            errors.push("definitions.auto_update requires definitions.source".into());
        }
        if let Some(source) = &self.definitions.source {
            validate_https_url("definitions.source", source, errors);
        }
        validate_secret_ref(
            "definitions.pinned_key",
            self.definitions.pinned_key.as_deref(),
            self.definitions.pinned_key_env.as_deref(),
            self.definitions.pinned_key_file.as_deref(),
            self.definitions.source.is_some(),
            errors,
        );
    }
}

fn validate_secret_ref(
    field_prefix: &str,
    inline_literal: Option<&str>,
    env_var: Option<&str>,
    file_path: Option<&Path>,
    required: bool,
    errors: &mut Vec<String>,
) {
    if inline_literal.is_some() {
        errors.push(format!(
            "inline secret '{field_prefix}' is forbidden; use '{field_prefix}_env' or '{field_prefix}_file' instead"
        ));
    }
    if let Some(var) = env_var
        && var.trim().is_empty()
    {
        errors.push(format!("{field_prefix}_env must not be empty"));
    }
    if let Some(path) = file_path
        && path.as_os_str().is_empty()
    {
        errors.push(format!("{field_prefix}_file must not be empty"));
    }
    if required && env_var.is_none() && file_path.is_none() {
        errors.push(format!(
            "missing credential for '{field_prefix}': set '{field_prefix}_env' or '{field_prefix}_file'"
        ));
    }
}

fn validate_https_url(field: &str, raw: &str, errors: &mut Vec<String>) {
    match Url::parse(raw) {
        Ok(url) => {
            if url.scheme() != "https" {
                errors.push(format!("{field} '{raw}' must use the https scheme"));
            }
            if url.host_str().is_none() {
                errors.push(format!("{field} '{raw}' must include a host"));
            }
        }
        Err(err) => errors.push(format!("{field} '{raw}' is not a valid URL: {err}")),
    }
}

fn validate_http_or_https_url(field: &str, raw: &str, errors: &mut Vec<String>) {
    match Url::parse(raw) {
        Ok(url) => {
            if !matches!(url.scheme(), "http" | "https") {
                errors.push(format!("{field} '{raw}' must use http or https"));
            }
            if url.host_str().is_none() {
                errors.push(format!("{field} '{raw}' must include a host"));
            }
        }
        Err(err) => errors.push(format!("{field} '{raw}' is not a valid URL: {err}")),
    }
}

fn is_valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && !host.contains("://")
        && !host.contains('/')
        && !host.contains(char::is_whitespace)
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("./data")
}

fn default_log_level() -> String {
    "info".to_owned()
}

fn default_dry_run() -> bool {
    true
}

fn default_max_grabs_per_cycle() -> usize {
    5
}

fn default_unix_socket() -> PathBuf {
    PathBuf::from("./data/annatarr.sock")
}

fn default_poll_interval_secs() -> u64 {
    900
}

fn default_client_poll_interval_secs() -> u64 {
    30
}

fn default_indexer_kind() -> String {
    "torznab".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_definitions_dir() -> PathBuf {
    PathBuf::from("./data/indexers")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_uses_safe_dry_run() {
        let cfg = Config::default();
        assert!(cfg.app.dry_run);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn subtitle_priority_allows_inactive_plugins_but_rejects_ambiguous_names() {
        let cfg = Config::from_toml_str(r#"subtitle_priority = ["local", "babel"]"#).unwrap();
        assert_eq!(cfg.subtitle_priority, ["local", "babel"]);
        for names in [r#""babel", "babel""#, r#""embedded""#, r#"" ""#] {
            assert!(Config::from_toml_str(&format!("subtitle_priority = [{names}]")).is_err());
        }
    }

    #[test]
    fn example_config_parses_and_validates() {
        let example = include_str!("../../../config.example.toml");
        let cfg = Config::from_toml_str(example).expect("example config must validate");
        assert!(cfg.app.dry_run);
        assert_eq!(cfg.plugins.len(), 3);
        assert_eq!(cfg.feeds.len(), 0);
        assert_eq!(cfg.indexers.len(), 0);
        assert_eq!(cfg.library.len(), 0);
        assert!(cfg.clients.qbittorrent.is_none());
        assert!(cfg.clients.sabnzbd.is_none());
        assert!(valid_download_root(cfg.imports.download_root.as_deref()));
    }

    #[test]
    fn validation_collects_multiple_errors_including_inline_secrets() {
        let bad = r#"
[app]
data_dir = ""
log_level = "verbose"
max_grabs_per_cycle = 0

[[feeds]]
name = "insecure"
url = "http://example.com/rss"
poll_interval_secs = 0
plugins = ["missing-plugin"]

[[library]]
path = "/media/shows"
plugin = "missing-plugin"

[clients.qbittorrent]
enabled = true
url = "ftp://localhost:8080"
username = ""
password = "literal-password"
"#;
        let err = Config::from_toml_str(bad).expect_err("bad config must fail");
        let msg = err.to_string();
        assert!(msg.contains("app.data_dir"));
        assert!(msg.contains("app.log_level"));
        assert!(msg.contains("app.max_grabs_per_cycle"));
        assert!(msg.contains("must use the https scheme"));

        assert!(msg.contains("inline secret 'clients.qbittorrent.password' is forbidden"));
    }

    #[test]
    fn net_address_validates_ipv4_ipv6_loopback_and_rejects_invalid() {
        let v4 = NetAddress("127.0.0.1:7878".to_owned())
            .validate()
            .expect("IPv4 loopback socket address must be valid");
        assert!(matches!(v4, ValidAddress::Ipv4(_)));
        assert!(v4.is_loopback());

        let v6 = NetAddress("[::1]:7878".to_owned())
            .validate()
            .expect("IPv6 loopback socket address must be valid");
        assert!(matches!(v6, ValidAddress::Ipv6(_)));
        assert!(v6.is_loopback());

        let non_loopback = NetAddress("0.0.0.0:7878".to_owned())
            .validate()
            .expect("non-loopback IPv4 socket address must parse");
        assert!(matches!(non_loopback, ValidAddress::Ipv4(_)));
        assert!(!non_loopback.is_loopback());

        assert!(NetAddress("127.0.0.1".to_owned()).validate().is_err());
        assert!(NetAddress("not-an-address".to_owned()).validate().is_err());
    }

    #[test]
    fn plugins_dir_default_override_and_optional_path() {
        let cfg = Config::from_toml_str(
            r#"
[app]
data_dir = "./my-data"

[[plugins]]
name = "kino"
enabled = true

[[plugins]]
name = "custom-plugin"
path = "./dev/custom.wasm"
enabled = true
"#,
        )
        .expect("omitted plugin path must be valid");
        assert_eq!(cfg.app.plugins_dir(), PathBuf::from("./my-data/plugins"));
        assert_eq!(
            cfg.resolve_plugin_path(&cfg.plugins[0]),
            PathBuf::from("./my-data/plugins/kino/kino.wasm")
        );
        assert_eq!(
            cfg.resolve_plugin_path(&cfg.plugins[1]),
            PathBuf::from("./dev/custom.wasm")
        );

        let override_cfg = Config::from_toml_str(
            r#"
[app]
data_dir = "./my-data"
plugins_dir = "/opt/annatarr/plugins"

[[plugins]]
name = "saga"
enabled = true
"#,
        )
        .expect("explicit plugins_dir must be valid");
        assert_eq!(
            override_cfg.app.plugins_dir(),
            PathBuf::from("/opt/annatarr/plugins")
        );
        assert_eq!(
            override_cfg.resolve_plugin_path(&override_cfg.plugins[0]),
            PathBuf::from("/opt/annatarr/plugins/saga/saga.wasm")
        );

        let err = Config::from_toml_str(
            r#"
[app]
plugins_dir = ""
"#,
        )
        .expect_err("empty plugins_dir must fail validation");
        assert!(err.to_string().contains("app.plugins_dir"));
    }
}
