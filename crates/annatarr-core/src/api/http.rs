//! Opt-in loopback HTTP API listener (`api-http` feature only).
//!
//! Strictly binds to a loopback IP (`127.0.0.1` / `::1`) and requires a
//! constant-time verified `Authorization: Bearer <token>` header.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use constant_time_eq::constant_time_eq;

use crate::api::service::ApiService;
use crate::secrets::SecretString;

#[derive(Clone)]
struct HttpApiState {
    service: Arc<ApiService>,
    token: SecretString,
}

/// Starts the opt-in loopback HTTP API server until `shutdown` triggers.
pub async fn serve_http_api(
    bind_addr: SocketAddr,
    token: SecretString,
    service: Arc<ApiService>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if !bind_addr.ip().is_loopback() {
        bail!("api.http.bind '{bind_addr}' refused: only loopback addresses are permitted");
    }

    let state = HttpApiState { service, token };
    let app = Router::new()
        .route("/api/v1/{*rest}", any(handle_api))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind HTTP API at {bind_addr}"))?;
    tracing::info!(bind = %bind_addr, "listening on opt-in loopback HTTP API");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|v| *v).await;
        })
        .await
        .context("HTTP API server error")?;

    Ok(())
}

async fn handle_api(
    State(state): State<HttpApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth_ok = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|provided| {
            let expected = state.token.expose().as_bytes();
            let got = provided.as_bytes();
            got.len() == expected.len() && constant_time_eq(got, expected)
        })
        .unwrap_or(false);

    if !auth_ok {
        return (
            StatusCode::UNAUTHORIZED,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            r#"{"error":"unauthorized"}"#,
        )
            .into_response();
    }

    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    let resp = state.service.dispatch(method.as_str(), pq, &body).await;
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        resp.body,
    )
        .into_response()
}
