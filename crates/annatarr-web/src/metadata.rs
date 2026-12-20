//! The web process forwards credentials once and only renders non-secret status.
use super::*;

fn provider(value: &str) -> Option<(&'static str, &'static str)> {
    match value {
        "tmdb" => Some(("TMDB Direct", "api.themoviedb.org")),
        "tvmaze" => Some(("TVMaze", "api.tvmaze.com")),
        "sonarr" => Some(("Sonarr Skyhook", "skyhook.sonarr.tv")),
        "radarr" => Some(("Radarr Skyhook", "api.radarr.video")),
        "custom" => Some(("Custom proxy", "metadata-proxy.invalid")),
        _ => None,
    }
}

fn available(plugin: &LoadedPlugin, value: &str) -> bool {
    provider(value).is_some_and(|(_, host)| plugin.effective_hosts.iter().any(|v| v == host))
        && plugin
            .schema
            .settings
            .iter()
            .any(|s| s.name == "metadata_provider" && s.options.iter().any(|v| v == value))
}

fn selector(plugin: &LoadedPlugin, csrf: &str) -> String {
    let Some(pref) = plugin
        .schema
        .settings
        .iter()
        .find(|s| s.name == "metadata_provider")
    else {
        return String::new();
    };
    let current = plugin
        .schema
        .values
        .get(&pref.name)
        .unwrap_or(&pref.initial);
    let mut options = String::new();
    for value in &pref.options {
        let Some((label, _)) = provider(value) else {
            continue;
        };
        let selected = if current == value { " selected" } else { "" };
        let (disabled, note) = if available(plugin, value) {
            ("", "")
        } else {
            (" disabled", " (not configured)")
        };
        let _ = write!(
            options,
            r#"<option value="{}"{selected}{disabled}>{label}{note}</option>"#,
            escape_html(value)
        );
    }
    if options.is_empty() {
        return String::new();
    }
    format!(
        r#"<form method="post" action="/metadata" class="provider-choice">
    <input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="plugin" value="{}">
    <label>{}<select name="provider" required>{options}</select></label>
    <button name="action" value="provider"{}>Save provider</button></form>"#,
        escape_html(&plugin.name),
        escape_html(&plugin.schema.display_name),
        if plugin.enrich_enabled {
            ""
        } else {
            " disabled"
        }
    )
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(status) = state.api.tmdb_status().await else {
        return action_failed();
    };
    let message = match query.get("result").map(String::as_str) {
        Some("provider") => "Provider saved. Refresh a title to fetch its metadata.",
        Some("saved") => "Connection verified. Your credential is saved and active.",
        Some("removed") => "Saved credential removed. External credentials still apply.",
        Some("invalid") => {
            "Invalid TMDB credential. Paste only the key or token, without a Bearer prefix. Nothing was changed."
        }
        Some("offline") => {
            "Could not verify the connection with TMDB. Nothing was changed. Try again later."
        }
        Some("error") => {
            "Could not save the credential. Check the daemon data directory permissions."
        }
        _ => "",
    };
    let state_label = if status.saved {
        "Saved in Annatarr"
    } else if !status.external.is_empty() {
        "Externally configured"
    } else {
        "Not configured"
    };
    let csrf = escape_html(&sess.csrf_token);
    let Ok(plugins) = state.api.schemas().await else {
        return action_failed();
    };
    let mut body = String::from(
        "<h1>Metadata</h1><p>Choose a source for each library. Changes apply on the next metadata refresh.</p>",
    );
    if !message.is_empty() {
        let _ = write!(
            body,
            r#"<p class="provider-message" role="status">{message}</p>"#
        );
    }
    body.push_str(r#"<section id="providers" class="card provider"><h2>Metadata providers</h2>"#);
    for plugin in &plugins {
        body.push_str(&selector(plugin, &csrf));
    }
    body.push_str(r#"<p>TVMaze and the hosted Skyhook services use no API key. Skyhook is operated by Sonarr and Radarr. Check their usage terms before enabling it.</p>
    <small>Custom proxies require an HTTPS <code>proxy_url</code> in the plugin grants.</small></section>"#);
    let _ = write!(
        body,
        r#"<section class="card provider"><div class="section-head"><h2>TMDB Direct</h2><span class="badge">{state_label}</span></div>"#
    );
    if status.consumers.is_empty() {
        body.push_str("<p>No plugins have a TMDB credential grant. The offline demo disables all network providers.</p>");
    } else {
        let _ = write!(
            body,
            r#"<p>Available to <strong>{}</strong>. Only TMDB Direct uses this credential.</p>"#,
            escape_html(&status.consumers.join(", "))
        );
        if !status.external.is_empty() {
            let _ = write!(
                body,
                "<p>A saved credential overrides external settings for {} until removed.</p>",
                escape_html(&status.external.join(", "))
            );
        }
        let _ = write!(
            body,
            r#"<form method="post" action="/metadata">
        <input type="hidden" name="_csrf" value="{csrf}">
        <label class="field-row">TMDB API key or API Read Access Token
        <input type="password" name="credential" autocomplete="new-password" maxlength="4096" required placeholder="Paste a key or token">
        <small>Stored in an owner-only file on the daemon host. <a href="https://www.themoviedb.org/settings/api" rel="noreferrer" target="_blank">Get a credential from TMDB ↗</a></small></label>
        <button name="action" value="save">Test &amp; save</button></form>"#
        );
    }
    if status.saved {
        let _ = write!(
            body,
            r#"<form method="post" action="/metadata"><input type="hidden" name="_csrf" value="{csrf}">
        <button class="danger" name="action" value="remove">Remove saved credential</button></form>"#
        );
    }
    body.push_str("</section>");
    let html = render_layout(&state, &sess, "Metadata", &body).await;
    security_headers_html(StatusCode::OK, html)
}

pub(super) async fn save(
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
    let value = match form_value(&fields, "action").as_deref() {
        Some("provider") => {
            let name = form_value(&fields, "plugin").unwrap_or_default();
            let choice = form_value(&fields, "provider").unwrap_or_default();
            let Ok(plugins) = state.api.schemas().await else {
                return action_failed();
            };
            let Some(plugin) = plugins
                .into_iter()
                .find(|p| p.name == name && available(p, &choice))
            else {
                return security_headers_html(
                    StatusCode::BAD_REQUEST,
                    "<h1>Provider unavailable for this plugin</h1>".into(),
                );
            };
            let mut values = plugin.schema.values;
            values.insert("metadata_provider".into(), choice);
            if state.api.save_settings(&name, &values).await.is_err() {
                return action_failed();
            }
            return Redirect::to("/metadata?result=provider").into_response();
        }
        Some("save") => Some(form_value(&fields, "credential").unwrap_or_default()),
        Some("remove") => None,
        _ => return action_failed(),
    };
    let result = match state.api.update_tmdb(value.as_deref()).await {
        Ok(TmdbResult::Saved) => "saved",
        Ok(TmdbResult::Removed) => "removed",
        Ok(TmdbResult::Rejected) => "invalid",
        Ok(TmdbResult::Unavailable | TmdbResult::Disabled) => "offline",
        Err(_) => "error",
    };
    Redirect::to(&format!("/metadata?result={result}")).into_response()
}
