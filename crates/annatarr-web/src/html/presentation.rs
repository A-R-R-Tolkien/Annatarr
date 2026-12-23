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
    if headers.contains_key("x-plugin-panel") {
        return security_headers_html(StatusCode::OK, plugin_panel(&state, &sess, &query).await);
    }
    render_settings_page(&state, &sess, &query, None).await
}

async fn plugin_panel(
    state: &WebState,
    sess: &SessionEntry,
    query: &BTreeMap<String, String>,
) -> String {
    let mut body = String::from(
        r#"<section class="card" id="plugin-updates"><h2>Plugin updates</h2><div role="status">"#,
    );
    if query.contains_key("checked") {
        body.push_str(r#"<p>Checked signed plugin catalog for updates.</p>"#);
    }
    if let Some(updated) = query.get("updated") {
        let ver = query
            .get("version")
            .map(|v| format!(" {}", escape_html(v)))
            .unwrap_or_default();
        let path_note = if query.contains_key("config_path_differs") {
            " Update its path in <code>config.toml</code> to the managed directory to keep this version across restarts."
        } else {
            ""
        };
        let _ = write!(
            body,
            r#"<p>Updated and hot-reloaded <code>{}</code>{ver}.{path_note}</p>"#,
            escape_html(updated)
        );
    }
    if let Some(updated_count) = query.get("updated_all") {
        let failed_note = match query
            .get("failed_all")
            .and_then(|v| v.parse::<usize>().ok())
        {
            Some(n) if n > 0 => format!(" {n} plugin(s) failed to update."),
            _ => String::new(),
        };
        let path_note = if query.contains_key("config_path_differs") {
            " Update their paths in <code>config.toml</code> to the managed directory to keep these versions across restarts."
        } else {
            ""
        };
        let _ = write!(
            body,
            r#"<p>Updated and hot-reloaded {} plugin(s).{failed_note}{path_note}</p>"#,
            escape_html(updated_count)
        );
    }
    if let Some(reloaded) = query.get("reloaded") {
        let _ = write!(
            body,
            r#"<p>Hot-reloaded <code>{}</code> from disk.</p>"#,
            escape_html(reloaded)
        );
    }
    if let Some(installed) = query.get("installed") {
        let _ = write!(
            body,
            r#"<p>Installed and enabled <code>{}</code>.</p>"#,
            escape_html(installed)
        );
    }
    if let Some(disabled) = query.get("disabled") {
        let _ = write!(
            body,
            r#"<p>Disabled and unloaded <code>{}</code>.</p>"#,
            escape_html(disabled)
        );
    }
    body.push_str("</div>");
    let _ = write!(
        body,
        r#"<p>Check the signed plugin repository for newer versions and hot-reload updated plugins without restarting Annatarr.</p>
        <form method="post" action="/settings/plugins/check-updates">
        <input type="hidden" name="_csrf" value="{}">
        <button type="submit">Check for updates</button></form>"#,
        escape_html(&sess.csrf_token)
    );
    match state.api.plugin_updates().await {
        Ok(snapshot) if snapshot.checked_at.is_some() => {
            if let Some(ts) = snapshot.checked_at.as_deref() {
                let _ = write!(
                    body,
                    r#"<p><small>Last checked: {}</small></p>"#,
                    escape_html(ts)
                );
            }
            if snapshot.plugins.is_empty() {
                body.push_str("<p>No plugins listed in the catalog.</p>");
            } else {
                if snapshot.plugins.iter().any(|p| p.can_update) {
                    let _ = write!(
                        body,
                        r#"<form method="post" action="/settings/plugins/update-all">
                        <input type="hidden" name="_csrf" value="{}">
                        <button type="submit">Update all &amp; hot-reload</button></form>"#,
                        escape_html(&sess.csrf_token)
                    );
                }
                body.push_str(
                    r#"<table><thead><tr><th>Plugin</th><th>Installed</th><th>Available</th><th>Status</th><th>Action</th></tr></thead><tbody>"#,
                );
                for info in &snapshot.plugins {
                    let installed = info.installed_version.as_deref().unwrap_or("—");
                    let mut actions = Vec::new();
                    if info.can_install {
                        let mut form = format!(
                            r#"<details><summary>Review &amp; install</summary><form method="post" action="/settings/plugins/{}/install"><input type="hidden" name="_csrf" value="{}">"#,
                            escape_html(&info.name),
                            escape_html(&sess.csrf_token)
                        );
                        if !info.description.is_empty() {
                            let _ = write!(
                                form,
                                "<p><small>{}</small></p>",
                                escape_html(&info.description)
                            );
                        }
                        if info.requested_hosts.is_empty() {
                            form.push_str("<p><small>No outbound hosts requested.</small></p>");
                        } else {
                            form.push_str("<p><small>Approve outbound HTTPS hosts:</small></p>");
                            for host in &info.requested_hosts {
                                let h = escape_html(host);
                                let _ = write!(
                                    form,
                                    r#"<label class="switch"><input type="checkbox" name="host" value="{h}" checked> <code>{h}</code></label>"#
                                );
                            }
                        }
                        if !info.requested_credentials.is_empty() {
                            let creds = info
                                .requested_credentials
                                .iter()
                                .map(|c| escape_html(c))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let _ = write!(
                                form,
                                "<p><small>Optional credentials: {creds} (TMDB can be saved under Metadata).</small></p>"
                            );
                        }
                        form.push_str(
                            r#"<button type="submit">Install &amp; enable</button></form></details>"#,
                        );
                        actions.push(form);
                    }
                    if info.can_update {
                        actions.push(format!(
                            r#"<form method="post" action="/settings/plugins/{}/update"><input type="hidden" name="_csrf" value="{}"><button type="submit">Update &amp; hot-reload</button></form>"#,
                            escape_html(&info.name),
                            escape_html(&sess.csrf_token)
                        ));
                    }
                    if info.can_disable {
                        actions.push(format!(
                            r#"<form method="post" action="/settings/plugins/{}/disable"><input type="hidden" name="_csrf" value="{}"><button class="secondary" type="submit">Disable</button></form>"#,
                            escape_html(&info.name),
                            escape_html(&sess.csrf_token)
                        ));
                    }
                    let action = if actions.is_empty() {
                        String::from("—")
                    } else {
                        actions.join(" ")
                    };
                    let _ = write!(
                        body,
                        r#"<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{action}</td></tr>"#,
                        escape_html(&info.name),
                        escape_html(installed),
                        escape_html(&info.available_version),
                        escape_html(&info.status),
                    );
                }
                body.push_str("</tbody></table>");
            }
        }
        Ok(_) => {
            body.push_str("<p><small>No update check run yet in this session.</small></p>");
        }
        Err(_) => {
            body.push_str("<p>Could not load cached plugin update status.</p>");
        }
    }
    match state.api.plugins().await {
        Ok(statuses) if !statuses.is_empty() => {
            body.push_str(
                r#"<h3>Loaded plugins</h3><table><thead><tr><th>Plugin</th><th>Health</th><th>Action</th></tr></thead><tbody>"#,
            );
            for status in &statuses {
                let health = if status.disabled_due_to_errors {
                    "disabled (errors)"
                } else if status.enabled {
                    "healthy"
                } else {
                    "disabled"
                };
                let _ = write!(
                    body,
                    r#"<tr><td><code>{}</code></td><td>{health}</td><td><form method="post" action="/settings/plugins/{}/reload"><input type="hidden" name="_csrf" value="{}"><button class="secondary" type="submit">Reload</button></form></td></tr>"#,
                    escape_html(&status.name),
                    escape_html(&status.name),
                    escape_html(&sess.csrf_token),
                );
            }
            body.push_str("</tbody></table>");
        }
        _ => {}
    }
    body.push_str("</section>");
    body
}

pub(super) async fn render_settings_page(
    state: &WebState,
    sess: &SessionEntry,
    query: &BTreeMap<String, String>,
    newly_created_key: Option<&annatarr_core::api::CreatedApiKey>,
) -> Response {
    let Ok(plugins) = state.api.schemas().await else {
        return action_failed();
    };
    let mut body = String::from("<h1>Settings</h1>");
    if query.contains_key("saved") {
        body.push_str("<p role=\"status\">Settings saved.</p>");
    }
    if query.contains_key("key_revoked") {
        body.push_str("<p role=\"status\">API key revoked.</p>");
    }
    if query.contains_key("key_deleted") {
        body.push_str("<p role=\"status\">API key deleted.</p>");
    }
    if query.contains_key("deleted") {
        body.push_str(r#"<p role="status">Retained plugin data deleted.</p>"#);
    }
    match state.api.runtime_settings().await {
        Ok(view) => {
            let rt = &view.settings;
            let dry_checked = if rt.dry_run { " checked" } else { "" };
            let imp_checked = if rt.imports_enabled { " checked" } else { "" };
            let fb_checked = if rt.imports_fallback_to_copy {
                " checked"
            } else {
                ""
            };
            let root_note = match view.download_root.as_deref() {
                Some(root) if view.download_root_configured => format!(
                    "Read-only host download root: <code>{}</code> (change in <code>config.toml</code>).",
                    escape_html(root)
                ),
                _ => "Read-only host policy: set an absolute <code>imports.download_root</code> in <code>config.toml</code> and restart Annatarr before enabling imports.".into(),
            };
            let _ = write!(
                body,
                r#"<section class="card"><h2>General &amp; Imports</h2>
                <p>Changes apply live without restarting Annatarr. Security policy (<code>data_dir</code>, <code>api</code>, plugin grants, and <code>imports.download_root</code>) stays read-only in <code>config.toml</code>.</p>
                <form method="post" action="/settings/general">
                <input type="hidden" name="_csrf" value="{}">
                <label class="switch"><input type="checkbox" name="dry_run"{dry_checked}> Dry run (evaluate candidates without sending grabs)</label>
                <label class="field-row">Max grabs per cycle<input name="max_grabs_per_cycle" type="number" min="1" max="1000" required value="{}"></label>
                <label class="switch"><input type="checkbox" name="imports_enabled"{imp_checked}> Enable completed download imports</label>
                <p><small>{root_note}</small></p>
                <label class="field-row">Default import method<select name="imports_method">"#,
                escape_html(&sess.csrf_token),
                rt.max_grabs_per_cycle
            );
            for (val, label, method) in [
                (
                    "auto",
                    "Automatic (hardlink for torrents, move for NZBs)",
                    annatarr_core::importer::Method::Auto,
                ),
                (
                    "hardlink",
                    "Hardlink",
                    annatarr_core::importer::Method::Hardlink,
                ),
                ("move", "Move", annatarr_core::importer::Method::Move),
                ("copy", "Copy", annatarr_core::importer::Method::Copy),
            ] {
                let selected = if rt.imports_method == method {
                    " selected"
                } else {
                    ""
                };
                let _ = write!(body, r#"<option value="{val}"{selected}>{label}</option>"#);
            }
            let _ = write!(
                body,
                r#"</select></label>
                <label class="switch"><input type="checkbox" name="imports_fallback_to_copy"{fb_checked}> Fall back to copy if hardlink/move fails</label>
                <button type="submit">Save general settings</button></form></section>"#
            );
        }
        Err(_) => body.push_str("<p>Could not load general settings.</p>"),
    }
    body.push_str(&plugin_panel(state, sess, query).await);
    body.push_str(
        r#"<script defer src="/static/plugin-updates.js" integrity="sha256-aIlWCOf8wYkCye96F/TdxoMRIGcdxH5ca0YHZ9I7ODU="></script>"#,
    );
    body.push_str(
        "<h2>Plugin settings</h2><p>Changes apply to future plugin calls across this installation. An item's own quality cutoff takes priority.</p>",
    );
    if plugins.is_empty() {
        body.push_str("<p>No plugins are active. Enable a plugin in the configuration and restart Annatarr to use its library.</p>");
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
    body.push_str(&api_keys::render_section(state, &sess.csrf_token, newly_created_key).await);
    let page = render_layout(state, sess, "Plugin settings", &body).await;
    let mut resp = security_headers_html(StatusCode::OK, page);
    if newly_created_key.is_some() {
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
    }
    resp
}

pub(super) async fn general_settings_action(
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
    let max_grabs_per_cycle = form_value(&fields, "max_grabs_per_cycle")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let imports_method = match form_value(&fields, "imports_method").as_deref() {
        Some("hardlink") => annatarr_core::importer::Method::Hardlink,
        Some("move") => annatarr_core::importer::Method::Move,
        Some("copy") => annatarr_core::importer::Method::Copy,
        Some("auto") | None => annatarr_core::importer::Method::Auto,
        _ => {
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                r#"<h1>Invalid import method</h1><a href="/settings">Back to settings</a>"#.into(),
            );
        }
    };
    let next = annatarr_core::config::RuntimeSettings {
        dry_run: form_value(&fields, "dry_run").is_some(),
        max_grabs_per_cycle,
        imports_enabled: form_value(&fields, "imports_enabled").is_some(),
        imports_method,
        imports_fallback_to_copy: form_value(&fields, "imports_fallback_to_copy").is_some(),
    };
    if let Err(err) = state.api.save_runtime_settings(&next).await {
        let msg = escape_html(&err.to_string());
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            format!(
                r#"<h1>Settings could not be saved</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
            ),
        );
    }
    Redirect::to("/settings?saved=1").into_response()
}

pub(super) async fn check_plugin_updates_action(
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
    if let Err(err) = state.api.check_plugin_updates().await {
        let msg = escape_html(&err.to_string());
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            format!(
                r#"<h1>Could not check plugin updates</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
            ),
        );
    }
    Redirect::to("/settings?checked=1").into_response()
}

pub(super) async fn update_plugin_action(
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
    match state.api.update_plugin(&plugin).await {
        Ok(res) => {
            let enc = percent_encoding::NON_ALPHANUMERIC;
            let name = percent_encoding::utf8_percent_encode(&res.name, enc);
            let version = percent_encoding::utf8_percent_encode(&res.version, enc);
            let suffix = if res.config_path_differs {
                "&config_path_differs=1"
            } else {
                ""
            };
            Redirect::to(&format!(
                "/settings?updated={name}&version={version}{suffix}"
            ))
            .into_response()
        }
        Err(err) => {
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_REQUEST,
                format!(
                    r#"<h1>Plugin update failed</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
                ),
            )
        }
    }
}

