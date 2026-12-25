//! Optional `annatarr-web` binary serving the schema-driven web UI.
//!
//! Binds strictly to `127.0.0.1:8088` by default and communicates with the
//! headless `annatarr` daemon exclusively over its Unix domain socket.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use annatarr_core::api::UnixApiClient;
use annatarr_web::{WebAuthConfig, WebState, build_router};
use anyhow::{Context, Result, bail};
use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "annatarr-web", version, about = "Optional web UI for annatarr")]
struct WebCli {
    /// Loopback socket address to bind the web UI server.
    #[arg(long, default_value = "127.0.0.1:8088")]
    bind: SocketAddr,

    /// Path to the annatarr daemon Unix socket.
    #[arg(long, default_value = "./data/annatarr.sock")]
    socket: PathBuf,

    /// Allow binding to a non-loopback address (not recommended without TLS proxy).
    #[arg(long)]
    allow_non_loopback: bool,

    /// Mark session cookies with the `Secure` attribute (enable behind HTTPS reverse proxy).
    #[arg(long)]
    cookie_secure: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();

    let args = WebCli::parse();
    if !args.allow_non_loopback && !args.bind.ip().is_loopback() {
        bail!(
            "refusing to bind non-loopback address '{}' without --allow-non-loopback",
            args.bind
        );
    }

    let username = std::env::var("ANNATARR_WEB_USER").unwrap_or_else(|_| "admin".to_owned());
    let password = std::env::var("ANNATARR_WEB_PASSWORD")
        .context("ANNATARR_WEB_PASSWORD environment variable must be set")?;
    if password.trim().is_empty() {
        bail!("ANNATARR_WEB_PASSWORD must not be empty");
    }

    let client = Arc::new(UnixApiClient::new(&args.socket));
    let data_dir = args
        .socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let poster_cache_dir = data_dir.join("poster-cache");
    let session_store_path = data_dir.join("web-sessions.json");
    let state = WebState::new(
        client,
        WebAuthConfig {
            username,
            password,
            cookie_secure: args.cookie_secure,
        },
    )
    .with_poster_cache_dir(poster_cache_dir)
    .with_session_store(session_store_path);
    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(args.bind)
        .await
        .with_context(|| format!("failed to bind web UI at {}", args.bind))?;
    tracing::info!(
        bind = %args.bind,
        socket = %args.socket.display(),
        "annatarr-web listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("annatarr-web server error")?;

    Ok(())
}
