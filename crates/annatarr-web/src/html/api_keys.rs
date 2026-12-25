//! Settings UI management for API keys.

use annatarr_core::api::keys::{ApiKeyScope, CreateApiKeyRequest, CreatedApiKey};

use super::*;

struct CreatedKeyView<'a> {
    name: &'a str,
    scope: &'a str,
    secret: &'a str,
}

struct ApiKeyRow {
    id: i64,
    name: String,
    key_prefix: String,
    scope_label: &'static str,
    created_at: String,
    created_label: String,
    last_used: String,
    revoked: bool,
}

fn format_date(ts: &str) -> String {
    if ts.len() >= 16 && ts.as_bytes().get(10) == Some(&b'T') {
        format!("{} {}", &ts[..10], &ts[11..16])
    } else if ts.len() >= 10 {
        ts[..10].to_owned()
    } else {
        ts.to_owned()
    }
}

enum KeysState {
    Empty,
    Error,
    Loaded(Vec<ApiKeyRow>),
}

#[derive(Template)]
#[template(path = "api-keys.html")]
struct ApiKeysTemplate<'a> {
    csrf: &'a str,
    newly_created: Option<CreatedKeyView<'a>>,
    state: KeysState,
}

/// Renders the API Keys management card on `/settings`.
pub(super) async fn render_section(
    state: &WebState,
    csrf_token: &str,
    newly_created: Option<&CreatedApiKey>,
) -> String {
    let keys_state = match state.api.list_api_keys().await {
        Ok(keys) if keys.is_empty() => KeysState::Empty,
        Ok(keys) => KeysState::Loaded(
            keys.into_iter()
                .map(|key| {
                    let scope_label = match key.scope {
                        ApiKeyScope::Read => "Read-only",
                        ApiKeyScope::Full => "Full access",
                    };
                    let created_label = format_date(&key.created_at);
                    let last_used = key
                        .last_used_at
                        .as_deref()
                        .map(format_date)
                        .unwrap_or_else(|| "Never".to_owned());
                    ApiKeyRow {
                        id: key.id,
                        name: key.name,
                        key_prefix: key.key_prefix,
                        scope_label,
                        created_at: key.created_at,
                        created_label,
                        last_used,
                        revoked: key.revoked_at.is_some(),
                    }
                })
                .collect(),
        ),
        Err(_) => KeysState::Error,
    };

    ApiKeysTemplate {
        csrf: csrf_token,
        newly_created: newly_created.map(|c| CreatedKeyView {
            name: &c.key.name,
            scope: c.key.scope.as_str(),
            secret: &c.secret,
        }),
        state: keys_state,
    }
    .render()
    .expect("render api keys")
}

pub(super) async fn create_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("Invalid CSRF token", None, None),
        );
    }
    let name = form_value(&fields, "name").unwrap_or_default();
    let scope_raw = form_value(&fields, "scope").unwrap_or_else(|| "read".to_owned());
    let Ok(scope) = scope_raw.parse::<ApiKeyScope>() else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Invalid API key scope",
                None,
                Some(("/settings#api-keys", "Back to settings")),
            ),
        );
    };
    match state
        .api
        .create_api_key(&CreateApiKeyRequest { name, scope })
        .await
    {
        Ok(created) => {
            let empty_query = BTreeMap::new();
            presentation::render_settings_page(&state, &sess, &empty_query, Some(&created)).await
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Could not create API key",
                    Some(&msg),
                    Some(("/settings#api-keys", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn revoke_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("Invalid CSRF token", None, None),
        );
    }
    if let Err(err) = state.api.revoke_api_key(id).await {
        let msg = err.to_string();
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Could not revoke API key",
                Some(&msg),
                Some(("/settings#api-keys", "Back to settings")),
            ),
        );
    }
    Redirect::to("/settings?key_revoked=1#api-keys").into_response()
}

pub(super) async fn delete_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("Invalid CSRF token", None, None),
        );
    }
    if let Err(err) = state.api.delete_api_key(id).await {
        let msg = err.to_string();
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Could not delete API key",
                Some(&msg),
                Some(("/settings#api-keys", "Back to settings")),
            ),
        );
    }
    Redirect::to("/settings?key_deleted=1#api-keys").into_response()
}