pub(super) async fn update_all_plugins_action(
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
    match state.api.update_all_plugins().await {
        Ok(res) => {
            let mut url = format!("/settings?updated_all={}", res.updated.len());
            if !res.failed.is_empty() {
                let _ = write!(url, "&failed_all={}", res.failed.len());
            }
            if res.updated.iter().any(|u| u.config_path_differs) {
                url.push_str("&config_path_differs=1");
            }
            Redirect::to(&url).into_response()
        }
        Err(err) => {
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_GATEWAY,
                format!(
                    r#"<h1>Plugin update failed</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
                ),
            )
        }
    }
}

pub(super) async fn install_plugin_action(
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
    let approved_hosts: Vec<String> = fields
        .iter()
        .filter(|(k, _)| k == "host")
        .map(|(_, v)| v.clone())
        .collect();
    match state
        .api
        .install_plugin(
            &plugin,
            &annatarr_core::api::service::InstallPluginRequest { approved_hosts },
        )
        .await
    {
        Ok(res) => {
            let name = percent_encoding::utf8_percent_encode(
                &res.name,
                percent_encoding::NON_ALPHANUMERIC,
            );
            Redirect::to(&format!("/settings?installed={name}")).into_response()
        }
        Err(err) => {
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_REQUEST,
                format!(
                    r#"<h1>Plugin install failed</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
                ),
            )
        }
    }
}

