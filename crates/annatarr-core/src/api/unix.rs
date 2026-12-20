//! Unix domain socket API server (default transport, zero TCP ports).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::UnixListener;

use crate::api::service::ApiService;

/// Binds the Unix domain socket with restrictive `0600` permissions and serves
/// requests until `shutdown` triggers.
pub async fn serve_unix_socket(
    socket_path: &Path,
    service: Arc<ApiService>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create socket directory '{}'", parent.display()))?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind Unix socket '{}'", socket_path.display()))?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set permissions on '{}'", socket_path.display()))?;

    tracing::info!(socket = %socket_path.display(), "listening on Unix socket API");

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(error = %err, "unix socket accept failed");
                        continue;
                    }
                };
                let svc = Arc::clone(&service);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let conn = http1::Builder::new().serve_connection(
                        io,
                        service_fn(move |req: http::Request<Incoming>| {
                            let svc = Arc::clone(&svc);
                            async move {
                                let method = req.method().as_str().to_owned();
                                let pq = req
                                    .uri()
                                    .path_and_query()
                                    .map(|p| p.as_str().to_owned())
                                    .unwrap_or_else(|| "/".to_owned());
                                let body_bytes = match req.into_body().collect().await {
                                    Ok(c) => c.to_bytes(),
                                    Err(_) => Bytes::new(),
                                };
                                let api_resp = svc.dispatch(&method, &pq, &body_bytes).await;
                                let status = StatusCode::from_u16(api_resp.status)
                                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                                let resp = Response::builder()
                                    .status(status)
                                    .header("Content-Type", "application/json")
                                    .body(Full::new(Bytes::from(api_resp.body)))
                                    .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())));
                                Ok::<_, std::convert::Infallible>(resp)
                            }
                        }),
                    );
                    if let Err(err) = conn.await {
                        tracing::debug!(error = %err, "unix socket connection ended");
                    }
                });
            }
        }
    }

    let _ = std::fs::remove_file(socket_path);
    Ok(())
}
