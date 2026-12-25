//! Authenticated, script-free connection management. Keys are write-only.
use super::*;
use annatarr_core::api::service::connections::Spec;
use annatarr_core::importer::{ClientOptions, Method};
use axum::http::Uri;

fn is_client(kind: &str) -> bool {
    matches!(kind, "sabnzbd" | "qbittorrent")
}

fn humanize_kind(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "sabnzbd" => "SABnzbd".to_owned(),
        "qbittorrent" => "qBittorrent".to_owned(),
        "torznab" => "Torznab".to_owned(),
        "newznab" => "Newznab".to_owned(),
        "rss" => "RSS".to_owned(),
        _ => kind.to_owned(),
    }
}

struct SelectOption<'a> {
    value: &'a str,
    label: &'a str,
    selected: bool,
}

#[derive(Template)]
#[template(path = "connection-editor.html")]
struct ConnectionEditorTemplate<'a> {
    path: &'a str,
    csrf: &'a str,
    kind: &'a str,
    editing: bool,
    name: &'a str,
    readonly: bool,
    url_label: &'a str,
    placeholder: &'a str,
    url: &'a str,
    is_qbit: bool,
    username: &'a str,
    is_rss: bool,
    key_label: &'a str,
    key_required: bool,
    key_hint: &'a str,
    cat_label: &'a str,
    category: &'a str,
    interval: u32,
    is_client: bool,
    method_options: Vec<SelectOption<'a>>,
    cleanup_options: Vec<SelectOption<'a>>,
    priority: u8,
    enabled: bool,
}

struct ManagedConnectionView<'a> {
    name: &'a str,
    kind: String,
    enabled: bool,
    editor_html: String,
}

#[derive(Template)]
#[template(path = "connections.html")]
struct ConnectionsPageTemplate<'a> {
    title: &'a str,
    status_message: Option<&'a str>,
    clients_page: bool,
    dry_run: bool,
    add_links: Vec<(&'a str, &'a str)>,
    presets: &'a [annatarr_core::indexers::Preset],
    external: Vec<(String, String)>,
    preset_editor: Option<(String, String)>,
    managed: Vec<ManagedConnectionView<'a>>,
    definitions_html: Option<String>,
}

