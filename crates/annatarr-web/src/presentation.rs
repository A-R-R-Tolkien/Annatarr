//! All markup and styles live here on the host. Plugin input supplies data only.
use super::*;

pub(super) async fn settings_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(plugins) = state.api.schemas().await else {
        return action_failed();
    };
    let mut body = String::from(
        "<h1>Plugin settings</h1><p>Changes apply to future plugin calls across this installation. An item's own quality cutoff takes priority.</p>",
    );
    if query.contains_key("saved") {
        body.push_str("<p role=\"status\">Preferences saved.</p>");
    }
    if plugins.is_empty() {
        body.push_str("<p>No plugins are active. Enable a plugin in the configuration and restart Annatarr to use its library.</p>");
    }
    if query.contains_key("deleted") {
        body.push_str(r#"<p role="status">Retained plugin data deleted.</p>"#);
    }
    for plugin in plugins {
        let schema = &plugin.schema;
        if schema.settings.is_empty() {
            continue;
        }
        let _ = write!(
            body,
            r#"<section class="card"><h2>{}</h2><form method="post" action="/settings/{}">
            <input type="hidden" name="_csrf" value="{}">"#,
            escape_html(&schema.display_name),
            escape_html(&plugin.name),
            escape_html(&sess.csrf_token)
        );
        for pref in &schema.settings {
            let current = schema.values.get(&pref.name).unwrap_or(&pref.initial);
            if pref.name == "metadata_provider" {
                let _ = write!(
                    body,
                    r#"<input type="hidden" name="metadata_provider" value="{}"><a href="/metadata">Manage metadata providers</a>"#,
                    escape_html(current)
                );
                continue;
            }
            let _ = write!(
                body,
                r#"<label class="field-row">{}<select name="{}">"#,
                escape_html(&pref.label),
                escape_html(&pref.name)
            );
            let options: Vec<&str> = if pref.kind == "toggle" {
                vec!["true", "false"]
            } else {
                pref.options.iter().map(String::as_str).collect()
            };
            for value in options {
                let label = match value {
                    "true" => "Enabled",
                    "false" => "Disabled",
                    "none" => "None",
                    "provider" => "Provider default",
                    _ => value,
                };
                let _ = write!(
                    body,
                    r#"<option value="{}"{}>{}</option>"#,
                    escape_html(value),
                    if current == value { " selected" } else { "" },
                    escape_html(label)
                );
            }
            let _ = write!(
                body,
                "</select><small>{}</small></label>",
                escape_html(&pref.help)
            );
        }
        body.push_str(r#"<button type="submit">Save settings</button> <button class="secondary" name="_reset" value="true">Restore defaults</button></form></section>"#);
    }
    match state.api.dormant_plugins().await {
        Ok(names) if !names.is_empty() => {
            body.push_str(r#"<section class="card"><h2>Retained plugin data</h2><p>Keep this data to resume where you left off when you enable the plugin again.</p>"#);
            for name in names {
                let name = escape_html(&name);
                let _ = write!(
                    body,
                    r#"<details><summary>{name} · Review deletion</summary>
                <p><strong>Warning! This cannot be undone.</strong> Deleting data for {name} permanently removes tracked titles, monitoring choices, library folder and file records, candidates, grab history and saved preferences. Back up the database first.</p>
                <p>Media files, configuration, shared releases and logs stay intact. Downloads already sent to a client will continue.</p>
                <form method="post" action="/settings/data/purge">
                <input type="hidden" name="_csrf" value="{}">
                <input type="hidden" name="name" value="{name}">
                <label>Type <code>{name}</code> to confirm <input name="confirmation" required autocomplete="off"></label>
                <button class="danger" type="submit">Permanently delete data for {name}</button></form></details>"#,
                    escape_html(&sess.csrf_token)
                );
            }
            body.push_str("</section>");
        }
        Err(_) => body.push_str("<p>Could not load retained plugin data.</p>"),
        _ => {}
    }
    let page = render_layout(&state, &sess, "Plugin settings", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn purge_action(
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
    let confirmation = form_value(&fields, "confirmation").unwrap_or_default();
    if name.is_empty()
        || name != confirmation
        || state.api.purge_plugin(&name, &confirmation).await.is_err()
    {
        return security_headers_html(StatusCode::BAD_REQUEST,
            r#"<h1>Deletion could not be confirmed</h1><a href="/settings">Check the inactive plugin name and try again</a>"#.into());
    }
    Redirect::to("/settings?deleted=1").into_response()
}

pub(super) async fn settings_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    let values = if form_value(&fields, "_reset").as_deref() == Some("true") {
        fields
            .into_iter()
            .filter(|(key, _)| key == "metadata_provider")
            .collect()
    } else {
        fields.into_iter().filter(|(k, _)| k != "_csrf").collect()
    };
    if state.api.save_settings(&plugin, &values).await.is_err() {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            r#"<h1>Settings could not be saved</h1><a href="/settings">Review plugin options</a>"#
                .into(),
        );
    }
    Redirect::to("/settings?saved=1").into_response()
}

pub(super) fn fields<'a>(schema: &'a MediaSchema, keys: &[String]) -> Vec<&'a FieldDef> {
    if keys.is_empty() {
        return schema.fields.iter().collect();
    }
    keys.iter()
        .filter_map(|key| schema.fields.iter().find(|field| field.name == *key))
        .collect()
}

pub(super) fn metadata(schema: &MediaSchema, props: &serde_json::Value) -> String {
    let mut output = String::new();
    for panel in schema
        .ui
        .sections
        .iter()
        .filter(|s| s.component == "metadata_panel")
    {
        let mut entries = String::new();
        for field in fields(schema, &panel.fields) {
            let text = format_prop_for_display(props.get(&field.name));
            if !text.is_empty() {
                let _ = write!(
                    entries,
                    "<dt>{}</dt><dd>{}</dd>",
                    escape_html(&field.label),
                    escape_html(&text)
                );
            }
        }
        if !entries.is_empty() {
            let _ = write!(output, r#"<dl class="metadata">{entries}</dl>"#);
        }
    }
    output
}

pub(super) fn grid(
    plugin: &LoadedPlugin,
    items: &[MediaItemRow],
    paths: &std::collections::HashMap<i64, String>,
    layout: &str,
    csrf: &str,
) -> String {
    let hints = &plugin.schema.ui.library;
    let class = if layout == "cover_grid" {
        "covers"
    } else {
        "posters"
    };
    let mut html = format!(r#"<div class="collection {class}">"#);
    for item in items {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        let value = |key: &str| escape_html(&format_prop_for_display(props.get(key)));
        let subtitle = hints
            .subtitle
            .as_ref()
            .map(|k| value(k))
            .unwrap_or_default();
        let name = escape_html(&plugin.name);
        let title = escape_html(&item.title);
        let detail = &paths[&item.id];
        let image = dashboard::artwork(item);
        let id = item.id;
        let status = if item.monitored != 0 {
            "Monitored"
        } else {
            "Paused"
        };
        let _ = write!(
            html,
            r#"<article><a class="tile" href="{detail}">{image}<strong>{title}</strong><small>{status} {subtitle}</small></a>"#
        );
        for key in &hints.badges {
            let text = value(key);
            if !text.is_empty() {
                let _ = write!(html, r#"<span class="badge">{text}</span> "#);
            }
        }
        let _ = write!(
            html,
            r#"<div class="actions"><a href="{detail}">Details</a>"#
        );
        for action in ["enrich", "delete"] {
            if action == "enrich" && !plugin.enrich_enabled {
                continue;
            }
            let (label, style) = if action == "delete" {
                ("Delete", "danger")
            } else {
                ("Enrich", "secondary")
            };
            let _ = write!(
                html,
                r#"<form method="post" action="/library/{name}/{id}/{action}"><input type="hidden" name="_csrf" value="{}"><button class="{style}">{label}</button></form>"#,
                escape_html(csrf)
            );
        }
        html.push_str("</div></article>");
    }
    html.push_str("</div>");
    html
}
