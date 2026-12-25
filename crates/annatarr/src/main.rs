//! `annatarr` CLI and headless daemon entrypoint.

mod configuration;

use std::collections::BTreeMap;
use std::path::PathBuf;

use annatarr_core::api::{CreateMediaRequest, UnixApiClient};
use annatarr_core::config::Config;
use annatarr_core::daemon::{AppContext, run_daemon};
use annatarr_core::db::Database;
use annatarr_core::feeds::release_row_to_entry;
use annatarr_core::plugin::wasmtime_runtime::WasmtimeRuntime;
use annatarr_core::plugin::{
    MediaItem, PluginRuntime, json_value_to_properties, parse_cli_properties,
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "annatarr",
    version,
    about = "Plugin-driven media release monitor"
)]
struct Cli {
    /// Path to config.toml.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Create data directories, SQLite database, and default configuration.
    Init,
    /// Initialize, validate, inspect or migrate configuration.
    Config {
        #[command(subcommand)]
        cmd: configuration::ConfigCmd,
    },
    /// Run the headless annatarr daemon (feeds, watcher, clients, local API).
    Watch {
        /// Start the sibling annatarr-web executable on this address (requires ANNATARR_WEB_PASSWORD).
        #[arg(long)]
        web_bind: Option<std::net::SocketAddr>,
    },
    /// Feed management commands.
    Feeds {
        #[command(subcommand)]
        cmd: FeedsCmd,
    },
    /// Monitored media library commands.
    Media {
        #[command(subcommand)]
        cmd: MediaCmd,
    },
    /// Candidate release verdict commands.
    Candidates {
        #[command(subcommand)]
        cmd: CandidatesCmd,
    },
    /// Grab history commands.
    Grabs {
        #[command(subcommand)]
        cmd: GrabsCmd,
    },
    /// Indexer definition commands.
    Indexers {
        #[command(subcommand)]
        cmd: IndexersCmd,
    },
    /// Loaded plugin inspection and testing commands.
    Plugins {
        #[command(subcommand)]
        cmd: PluginsCmd,
    },
    /// API key management commands for REST authentication.
    ApiKeys {
        #[command(subcommand)]
        cmd: ApiKeysCmd,
    },
}

#[derive(Debug, Subcommand)]
enum ApiKeysCmd {
    /// Create a new named API key (plaintext secret is printed once).
    Create {
        /// Human-readable name for this key.
        #[arg(long)]
        name: String,
        /// Access scope: read or full.
        #[arg(long, default_value = "read")]
        scope: String,
    },
    /// List stored API keys (metadata only).
    List,
    /// Revoke an active API key by ID.
    Revoke {
        /// Numeric API key ID.
        #[arg(long)]
        id: i64,
    },
    /// Permanently delete an API key by ID.
    Delete {
        /// Numeric API key ID.
        #[arg(long)]
        id: i64,
    },
}