pub(super) async fn disable_plugin_action(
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
    match state.api.disable_plugin(&plugin).await {
        Ok(()) => {
            let name =
                percent_encoding::utf8_percent_encode(&plugin, percent_encoding::NON_ALPHANUMERIC);
            Redirect::to(&format!("/settings?disabled={name}")).into_response()
        }
        Err(err) => {
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_REQUEST,
                format!(
                    r#"<h1>Could not disable plugin</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
                ),
            )
        }
    }
}

pub(super) async fn reload_plugin_action(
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
    match state.api.reload_plugin(&plugin).await {
        Ok(loaded) => {
            let name = percent_encoding::utf8_percent_encode(
                &loaded.name,
                percent_encoding::NON_ALPHANUMERIC,
            );
            Redirect::to(&format!("/settings?reloaded={name}")).into_response()
        }
        Err(err) => {
            let msg = escape_html(&err.to_string());
            security_headers_html(
                StatusCode::BAD_REQUEST,
                format!(
                    r#"<h1>Plugin reload failed</h1><p>{msg}</p><a href="/settings">Back to settings</a>"#
                ),
            )
        }
    }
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
    for (idx, item) in items.iter().enumerate() {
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
        let image = dashboard::artwork_with_loading(item, idx >= 12);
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
        if layout == "cover_grid" && plugin.enrich_enabled {
            let _ = write!(
                html,
                r#"<form method="post" action="/library/{name}/{id}/enrich"><input type="hidden" name="_csrf" value="{}"><button class="secondary">Refresh metadata</button></form>"#,
                escape_html(csrf)
            );
        }
        html.push_str("</div></article>");
    }
    html.push_str("</div>");
    html
}

