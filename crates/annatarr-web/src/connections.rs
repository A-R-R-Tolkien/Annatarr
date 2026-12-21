//! Authenticated, script-free connection management. Keys are write-only.
use super::*;
use annatarr_core::api::service::connections::Spec;
use annatarr_core::importer::{ClientOptions, Method};
use axum::http::Uri;

fn editor(s: &Spec, editing: bool, csrf: &str) -> String {
    let sab = s.kind == "sabnzbd";
    let path = if sab {
        "/download-clients"
    } else {
        "/indexers"
    };
    let name = escape_html(&s.name);
    let url = escape_html(&s.url);
    let category = escape_html(&s.category);
    let kind = escape_html(&s.kind);
    let checked = if s.enabled { " checked" } else { "" };
    let readonly = if editing || sab { " readonly" } else { "" };
    let hint = if editing {
        "Leave blank to keep the saved key."
    } else if sab {
        "Use the full API Key from SABnzbd → Config → General."
    } else {
        "Leave blank for public indexers."
    };
    let label = if sab {
        "Base URL"
    } else {
        "HTTPS API endpoint"
    };
    let cat = if sab {
        "SABnzbd category (optional)"
    } else {
        "Category IDs (optional, comma-separated)"
    };
    let placeholder = if sab {
        "http://localhost:8080"
    } else {
        "https://example.org/api"
    };
    let required = if sab && !editing { " required" } else { "" };
    let mut form = format!(
        r#"<form class="connection" method="post" action="{path}">
        <input type="hidden" name="_csrf" value="{csrf}">
        <input type="hidden" name="kind" value="{kind}">
        <input type="hidden" name="editing" value="{editing}">
        <label>Name<input name="name" required maxlength="100" value="{name}"{readonly}></label>
        <label>{label}<input name="url" type="url" required placeholder="{placeholder}" value="{url}"></label>
        <label>API key<input type="password" name="key" autocomplete="new-password"{required}><small>{hint}</small></label>
        <label>{cat}<input name="category" maxlength="128" value="{category}"></label>
        <label>Poll interval in seconds<input name="interval" type="number" min="1" max="86400" required value="{}"></label>"#,
        s.interval
    );
    if sab {
        form.push_str(r#"<details><summary>Advanced import settings</summary><small>Applies when imports are enabled in the daemon configuration.</small><label>Method<select name="import_method">"#);
        for (value, label, method) in [
            ("", "Use configuration (automatic by default)", None),
            ("auto", "Automatic (move)", Some(Method::Auto)),
            ("move", "Move", Some(Method::Move)),
            ("hardlink", "Hardlink", Some(Method::Hardlink)),
            ("copy", "Copy", Some(Method::Copy)),
        ] {
            let selected = if s.import_options.method == method {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                form,
                r#"<option value="{value}"{selected}>{label}</option>"#
            );
        }
        form.push_str(r#"</select></label><label>After import<select name="import_cleanup">"#);
        for (value, label, cleanup) in [
            ("", "Use configuration or method default", None),
            ("false", "Keep originals", Some(false)),
            ("true", "Remove verified originals", Some(true)),
        ] {
            let selected = if s.import_options.cleanup == cleanup {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                form,
                r#"<option value="{value}"{selected}>{label}</option>"#
            );
        }
        form.push_str("</select></label></details>");
    }
    if !sab {
        let _ = write!(
            form,
            r#"<label>Priority (lowest first)<input type="number" min="1" max="255" name="priority" required value="{}"></label>"#,
            s.priority
        );
    }
    let _ = write!(
        form,
        r#"<label class="switch"><input type="checkbox" name="enabled"{checked}> Enabled</label>
        <div class="connection-actions"><button name="action" value="save">Save</button>
        <button name="action" value="test" class="secondary">Test connection</button></div></form>"#
    );
    if editing {
        let _ = write!(
            form,
            r#"<details><summary>Remove connection</summary><form method="post" action="{path}">
        <input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="name" value="{name}">
        <button class="danger" name="action" value="remove">Remove {name} and saved key</button></form></details>"#
        );
    }
    form
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    uri: Uri,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(list) = state.api.connections(&ConnectionRequest::List).await else {
        return action_failed();
    };
    let sab = uri.path() == "/download-clients";
    let title = if sab { "Download Clients" } else { "Indexers" };
    let csrf = escape_html(&sess.csrf_token);
    let mut html = format!("<h1>{title}</h1>");
    match q.get("result").map(String::as_str) {
        Some("saved") => html += "<p role=status>Connection saved.</p>",
        Some("removed") => html += "<p role=status>Connection removed.</p>",
        _ => {}
    }
    if sab {
        html += "<p>Enter the URL as seen by the Annatarr daemon. Include any reverse proxy path. Use HTTPS for remote servers.</p>";
        if state.api.health().await.is_ok_and(|h| h.dry_run) {
            html += "<p><strong>Dry run is on.</strong> You can test the connection. Set app.dry_run to false in the daemon configuration and restart to send downloads.</p>";
        }
    } else {
        html += r#"<p>Annatarr tests enabled indexers when you save. Search is available without a media plugin.</p>
        <nav class="connection-actions"><a href="/indexers?add=nzbgeek">+ NZBGeek</a><a href="/indexers?add=newznab">+ Newznab</a><a href="/indexers?add=torznab">+ Torznab</a></nav>"#;
    }
    let mut has_sab = false;
    for (name, kind) in list.external {
        if sab != matches!(kind.as_str(), "sabnzbd" | "qbittorrent") {
            continue;
        }
        has_sab |= kind == "sabnzbd";
        let _ = write!(
            html,
            "<p><strong>{}</strong> · {} · Managed in the configuration file</p>",
            escape_html(&name),
            escape_html(&kind)
        );
    }
    let preset = if sab {
        (!has_sab && !list.managed.iter().any(|s| s.kind == "sabnzbd")).then_some("sabnzbd")
    } else {
        q.get("add").map(String::as_str)
    };
    if let Some(p @ ("nzbgeek" | "newznab" | "torznab" | "sabnzbd")) = preset {
        let (name, url, kind) = match p {
            "sabnzbd" => ("SABnzbd", "http://localhost:8080", "sabnzbd"),
            "nzbgeek" => ("NZBGeek", "https://api.nzbgeek.info/api", "newznab"),
            _ => ("", "", p),
        };
        let s = Spec {
            name: name.into(),
            url: url.into(),
            kind: kind.into(),
            import_options: Default::default(),
            interval: if sab { 30 } else { 900 },
            priority: 10,
            category: String::new(),
            enabled: true,
        };
        let _ = write!(
            html,
            r#"<section class="card"><h2>Add {}</h2>{}</section>"#,
            if name.is_empty() { kind } else { name },
            editor(&s, false, &csrf)
        );
    }
    for s in list.managed.iter().filter(|s| sab == (s.kind == "sabnzbd")) {
        let _ = write!(
            html,
            r#"<details class="card"><summary><strong>{}</strong> · {} · {}</summary>{}</details>"#,
            escape_html(&s.name),
            escape_html(&s.kind),
            if s.enabled { "Enabled" } else { "Disabled" },
            editor(s, true, &csrf)
        );
    }
    if !sab {
        html += &definitions_panel(&state, &sess).await;
    }
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, title, &html).await,
    )
}