#[derive(Template)]
#[template(path = "connection-result.html")]
struct ConnectionResultTemplate<'a> {
    title: &'a str,
    back_label: &'a str,
    message: &'a str,
    path: &'a str,
    categories: Vec<(String, String)>,
    editor_html: Option<String>,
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
    let url_label = if client {
        "Base URL"
    } else if rss {
        "HTTPS feed URL"
    } else {
        "HTTPS API endpoint"
    };
    let placeholder = if sab || qbit {
        "http://localhost:8080"
    } else if rss {
        "https://example.org/rss"
    } else {
        "https://example.org/api"
    };
    let key_label = if qbit { "Password" } else { "API key" };
    let key_hint = if editing {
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
    let cat_label = if sab {
        "SABnzbd category (optional)"
    } else {
        "Category IDs (optional, comma-separated)"
    };
    let auto_label = if qbit {
        "Automatic (hardlink)"
    } else {
        "Automatic (move)"
    };
    let method_options = if client {
        [
            ("", "Use configuration (automatic by default)", None),
            ("auto", auto_label, Some(Method::Auto)),
            ("move", "Move", Some(Method::Move)),
            ("hardlink", "Hardlink", Some(Method::Hardlink)),
            ("copy", "Copy", Some(Method::Copy)),
        ]
        .into_iter()
        .map(|(value, label, method)| SelectOption {
            value,
            label,
            selected: s.import_options.method == method,
        })
        .collect()
    } else {
        Vec::new()
    };
    let cleanup_options = if client {
        [
            ("", "Use configuration or method default", None),
            ("false", "Keep originals", Some(false)),
            ("true", "Remove verified originals", Some(true)),
        ]
        .into_iter()
        .map(|(value, label, cleanup)| SelectOption {
            value,
            label,
            selected: s.import_options.cleanup == cleanup,
        })
        .collect()
    } else {
        Vec::new()
    };
    ConnectionEditorTemplate {
        path,
        csrf,
        kind: &s.kind,
        editing,
        name: &s.name,
        readonly: editing || client,
        url_label,
        placeholder,
        url: &s.url,
        is_qbit: qbit,
        username: &s.username,
        is_rss: rss,
        key_label,
        key_required: client && !editing,
        key_hint,
        cat_label,
        category: &s.category,
        interval: s.interval,
        is_client: client,
        method_options,
        cleanup_options,
        priority: s.priority,
        enabled: s.enabled,
    }
    .render()
    .expect("render connection editor")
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
    let status_message = match q.get("result").map(String::as_str) {
        Some("saved") => Some("Connection saved."),
        Some("removed") => Some("Connection removed."),
        _ => None,
    };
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

    let (dry_run, add_links) = if clients_page {
        let dry_run = state.api.health().await.is_ok_and(|h| h.dry_run);
        let mut links = Vec::new();
        if !has_sab {
            links.push(("/download-clients?add=sabnzbd", "+ SABnzbd"));
        }
        if !has_qbit {
            links.push(("/download-clients?add=qbittorrent", "+ qBittorrent"));
        }
        (dry_run, links)
    } else {
        (false, Vec::new())
    };
    let external = list
        .external
        .into_iter()
        .filter(|(_, kind)| clients_page == is_client(kind))
        .map(|(name, kind)| (name, humanize_kind(&kind)))
        .collect();
    let preset = q.get("add").map(String::as_str).or_else(|| {
        if clients_page && !has_sab {
            Some("sabnzbd")
        } else {
            None
        }
    });
    let preset_editor = preset.and_then(|p| {
        let (name, url, kind, username, interval) = match p {
            "sabnzbd" if clients_page && !has_sab => {
                ("SABnzbd", "http://localhost:8080", "sabnzbd", "", 30)
            }
            "qbittorrent" if clients_page && !has_qbit => (
                "qBittorrent",
                "http://localhost:8080",
                "qbittorrent",
                "admin",
                30,
            ),
            "rss" if !clients_page => ("", "", p, "", 900),
            _ if !clients_page => {
                let def = list.presets.iter().find(|def| def.id == p)?;
                let name = if def.endpoint.is_some() {
                    def.name.as_str()
                } else {
                    ""
                };
                (
                    name,
                    def.endpoint.as_deref().unwrap_or_default(),
                    def.kind.as_str(),
                    "",
                    def.poll_interval_secs,
                )
            }
            _ => return None,
        };
        let s = Spec {
            name: name.into(),
            url: url.into(),
            username: username.into(),
            kind: kind.into(),
            import_options: Default::default(),
            interval,
            priority: 10,
            category: String::new(),
            enabled: true,
        };
        let heading = if name.is_empty() { kind } else { name };
        Some((heading.to_owned(), editor(&s, false, &sess.csrf_token)))
    });
    let managed = list
        .managed
        .iter()
        .filter(|s| clients_page == is_client(&s.kind))
        .map(|s| ManagedConnectionView {
            name: &s.name,
            kind: humanize_kind(&s.kind),
            enabled: s.enabled,
            editor_html: editor(s, true, &sess.csrf_token),
        })
        .collect();
    let definitions_html = if !clients_page {
        Some(definitions_panel(&state, &sess).await)
    } else {
        None
    };
    let html = ConnectionsPageTemplate {
        title,
        status_message,
        clients_page,
        dry_run,
        add_links,
        presets: &list.presets,
        external,
        preset_editor,
        managed,
        definitions_html,
    }
    .render()
    .expect("render connections page");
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
    let raw_key = if kind == "qbittorrent" {
        form_value(&fields, "key").unwrap_or_default().to_owned()
    } else {
        field("key")
    };
    let req = match action.as_str() {
        "test" => ConnectionRequest::Test {
            spec: spec.clone(),
            key: raw_key,
            editing,
        },
        "save" => ConnectionRequest::Save {
            spec: spec.clone(),
            key: raw_key,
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
    let (title, back_label) = if clients_page {
        ("Download Clients", "Back to Download Clients")
    } else {
        ("Indexers", "Back to Indexers")
    };
    let html = ConnectionResultTemplate {
        title,
        back_label,
        message: &reply.message,
        path: uri.path(),
        categories: reply.categories,
        editor_html: (action != "remove").then(|| editor(&spec, editing, &sess.csrf_token)),
    }
    .render()
    .expect("render connection result");
    security_headers_html(
        if reply.success {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        render_layout(&state, &sess, title, &html).await,
    )
}
