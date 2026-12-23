//! Settings UI management for API keys.

use annatarr_core::api::keys::{ApiKeyScope, CreateApiKeyRequest, CreatedApiKey};

use super::*;

/// Renders the API Keys management card on `/settings`.
pub(super) async fn render_section(
    state: &WebState,
    csrf_token: &str,
    newly_created: Option<&CreatedApiKey>,
) -> String {
    let csrf = escape_html(csrf_token);
    let mut out = String::from(
        r#"<section class="card" id="api-keys"><h2>API Keys</h2>
<p>Create named keys to authenticate REST clients against <code>/api/v1/*</code> using <code>Authorization: Bearer &lt;key&gt;</code> or <code>X-Api-Key: &lt;key&gt;</code>. Only SHA-256 hashes are stored. API keys cannot manage other API keys.</p>"#,
    );

    if let Some(created) = newly_created {
        let _ = write!(
            out,
            r#"<div role="status">
<p><strong>API key created for {} ({}).</strong> Copy it now — it will not be shown again:</p>
<p><code>{}</code></p>
</div>"#,
            escape_html(&created.key.name),
            escape_html(created.key.scope.as_str()),
            escape_html(&created.secret),
        );
    }

    let _ = write!(
        out,
        r#"<form method="post" action="/settings/api-keys/create">
<input type="hidden" name="_csrf" value="{csrf}">
<label class="field-row">Name<input name="name" required maxlength="100" autocomplete="off" placeholder="e.g. Home Assistant"></label>
<label class="field-row">Scope<select name="scope">
<option value="read">Read-only (GET/HEAD)</option>
<option value="full">Full access (all endpoints except API keys)</option>
</select></label>
<button type="submit">Create API key</button>
</form>"#
    );

    match state.api.list_api_keys().await {
        Ok(keys) if keys.is_empty() => {
            out.push_str("<p><small>No API keys created yet.</small></p>");
        }
        Ok(keys) => {
            out.push_str(
                r#"<table><thead><tr><th>Name</th><th>Prefix</th><th>Scope</th><th>Created</th><th>Last used</th><th>Status</th><th>Action</th></tr></thead><tbody>"#,
            );
            for key in keys {
                let last_used = key.last_used_at.as_deref().unwrap_or("Never");
                let (status, action) = if key.revoked_at.is_some() {
                    (
                        "Revoked",
                        format!(
                            r#"<form method="post" action="/settings/api-keys/{}/delete"><input type="hidden" name="_csrf" value="{csrf}"><button class="danger" type="submit">Delete</button></form>"#,
                            key.id
                        ),
                    )
                } else {
                    (
                        "Active",
                        format!(
                            r#"<form method="post" action="/settings/api-keys/{}/revoke"><input type="hidden" name="_csrf" value="{csrf}"><button class="secondary" type="submit">Revoke</button></form>"#,
                            key.id
                        ),
                    )
                };
                let _ = write!(
                    out,
                    r#"<tr><td>{}</td><td><code>{}…</code></td><td>{}</td><td>{}</td><td>{}</td><td>{status}</td><td>{action}</td></tr>"#,
                    escape_html(&key.name),
                    escape_html(&key.key_prefix),
                    escape_html(key.scope.as_str()),
                    escape_html(&key.created_at),
                    escape_html(last_used),
                );
            }
            out.push_str("</tbody></table>");
        }
        Err(_) => {
            out.push_str("<p>Could not load API keys.</p>");
        }
    }

    out.push_str("</section>");
    out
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
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    let name = form_value(&fields, "name").unwrap_or_default();
    let scope_raw = form_value(&fields, "scope").unwrap_or_else(|| "read".to_owned());
    let Ok(scope) = scope_raw.parse::<ApiKeyScope>() else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            r#"<h1>Invalid API key scope</h1><a href="/settings#api-keys">Back to settings</a>"#
                .into(),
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
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_REQUEST,
                format!(
                    r#"<h1>Could not create API key</h1><p>{msg}</p><a href="/settings#api-keys">Back to settings</a>"#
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
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    if let Err(err) = state.api.revoke_api_key(id).await {
        let msg = escape_html(&err.to_string());
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            format!(
                r#"<h1>Could not revoke API key</h1><p>{msg}</p><a href="/settings#api-keys">Back to settings</a>"#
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
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    if let Err(err) = state.api.delete_api_key(id).await {
        let msg = escape_html(&err.to_string());
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            format!(
                r#"<h1>Could not delete API key</h1><p>{msg}</p><a href="/settings#api-keys">Back to settings</a>"#
            ),
        );
    }
    Redirect::to("/settings?key_deleted=1#api-keys").into_response()
}