pub(super) async fn save(
    State(state): State<WebState>,
    headers: HeaderMap,
    uri: Uri,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let field = |k: &str| form_value(&fields, k).unwrap_or_default().trim().to_owned();
    let sab = uri.path() == "/download-clients";
    let name = field("name");
    let action = field("action");
    if sab != (name == "SABnzbd") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let editing = field("editing") == "true";
    let spec = Spec {
        name,
        kind: field("kind"),
        url: field("url"),
        category: field("category"),
        priority: if sab {
            10
        } else {
            field("priority").parse().unwrap_or(0)
        },
        import_options: ClientOptions {
            method: match field("import_method").as_str() {
                "auto" => Some(Method::Auto),
                "move" => Some(Method::Move),
                "copy" => Some(Method::Copy),
                "hardlink" => Some(Method::Hardlink),
                _ => None,
            },
            cleanup: field("import_cleanup").parse().ok(),
        },
        interval: field("interval").parse().unwrap_or(0),
        enabled: field("enabled") == "on",
    };
    let req = match action.as_str() {
        "test" => ConnectionRequest::Test {
            spec: spec.clone(),
            key: field("key"),
            editing,
        },
        "save" => ConnectionRequest::Save {
            spec: spec.clone(),
            key: field("key"),
            editing,
        },
        "remove" => ConnectionRequest::Remove {
            name: spec.name.clone(),
        },
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let Ok(reply) = state.api.connections(&req).await else {
        return action_failed();
    };
    if reply.success && action != "test" {
        return Redirect::to(&format!(
            "{}?result={}",
            uri.path(),
            if action == "remove" {
                "removed"
            } else {
                "saved"
            }
        ))
        .into_response();
    }
    let mut html = format!(
        r#"<section class="card"><h2 role="status">{}</h2><p><a href="{}">Back to settings</a></p>"#,
        escape_html(&reply.message),
        uri.path()
    );
    if !reply.categories.is_empty() {
        html += "<details><summary>Available categories</summary><ul>";
        for (id, name) in reply.categories {
            let _ = write!(
                html,
                "<li>{} · {}</li>",
                escape_html(&id),
                escape_html(&name)
            );
        }
        html += "</ul></details>";
    }
    if action != "remove" {
        html += "<p>Re-enter any new API key before saving. Saved keys stay hidden.</p>";
        html += &editor(&spec, editing, &escape_html(&sess.csrf_token));
    }
    html += "</section>";
    security_headers_html(
        if reply.success {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        render_layout(
            &state,
            &sess,
            if sab { "Download Clients" } else { "Indexers" },
            &html,
        )
        .await,
    )
}