#[derive(Debug, Subcommand)]
enum FeedsCmd {
    /// Poll configured feeds and indexers once.
    Poll {
        /// Optional feed or indexer name.
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum MediaCmd {
    /// Add a monitored media item owned by a plugin.
    Add {
        /// Owning plugin name.
        #[arg(long)]
        plugin: String,
        /// Media title.
        #[arg(long)]
        title: String,
        /// Properties in key=value form.
        #[arg(long = "prop", value_parser = parse_key_val)]
        props: Vec<(String, String)>,
        /// Add item unmonitored.
        #[arg(long)]
        unmonitored: bool,
        /// Immediately run sans-IO enrichment after adding.
        #[arg(long)]
        enrich: bool,
    },
    /// List media items.
    List {
        /// Filter by plugin name.
        #[arg(long)]
        plugin: Option<String>,
    },
    /// Run sans-IO enrichment for a media item (or all items if --id omitted).
    Enrich {
        /// Optional media item ID.
        #[arg(long)]
        id: Option<i64>,
    },
    /// Fetch subtitle sidecars for a media item's library files.
    Subtitles {
        /// Media item ID.
        #[arg(long)]
        id: i64,
        /// Optional sidecar plugin name filter.
        #[arg(long)]
        plugin: Option<String>,
        /// Requested ISO language code(s); may be repeated.
        #[arg(long = "lang")]
        lang: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum CandidatesCmd {
    /// List candidate release evaluations (including dry-run would-grabs).
    List,
}

#[derive(Debug, Subcommand)]
enum GrabsCmd {
    /// List recorded grabs.
    List,
}

#[derive(Debug, Subcommand)]
enum IndexersCmd {
    /// List installed indexer definitions.
    List,
    /// Reload indexer definitions from definitions.dir.
    Reload,
    /// Verify and install a signed indexer catalog.
    Update {
        /// Read a signed file instead of fetching definitions.source.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Override the embedded config/indexer-source.toml repository config.
        #[arg(long)]
        source: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum PluginsCmd {
    /// Check the signed GitHub or local catalog against configured plugins.
    CheckUpdates {
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Install or update one signed package under a managed directory.
    Update {
        name: String,
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Install or update all eligible configured plugins from the signed catalog.
    UpdateAll {
        #[arg(long)]
        source: Option<PathBuf>,
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// List enabled plugins, schemas, and effective capabilities.
    List,
    /// Test a plugin standalone against a release title.
    Test {
        /// Plugin name from config (or path to .wasm file).
        #[arg(long)]
        name: String,
        /// Release title to parse and match.
        #[arg(long)]
        title: String,
    },
}

fn parse_key_val(s: &str) -> std::result::Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("invalid key=value property '{s}'"))?;
    Ok((k.trim().to_owned(), v.trim().to_owned()))
}

fn init_tracing(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut cli = Cli::parse();
    cli.config = cli
        .config
        .or_else(|| std::env::var_os("ANNATARR_CONFIG").map(PathBuf::from));

    if let Commands::Config { cmd } = &cli.command {
        return configuration::run(cmd, cli.config.as_deref());
    }
    let config = cli.config.unwrap_or_else(configuration::default_path);
    match &cli.command {
        Commands::Init => {
            init_tracing("info");
            cmd_init(&config).await
        }
        Commands::Watch { web_bind } => {
            let cfg = Config::from_file(&config)?;
            init_tracing(&cfg.app.log_level);
            let Some(bind) = web_bind else {
                return run_daemon(cfg, None).await;
            };
            let executable = std::env::current_exe()?.with_file_name("annatarr-web");
            let mut web = tokio::process::Command::new(executable)
                .arg("--bind")
                .arg(bind.to_string())
                .arg("--allow-non-loopback")
                .arg("--socket")
                .arg(&cfg.api.unix_socket)
                .kill_on_drop(true)
                .spawn()
                .context("starting annatarr-web")?;
            tokio::select! {
                result = run_daemon(cfg, None) => {
                    let _ = web.kill().await;
                    result
                }
                status = web.wait() => bail!("annatarr-web exited unexpectedly: {}", status?),
            }
        }
        Commands::Plugins {
            cmd: PluginsCmd::CheckUpdates { source },
        } => {
            let cfg = Config::from_file(&config)?;
            let registry = annatarr_registry::Registry::open(source.as_deref())?;
            let catalog = registry.catalog().await?;
            let mut conflicts = false;
            for pkg in &catalog {
                let status = match cfg.plugins.iter().find(|p| p.name == pkg.name) {
                    Some(plugin) => match pkg.status(&cfg.resolve_plugin_path(plugin)) {
                        Ok(status) => status.to_owned(),
                        Err(err) => {
                            conflicts = true;
                            err.to_string()
                        }
                    },
                    None => "not configured".to_owned(),
                };
                println!("{} {}  {status}", pkg.name, pkg.version);
            }
            anyhow::ensure!(!conflicts, "Plugin version or integrity conflicts");
            Ok(())
        }
        Commands::Plugins {
            cmd: PluginsCmd::Update { name, source, root },
        } => {
            let root = root.clone().unwrap_or_else(|| {
                Config::from_file(&config)
                    .map(|c| c.app.plugins_dir())
                    .unwrap_or_else(|_| PathBuf::from("./data/plugins"))
            });
            let registry = annatarr_registry::Registry::open(source.as_deref())?;
            let path = registry.install(name, &root).await?;
            let reloaded = match Config::from_file(&config) {
                Ok(cfg) => {
                    let client = UnixApiClient::new(&cfg.api.unix_socket);
                    if client.is_available().await {
                        match client.reload_plugin(name).await {
                            Ok(loaded) => {
                                println!(
                                    "Verified and hot-reloaded {name} {} in the running daemon ({}).",
                                    loaded.version,
                                    path.display()
                                );
                                true
                            }
                            Err(err) => {
                                println!(
                                    "Verified {name} at {} (daemon hot-reload failed: {err}).",
                                    path.display()
                                );
                                true
                            }
                        }
                    } else {
                        false
                    }
                }
                Err(_) => false,
            };
            if !reloaded {
                println!(
                    "Verified {name} at {}. Configure this path and restart the daemon to load it.",
                    path.display()
                );
            }
            Ok(())
        }
        Commands::Plugins {
            cmd: PluginsCmd::UpdateAll { source, root },
        } => {
            let cfg = Config::from_file(&config)?;
            let client = UnixApiClient::new(&cfg.api.unix_socket);
            if source.is_none() && client.is_available().await {
                let res = client.update_all_plugins().await?;
                if res.updated.is_empty() && res.failed.is_empty() {
                    println!("All configured plugins are up to date.");
                }
                for item in &res.updated {
                    println!(
                        "Verified and hot-reloaded {} {} ({}).",
                        item.name, item.version, item.installed_path
                    );
                }
                for err in &res.failed {
                    eprintln!("Failed to update {}: {}", err.name, err.error);
                }
                anyhow::ensure!(
                    res.failed.is_empty(),
                    "{} plugin(s) failed to update",
                    res.failed.len()
                );
                return Ok(());
            }
            let root = root.clone().unwrap_or_else(|| cfg.app.plugins_dir());
            let registry = annatarr_registry::Registry::open(source.as_deref())?;
            let catalog = registry.catalog().await?;
            let daemon_up = client.is_available().await;
            let mut updated = 0usize;
            let mut failed = 0usize;
            for pkg in &catalog {
                let Some(plugin) = cfg.plugins.iter().find(|p| p.name == pkg.name && p.enabled)
                else {
                    continue;
                };
                match pkg.status(&cfg.resolve_plugin_path(plugin)) {
                    Ok("update available" | "missing") => match registry.install(&pkg.name, &root).await {
                        Ok(path) => {
                            updated += 1;
                            if daemon_up {
                                match client.reload_plugin(&pkg.name).await {
                                    Ok(loaded) => println!(
                                        "Verified and hot-reloaded {} {} ({}).",
                                        pkg.name,
                                        loaded.version,
                                        path.display()
                                    ),
                                    Err(err) => println!(
                                        "Verified {} at {} (daemon hot-reload failed: {err}).",
                                        pkg.name,
                                        path.display()
                                    ),
                                }
                            } else {
                                println!(
                                    "Verified {} {} at {}. Configure this path and restart the daemon to load it.",
                                    pkg.name,
                                    pkg.version,
                                    path.display()
                                );
                            }
                        }
                        Err(err) => {
                            failed += 1;
                            eprintln!("Failed to update {}: {err}", pkg.name);
                        }
                    },
                    _ => {}
                }
            }
            if updated == 0 && failed == 0 {
                println!("All configured plugins are up to date.");
            }
            anyhow::ensure!(failed == 0, "{failed} plugin(s) failed to update");
            Ok(())
        }
        Commands::Plugins {
            cmd: PluginsCmd::Test { name, title },
        } => {
            init_tracing("warn");
            cmd_plugins_test(&config, name, title).await
        }
        other => {
            let cfg = Config::from_file(&config)?;
            init_tracing(&cfg.app.log_level);
            let client = UnixApiClient::new(&cfg.api.unix_socket);
            let use_daemon = client.is_available().await;
            dispatch_cli(cfg, client, use_daemon, other).await
        }
    }
}

async fn cmd_init(config_path: &std::path::Path) -> Result<()> {
    if !config_path.exists() {
        configuration::init(config_path)?;
    } else {
        println!("Config file already exists at {}", config_path.display());
    }

    let cfg = Config::from_file(config_path)?;
    std::fs::create_dir_all(&cfg.app.data_dir)?;
    std::fs::create_dir_all(&cfg.definitions.dir)?;
    let _db = Database::open(&cfg.app.database_path()).await?;
    println!(
        "Initialized database at {} and definitions dir at {}",
        cfg.app.database_path().display(),
        cfg.definitions.dir.display()
    );
    Ok(())
}

async fn cmd_plugins_test(config_path: &std::path::Path, name: &str, title: &str) -> Result<()> {
    let runtime = WasmtimeRuntime::new()?;
    let cfg = if config_path.exists() {
        Some(Config::from_file(config_path)?)
    } else {
        None
    };

    let plugin_cfg = if let Some(ref c) = cfg
        && let Some(found) = c.plugins.iter().find(|p| p.name == name)
    {
        let mut resolved = found.clone();
        resolved.path = c.resolve_plugin_path(found);
        resolved
    } else {
        let direct = PathBuf::from(name);
        if direct.exists() {
            let manifest = annatarr_core::plugin::PluginManifest::load_for_wasm(&direct)?;
            annatarr_core::config::PluginConfig {
                name: manifest.plugin.name,
                path: direct,
                enabled: true,
                settings: Default::default(),
                grants: Default::default(),
            }
        } else {
            bail!("plugin '{name}' not found in config and is not an existing .wasm path");
        }
    };

    let loaded = runtime.load_plugin(&plugin_cfg, &BTreeMap::new()).await?;
    let parsed = runtime.parse_release(&loaded.name, title).await?;

    // If a local SQLite DB already exists, also evaluate `match_release` against monitored items!
    let mut library_items = Vec::new();
    if let Some(ref c) = cfg
        && c.app.database_path().exists()
        && let Ok(db) = Database::open(&c.app.database_path()).await
        && let Ok(rows) = db
            .list_monitored_by_media_type(&loaded.schema.media_type)
            .await
    {
        for row in rows {
            let props_val: serde_json::Value = serde_json::from_str(&row.properties_json)
                .unwrap_or_else(|_| serde_json::json!({}));
            if let Ok(props) = json_value_to_properties(&loaded.schema, &props_val) {
                library_items.push(MediaItem {
                    id: row.id as u64,
                    title: row.title,
                    monitored: row.monitored != 0,
                    properties: props,
                });
            }
        }
    }

    let release = release_row_to_entry(&annatarr_core::db::ReleaseRow {
        id: 0,
        indexer: "cli-test".to_owned(),
        title: title.to_owned(),
        link: "https://example.invalid/test".to_owned(),
        published: annatarr_core::db::now_iso8601(),
        fetched_at: annatarr_core::db::now_iso8601(),
        raw_json: "{}".to_owned(),
    });
    let match_res = runtime
        .match_release(&loaded.name, &release, &library_items)
        .await?;

    println!("Plugin: {} ({})", loaded.name, loaded.schema.media_type);
    println!("Parsed:\n{}", serde_json::to_string_pretty(&parsed)?);
    println!(
        "Match Result:\n{}",
        serde_json::to_string_pretty(&match_res)?
    );
    Ok(())
}

async fn dispatch_cli(
    cfg: Config,
    client: UnixApiClient,
    use_daemon: bool,
    cmd: &Commands,
) -> Result<()> {
    match cmd {
        Commands::Feeds {
            cmd: FeedsCmd::Poll { name },
        } => {
            let res = if use_daemon {
                client.poll_feeds(name.clone()).await?
            } else {
                let ctx = AppContext::initialize(cfg).await?;
                ctx.api.poll_sources(name.as_deref()).await?
            };
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Media { cmd: media_cmd } => match media_cmd {
            MediaCmd::Add {
                plugin,
                title,
                props,
                unmonitored,
                enrich,
            } => {
                let row = if use_daemon {
                    let schemas = client.schemas().await?;
                    let loaded = schemas
                        .iter()
                        .find(|s| s.name == *plugin)
                        .with_context(|| format!("plugin '{plugin}' not loaded"))?;
                    let properties = parse_cli_properties(&loaded.schema, props)?;
                    client
                        .create_media(&CreateMediaRequest {
                            plugin_name: plugin.clone(),
                            title: title.clone(),
                            monitored: !unmonitored,
                            properties,
                            enrich: *enrich,
                        })
                        .await?
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    let (loaded, _) = ctx
                        .runtime
                        .get_loaded(plugin)
                        .with_context(|| format!("plugin '{plugin}' not loaded"))?;
                    let properties = parse_cli_properties(&loaded.schema, props)?;
                    ctx.api
                        .create_media(CreateMediaRequest {
                            plugin_name: plugin.clone(),
                            title: title.clone(),
                            monitored: !unmonitored,
                            properties,
                            enrich: *enrich,
                        })
                        .await?
                };
                println!("{}", serde_json::to_string_pretty(&row)?);
            }
            MediaCmd::List { plugin } => {
                let rows = if use_daemon {
                    client.list_media(plugin.as_deref()).await?
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    ctx.db.list_media_items(plugin.as_deref()).await?
                };
                println!("{}", serde_json::to_string_pretty(&rows)?);
            }
            MediaCmd::Subtitles { id, plugin, lang } => {
                if use_daemon {
                    let reports = client
                        .fetch_media_sidecars(*id, plugin.as_deref(), lang)
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    use annatarr_core::intent::{FetchSubtitles, Target};
                    let reports = ctx.api.intents().dispatch(FetchSubtitles {
                        target: Target::Media(*id),
                        plugin: plugin.as_deref(),
                        languages: lang,
                    })
                    .await?;
                    println!("{}", serde_json::to_string_pretty(&reports)?);
                }
            }
            MediaCmd::Enrich { id } => {
                if use_daemon {
                    if let Some(item_id) = id {
                        let row = client.enrich_media(*item_id).await?;
                        println!("{}", serde_json::to_string_pretty(&row)?);
                    } else {
                        let items = client.list_media(None).await?;
                        let mut out = Vec::new();
                        for item in items {
                            out.push(client.enrich_media(item.id).await?);
                        }
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    }
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    if let Some(item_id) = id {
                        let row = annatarr_core::enrich::run_enrichment(
                            &ctx.db,
                            ctx.runtime.as_ref(),
                            &ctx.fetcher,
                            *item_id,
                        )
                        .await?;
                        println!("{}", serde_json::to_string_pretty(&row)?);
                    } else {
                        let items = ctx.db.list_media_items(None).await?;
                        let mut out = Vec::new();
                        for item in items {
                            out.push(
                                annatarr_core::enrich::run_enrichment(
                                    &ctx.db,
                                    ctx.runtime.as_ref(),
                                    &ctx.fetcher,
                                    item.id,
                                )
                                .await?,
                            );
                        }
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    }
                }
            }
        },
        Commands::Candidates {
            cmd: CandidatesCmd::List,
        } => {
            let rows = if use_daemon {
                client.list_candidates().await?
            } else {
                let ctx = AppContext::initialize(cfg).await?;
                ctx.api.list_candidate_views().await?
            };
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        Commands::Grabs {
            cmd: GrabsCmd::List,
        } => {
            let rows = if use_daemon {
                client.list_grabs().await?
            } else {
                let ctx = AppContext::initialize(cfg).await?;
                ctx.api.list_grab_views().await?
            };
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        Commands::Indexers { cmd: idx_cmd } => match idx_cmd {
            IndexersCmd::List => {
                let rows = if use_daemon {
                    client.list_indexers().await?
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    ctx.api.list_definitions().await?
                };
                println!("{}", serde_json::to_string_pretty(&rows)?);
            }
            IndexersCmd::Reload => {
                let rows = if use_daemon {
                    client.reload_indexers().await?
                } else {
                    let ctx = AppContext::initialize(cfg).await?;
                    ctx.api.list_definitions().await?
                };
                println!("{}", serde_json::to_string_pretty(&rows)?);
            }
            IndexersCmd::Update { file, source } => {
                let revision = annatarr_core::indexers::update(
                    &cfg.definitions,
                    file.as_deref(),
                    source.as_deref(),
                )
                .await?;
                if use_daemon {
                    client
                        .reload_indexers()
                        .await
                        .context("catalog installed but daemon reload failed")?;
                }
                println!("Installed indexer catalog revision {revision}");
            }
        },
        Commands::Plugins {
            cmd: PluginsCmd::List,
        } => {
            if use_daemon {
                let schemas = client.schemas().await?;
                let statuses = client.plugins().await?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schemas": schemas,
                        "statuses": statuses,
                    }))?
                );
            } else {
                let ctx = AppContext::initialize(cfg).await?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schemas": ctx.runtime.list_loaded(),
                        "statuses": ctx.runtime.plugin_statuses(),
                    }))?
                );
            }
        }
        Commands::ApiKeys { cmd: key_cmd } => match key_cmd {
            ApiKeysCmd::Create { name, scope } => {
                let parsed_scope: annatarr_core::api::ApiKeyScope = scope.parse()?;
                let created = if use_daemon {
                    client
                        .create_api_key(&annatarr_core::api::CreateApiKeyRequest {
                            name: name.clone(),
                            scope: parsed_scope,
                        })
                        .await?
                } else {
                    std::fs::create_dir_all(&cfg.app.data_dir)?;
                    let db = Database::open(&cfg.app.database_path()).await?;
                    db.create_api_key(name, parsed_scope).await?
                };
                println!("{}", serde_json::to_string_pretty(&created)?);
                eprintln!(
                    "Save this API key secret now; it is hashed in SQLite and will not be shown again."
                );
            }
            ApiKeysCmd::List => {
                let keys = if use_daemon {
                    client.list_api_keys().await?
                } else {
                    std::fs::create_dir_all(&cfg.app.data_dir)?;
                    let db = Database::open(&cfg.app.database_path()).await?;
                    db.list_api_keys().await?
                };
                println!("{}", serde_json::to_string_pretty(&keys)?);
            }
            ApiKeysCmd::Revoke { id } => {
                let info = if use_daemon {
                    client.revoke_api_key(*id).await?
                } else {
                    std::fs::create_dir_all(&cfg.app.data_dir)?;
                    let db = Database::open(&cfg.app.database_path()).await?;
                    db.revoke_api_key(*id)
                        .await?
                        .with_context(|| format!("API key {id} not found"))?
                };
                println!("{}", serde_json::to_string_pretty(&info)?);
            }
            ApiKeysCmd::Delete { id } => {
                if use_daemon {
                    client.delete_api_key(*id).await?;
                } else {
                    std::fs::create_dir_all(&cfg.app.data_dir)?;
                    let db = Database::open(&cfg.app.database_path()).await?;
                    if !db.delete_api_key(*id).await? {
                        bail!("API key {id} not found");
                    }
                }
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({"deleted": true}))?);
            }
        },
        Commands::Config { .. }
        | Commands::Init
        | Commands::Watch { .. }
        | Commands::Plugins { .. } => {
            unreachable!()
        }
    }
    Ok(())
}