pub(super) fn backdrop(props: &serde_json::Value) -> String {
    let Some(path) = props["backdrop_path"].as_str() else {
        return String::new();
    };
    if props["poster_path"] == path {
        return String::new();
    }
    let Some(file) = path
        .strip_prefix('/')
        .filter(|f| posters::validate_filename(f).is_some())
    else {
        return String::new();
    };
    format!(r#"<div class="backdrop"><img src="/backdrops/{file}" alt=""></div>"#)
}

pub(super) fn reviews(props: &serde_json::Value) -> (String, String) {
    let mut scores = String::new();
    for (key, source) in [("tmdb_rating", "TMDB"), ("imdb_rating", "IMDb")] {
        if let Some(score) = props[key].as_f64().filter(|v| *v > 0.0 && *v <= 10.0) {
            let _ = write!(scores, r#"<span><b>{source}</b> {score:.1}/10</span>"#);
            if key == "tmdb_rating" {
                if let Some(n) = props["tmdb_votes"].as_u64().filter(|n| *n > 0) {
                    let _ = write!(scores, "<small>{n} votes</small>");
                }
            }
        }
    }
    let mut excerpts = String::new();
    if let Some(rows) = props["tmdb_reviews"].as_array() {
        for row in rows.iter().take(3) {
            if let Some((author, text)) = row.as_str().and_then(|s| s.split_once('\n')) {
                let _ = write!(
                    excerpts,
                    "<article><strong>{}</strong><p>{}</p></article>",
                    escape_html(author),
                    escape_html(text)
                );
            }
        }
    }
    if !excerpts.is_empty() {
        scores.push_str(r##"<a href="#reviews">Read reviews ↓</a>"##);
        excerpts = format!(
            r#"<section class="card review-list"><h2>TMDB reviews</h2>{excerpts}</section>"#
        );
    }
    if !scores.is_empty() {
        scores = format!(r#"<div class="scores">{scores}</div>"#);
    }
    (scores, excerpts)
}

#[test]
fn review_content_and_backdrop_are_validated() {
    let mut props = serde_json::json!({"poster_path":"/cover.jpg","backdrop_path":"/cover.jpg","tmdb_rating":8.6,"tmdb_reviews":["Ada\n<script>"]});
    assert!(backdrop(&props).is_empty());
    props["backdrop_path"] = "/scene.jpg".into();
    assert!(backdrop(&props).contains("/backdrops/scene.jpg"));
    let (scores, text) = reviews(&props);
    assert!(scores.contains("8.6/10"));
    assert!(text.contains("&lt;script&gt;"));
}

pub(super) fn credits(props: &serde_json::Value) -> String {
    struct Person {
        name: String,
        role: String,
        photo: Option<String>,
        initial: String,
    }
    struct Group {
        label: &'static str,
        people: Vec<Person>,
    }
    #[derive(Template)]
    #[template(path = "credits.html")]
    struct Credits {
        groups: [Group; 2],
    }
    let mut groups = ["Cast", "Crew"].map(|label| Group {
        label,
        people: Vec::new(),
    });
    for entry in props["tmdb_credits"].as_array().into_iter().flatten() {
        type Credit = (String, String, Option<String>, Option<String>);
        let Some((kind, name, role, photo)) = entry
            .as_str()
            .and_then(|s| serde_json::from_str::<Credit>(s).ok())
        else {
            continue;
        };
        let group = match kind.as_str() {
            "cast" => &mut groups[0],
            "crew" => &mut groups[1],
            _ => continue,
        };
        group.people.push(Person {
            initial: name.chars().take(1).collect(),
            name,
            role: role.unwrap_or_default(),
            photo: photo.and_then(|path| {
                path.strip_prefix('/')
                    .filter(|file| posters::validate_filename(file).is_some())
                    .map(str::to_owned)
            }),
        });
    }
    if groups.iter().all(|g| g.people.is_empty()) {
        return String::new();
    }
    Credits { groups }.render().expect("render credits")
}

#[test]
fn credits_escape_names_and_validate_images() {
    let html = credits(
        &serde_json::json!({"tmdb_credits":[r#"["cast","A & B","Hero","/actor.jpg"]"#,r#"["crew","Director","Film","/../bad.jpg"]"#]}),
    );
    assert!(html.contains("A &#38; B") && html.contains("/posters/actor.jpg"));
    assert!(html.contains("Crew") && !html.contains("bad.jpg"));
    assert!(html.contains("data-island=\"carousel\""));
    assert!(credits(&serde_json::json!({})).is_empty());
}
