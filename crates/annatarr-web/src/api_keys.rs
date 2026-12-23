//! REST API proxy (`/api/v1/*`).

use annatarr_core::api::keys::{ApiKeyScope, authorize_api_key_request, extract_api_key};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};

use super::WebState;

fn json_error(status: StatusCode, msg: &str, www_authenticate: bool) -> Response {
    let body = serde_json::json!({ "error": msg }).to_string();
    let mut resp = (status, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if www_authenticate {
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    resp
}

/// Proxies `/api/v1/*` requests to the core daemon after verifying an API key.
///
/// Browser session cookies are intentionally ignored on `/api/v1/*`.
pub(super) async fn proxy_api(
    State(state): State<WebState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let auth_hdr = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let x_api_key_hdr = headers.get("x-api-key").and_then(|v| v.to_str().ok());

    let Some(provided) = extract_api_key(auth_hdr, x_api_key_hdr) else {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            "rejected unauthorized REST API request"
        );
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized", true);
    };

    let verified = match state.api.verify_api_key(provided).await {
        Ok(res) => res,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify API key against daemon");
            return json_error(StatusCode::BAD_GATEWAY, "daemon unavailable", false);
        }
    };

    if !verified.valid {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            "rejected invalid or revoked REST API key"
        );
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized", true);
    }

    let scope = verified.scope.unwrap_or(ApiKeyScope::Read);
    if let Err((_, msg)) = authorize_api_key_request(scope, method.as_str(), uri.path()) {
        tracing::warn!(
            method = %method,
            path = %uri.path(),
            scope = %scope,
            "rejected forbidden REST API request"
        );
        return json_error(StatusCode::FORBIDDEN, msg, false);
    }

    let pq = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    match state.api.dispatch_raw(method.as_str(), pq, &body).await {
        Ok(api_resp) => {
            let status =
                StatusCode::from_u16(api_resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp = (status, api_resp.body).into_response();
            let resp_headers = resp.headers_mut();
            resp_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            resp_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp_headers.insert(
                X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to forward REST API request to daemon");
            json_error(StatusCode::BAD_GATEWAY, "daemon unavailable", false)
        }
    }
}
