//! Opt-in loopback HTTP API listener (`api-http` feature only).
//!
//! Strictly binds to a loopback IP (`127.0.0.1` / `::1`) and authenticates
//! requests via either an optional static bearer token or DB-backed API keys
//! supplied in `Authorization: Bearer <key>` or `X-Api-Key: <key>`.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use constant_time_eq::constant_time_eq;

use crate::api::keys::{ApiKeyScope, authorize_api_key_request, extract_api_key};
use crate::api::service::ApiService;
use crate::secrets::SecretString;

#[derive(Clone)]
struct HttpApiState {
    service: Arc<ApiService>,
    token: Option<SecretString>,
}

/// Builds the Axum router for the opt-in loopback HTTP API.
pub fn build_http_router(token: Option<SecretString>, service: Arc<ApiService>) -> Router {
    let state = HttpApiState { service, token };
    Router::new()
        .route("/api/v1/{*rest}", any(handle_api))
        .with_state(state)
}

/// Starts the opt-in loopback HTTP API server until `shutdown` triggers.
pub async fn serve_http_api(
    bind_addr: SocketAddr,
    token: Option<SecretString>,
    service: Arc<ApiService>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if !bind_addr.ip().is_loopback() {
        bail!("api.http.bind '{bind_addr}' refused: only loopback addresses are permitted");
    }

    let app = build_http_router(token, service);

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

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::WWW_AUTHENTICATE, "Bearer"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        r#"{"error":"unauthorized"}"#,
    )
        .into_response()
}

fn forbidden_response(msg: &str) -> Response {
    let body = serde_json::json!({ "error": msg }).to_string();
    (
        StatusCode::FORBIDDEN,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

async fn handle_api(
    State(state): State<HttpApiState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth_hdr = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let x_api_key_hdr = headers.get("x-api-key").and_then(|v| v.to_str().ok());

    let Some(provided) = extract_api_key(auth_hdr, x_api_key_hdr) else {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            "rejected unauthorized HTTP API request"
        );
        return unauthorized_response();
    };

    let scope = if let Some(ref static_token) = state.token
        && provided.len() == static_token.expose().len()
        && constant_time_eq(provided.as_bytes(), static_token.expose().as_bytes())
    {
        ApiKeyScope::Full
    } else {
        match state.service.verify_api_key(provided).await {
            Ok(res) if res.valid => res.scope.unwrap_or(ApiKeyScope::Read),
            Ok(_) => {
                tracing::warn!(
                    method = %method,
                    path = %uri.path(),
                    "rejected unauthorized HTTP API request"
                );
                return unauthorized_response();
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to verify API key");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [
                        (header::CONTENT_TYPE, "application/json"),
                        (header::CACHE_CONTROL, "no-store"),
                        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    ],
                    r#"{"error":"internal error"}"#,
                )
                    .into_response();
            }
        }
    };

    if let Err((_, msg)) = authorize_api_key_request(scope, method.as_str(), uri.path()) {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            scope = %scope,
            "rejected forbidden HTTP API request"
        );
        return forbidden_response(msg);
    }

    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    let resp = state.service.dispatch(method.as_str(), pq, &body).await;
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        resp.body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::daemon::AppContext;
    use crate::db::Database;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn setup_http_test() -> (Arc<AppContext>, Router) {
        let cfg = Config::default();
        let db = Database::open_in_memory().await.expect("in-memory db");
        let ctx = Arc::new(AppContext::with_database(cfg, db).await.expect("ctx"));
        let app = build_http_router(
            Some(SecretString::new("static_test_token_123")),
            Arc::clone(&ctx.api),
        );
        (ctx, app)
    }

    #[tokio::test]
    async fn http_api_enforces_api_keys_scopes_and_static_token() -> Result<()> {
        let (ctx, app) = setup_http_test().await;

        let read_key = ctx
            .db
            .create_api_key("reader", ApiKeyScope::Read)
            .await?;
        let full_key = ctx
            .db
            .create_api_key("writer", ApiKeyScope::Full)
            .await?;

        // Missing auth -> 401 with WWW-Authenticate and no-store.
        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/api/v1/health").body(Body::empty())?)
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer")
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // Invalid key -> 401.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header("x-api-key", "ann_wrong")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Read key GET -> 200 (Bearer header).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header(header::AUTHORIZATION, format!("Bearer {}", read_key.secret))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // Read key POST -> 403.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/media")
                    .header("x-api-key", &read_key.secret)
                    .body(Body::from("{}"))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Full key POST -> passes auth (reaches service validation -> 400).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/media")
                    .header(header::AUTHORIZATION, format!("Bearer {}", full_key.secret))
                    .body(Body::from("{}"))?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Full key on /api/v1/api-keys -> 403.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/api-keys")
                    .header("x-api-key", &full_key.secret)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Static token works for normal endpoints, blocked from /api/v1/api-keys.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header(header::AUTHORIZATION, "Bearer static_test_token_123")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/api-keys")
                    .header(header::AUTHORIZATION, "Bearer static_test_token_123")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Revoked key -> 401.
        ctx.db.revoke_api_key(read_key.key.id).await?;
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .header("x-api-key", &read_key.secret)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        Ok(())
    }
}
