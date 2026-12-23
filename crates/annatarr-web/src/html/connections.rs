//! Authenticated, script-free connection management. Keys are write-only.
use super::*;
use annatarr_core::api::service::connections::Spec;
use annatarr_core::importer::{ClientOptions, Method};
use axum::http::Uri;

fn is_client(kind: &str) -> bool {
    matches!(kind, "sabnzbd" | "qbittorrent")
}

fn editor(s: &Spec, editing: bool, csrf: &str) -> String {
    let sab = s.kind == "sabnzbd";
    let qbit = s.kind == "qbittorrent";
    let client = is_client(&s.kind);
    let rss = s.kind == "rss";
    let path = if client {
        "/download-clients"
    } else {
        "/indexers"
    };
    let name = escape_html(&s.name);
    let url = escape_html(&s.url);
    let username = escape_html(&s.username);
    let category = escape_html(&s.category);
    let kind = escape_html(&s.kind);
    let checked = if s.enabled { " checked" } else { "" };
    let readonly = if editing || client { " readonly" } else { "" };
    let label = if client {
        "Base URL"
    } else if rss {
        "HTTPS feed URL"
    } else {
        "HTTPS API endpoint"
    };
    let placeholder = if sab {
        "http://localhost:8080"
    } else if qbit {
        "http://localhost:8080"
    } else if rss {
        "https://example.org/rss"
    } else {
        "https://example.org/api"
    };
    let mut form = format!(
        r#"<form class="connection" method="post" action="{path}">
        <input type="hidden" name="_csrf" value="{csrf}">
        <input type="hidden" name="kind" value="{kind}">
        <input type="hidden" name="editing" value="{editing}">
        <label>Name<input name="name" required maxlength="100" value="{name}"{readonly}></label>
        <label>{label}<input name="url" type="url" required placeholder="{placeholder}" value="{url}"></label>"#
    );
    if qbit {
        let _ = write!(
            form,
            r#"<label>Username<input name="username" required maxlength="128" value="{username}"></label>"#
        );
    }
    if !rss {
        let key_label = if qbit { "Password" } else { "API key" };
        let hint = if editing {
            if qbit {
                "Leave blank to keep the saved password."
            } else {
                "Leave blank to keep the saved key."
            }
        } else if sab {
            "Use the full API Key from SABnzbd → Config → General."
        } else if qbit {
            "qBittorrent WebUI password."
        } else {
            "Leave blank for public indexers."
        };
        let required = if client && !editing { " required" } else { "" };
        let _ = write!(
            form,
            r#"<label>{key_label}<input type="password" name="key" autocomplete="new-password"{required}><small>{hint}</small></label>"#
        );
    }
    if !qbit && !rss {
        let cat = if sab {
            "SABnzbd category (optional)"
        } else {
            "Category IDs (optional, comma-separated)"
        };
        let _ = write!(
            form,
            r#"<label>{cat}<input name="category" maxlength="128" value="{category}"></label>"#
        );
    }
    let _ = write!(
        form,
        r#"<label>Poll interval in seconds<input name="interval" type="number" min="1" max="86400" required value="{}"></label>"#,
        s.interval
    );
    if client {
        let auto_label = if qbit {
            "Automatic (hardlink)"
        } else {
            "Automatic (move)"
        };
        form.push_str(r#"<details><summary>Advanced import settings</summary><small>Applies when imports are enabled in Settings and imports.download_root is set in config.toml.</small><label>Method<select name="import_method">"#);
        for (value, label, method) in [
            ("", "Use configuration (automatic by default)", None),
            ("auto", auto_label, Some(Method::Auto)),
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
    } else if rss {
        form.push_str(r#"<input type="hidden" name="priority" value="10">"#);
    } else {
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
        <input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="name" value="{name}"><input type="hidden" name="kind" value="{kind}">
        <button class="danger" name="action" value="remove">Remove {name} and saved credentials</button></form></details>"#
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
    let clients_page = uri.path() == "/download-clients";
    let title = if clients_page {
        "Download Clients"
    } else {
        "Indexers"
    };
    let csrf = escape_html(&sess.csrf_token);
    let mut html = format!("<h1>{title}</h1>");
    match q.get("result").map(String::as_str) {
        Some("saved") => html += "<p role=status>Connection saved.</p>",
        Some("removed") => html += "<p role=status>Connection removed.</p>",
        _ => {}
    }
    let mut has_sab = false;
    let mut has_qbit = false;
    for (_, kind) in &list.external {
        if clients_page != is_client(kind) {
            continue;
        }
        has_sab |= kind == "sabnzbd";
        has_qbit |= kind == "qbittorrent";
    }
    has_sab |= list.managed.iter().any(|s| s.kind == "sabnzbd");
    has_qbit |= list.managed.iter().any(|s| s.kind == "qbittorrent");

    if clients_page {
        html += "<p>Enter the URL as seen by the Annatarr daemon. Include any reverse proxy path. Use HTTPS for remote servers.</p>";
        if state.api.health().await.is_ok_and(|h| h.dry_run) {
            html += r#"<p><strong>Dry run is on.</strong> You can test connections. Disable Dry run in <a href="/settings">Settings</a> to send downloads.</p>"#;
        }
        let mut add_links = String::new();
        if !has_sab {
            add_links += r#"<a href="/download-clients?add=sabnzbd">+ SABnzbd</a>"#;
        }
        if !has_qbit {
            add_links += r#"<a href="/download-clients?add=qbittorrent">+ qBittorrent</a>"#;
        }
        if !add_links.is_empty() {
            let _ = write!(html, r#"<nav class="connection-actions">{add_links}</nav>"#);
        }
    } else {
        html += r#"<p>Annatarr tests enabled indexers and RSS feeds when you save. Search is available without a media plugin.</p>
        <nav class="connection-actions"><a href="/indexers?add=nzbgeek">+ NZBGeek</a><a href="/indexers?add=newznab">+ Newznab</a><a href="/indexers?add=torznab">+ Torznab</a><a href="/indexers?add=rss">+ RSS / Atom feed</a></nav>"#;
    }
    for (name, kind) in list.external {
        if clients_page != is_client(&kind) {
            continue;
        }
        let _ = write!(
            html,
            "<p><strong>{}</strong> · {} · Managed in the configuration file</p>",
            escape_html(&name),
            escape_html(&kind)
        );
    }
    let preset = q.get("add").map(String::as_str).or_else(|| {
        if clients_page && !has_sab {
            Some("sabnzbd")
        } else {
            None
        }
    });
    if let Some(p @ ("nzbgeek" | "newznab" | "torznab" | "rss" | "sabnzbd" | "qbittorrent")) =
        preset
        && (clients_page == is_client(p))
        && !(p == "sabnzbd" && has_sab)
        && !(p == "qbittorrent" && has_qbit)
    {
        let (name, url, kind, username) = match p {
            "sabnzbd" => ("SABnzbd", "http://localhost:8080", "sabnzbd", ""),
            "qbittorrent" => ("qBittorrent", "http://localhost:8080", "qbittorrent", "admin"),
            "nzbgeek" => ("NZBGeek", "https://api.nzbgeek.info/api", "newznab", ""),
            _ => ("", "", p, ""),
        };
        let s = Spec {
            name: name.into(),
            url: url.into(),
            username: username.into(),
            kind: kind.into(),
            import_options: Default::default(),
            interval: if clients_page { 30 } else { 900 },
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
    for s in list.managed.iter().filter(|s| clients_page == is_client(&s.kind)) {
        let _ = write!(
            html,
            r#"<details class="card"><summary><strong>{}</strong> · {} · {}</summary>{}</details>"#,
            escape_html(&s.name),
            escape_html(&s.kind),
            if s.enabled { "Enabled" } else { "Disabled" },
            editor(s, true, &csrf)
        );
    }
    if !clients_page {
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
    let clients_page = uri.path() == "/download-clients";
    let kind = field("kind");
    let name = field("name");
    let action = field("action");
    let is_remove = action == "remove";
    if is_remove && kind.is_empty() {
        // Fallback for forms without kind field.
        if clients_page != matches!(name.as_str(), "SABnzbd" | "qBittorrent") {
            return StatusCode::BAD_REQUEST.into_response();
        }
    } else if clients_page != is_client(&kind) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let editing = field("editing") == "true";
    let spec = Spec {
        name,
        kind: kind.clone(),
        url: field("url"),
        username: field("username"),
        category: field("category"),
        priority: if clients_page || kind == "rss" {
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
        html += "<p>Re-enter any new credentials before saving. Saved credentials stay hidden.</p>";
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
            if clients_page {
                "Download Clients"
            } else {
                "Indexers"
            },
            &html,
        )
        .await,
    )
}
