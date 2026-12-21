//! Shared page shell and plugin-driven dashboard.
use super::*;

pub(super) fn icon(key: &str) -> String {
    let d = match key {
        "refresh" => "M20 10a8 8 0 1 0-2 8M20 4v6h-6",
        "edit" => "M4 16 17 3l4 4L8 20l-5 1zM14 6l4 4",
        "trash" => "M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7M14 10v7",
        "bookmark" => "M5 3h14v18l-7-5-7 5z",
        "expand" => "M6 8l6-6 6 6M6 16l6 6 6-6",
        "home" => "M3 10 12 3l9 7v10H15v-6H9v6H3z",
        "film" => "M2 4h20v16H2z M6 4v16M18 4v16M2 9h4M2 15h4M18 9h4M18 15h4M6 12h12",
        "tv" => "M2 4h20v13H2z M12 17v3M8 20h8",
        "music" => "M9 18V5l12-3v13M9 18a3 3 0 1 1-3-3h3M21 15a3 3 0 1 1-3-3h3",
        "book" => "M12 6Q8 2 2 4v15q6-2 10 2 4-4 10-2V4q-6-2-10 2v15",
        "download" => "M12 3v12m-5-5 5 5 5-5M3 15v5h18v-5",
        "disk" => "M4 6a8 3 0 1 0 16 0 8 3 0 1 0-16 0v12a8 3 0 0 0 16 0V6M4 12a8 3 0 0 0 16 0",
        "plus" => "M12 4v16M4 12h16",
        "arrow" => "M3 12h17m-6-6 6 6-6 6",
        "clock" => "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 7v5l3 2",
        "compass" => "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M16 8l-2 6-6 2 2-6z",
        "search" => "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0m-2 5 6 6",
        "settings" => {
            "M3 6h4m4 0h10M3 12h10m4 0h4M3 18h4m4 0h10M7 4h4v4H7zM13 10h4v4h-4zM7 16h4v4H7z"
        }
        "folder" => "M2 5h8l2 3h10v12H2zM2 11h20",
        "calendar" => "M3 5h18v16H3zM7 3v4M17 3v4M3 10h18M7 14h2M11 14h2M15 14h2M7 17h2M11 17h2",
        "warning" => "M12 3 2 21h20zM12 9v5m0 3v.2",
        "pulse" => "M2 12h5l3-8 4 16 3-8h5",
        "exit" => "M10 4H4v16h6m-1-8h12m-5-5 5 5-5 5",
        "menu" => "M3 5h18M3 12h18M3 19h18",
        _ => "M4 4v16M9 4v16M14 4l6 16",
    };
    format!(
        r#"<svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" stroke-linecap="round"><path d="{d}"/></svg>"#
    )
}

fn link(href: &str, symbol: &str, label: &str, count: Option<i64>, active: bool) -> String {
    let attr = if active {
        r#" aria-current="page""#
    } else {
        ""
    };
    let number = count.map(|v| format!("<b>{v}</b>")).unwrap_or_default();
    format!(
        r#"<a href="{href}"{attr}>{}{}{number}</a>"#,
        icon(symbol),
        escape_html(label)
    )
}

pub(super) fn shell(
    sess: &SessionEntry,
    title: &str,
    body: &str,
    plugins: &[LoadedPlugin],
    summary: Option<&LibrarySummary>,
) -> String {
    let mut nav = link("/", "home", "Dashboard", None, title == "Dashboard");
    #[cfg(feature = "search")]
    nav.push_str(&link(
        "/search",
        "search",
        "Search",
        None,
        title == "Search",
    ));
    if summary.is_some_and(|s| s.has_discovery) {
        nav.push_str(&link(
            "/discover",
            "compass",
            "Discover",
            None,
            title == "Discover",
        ));
    }
    nav.push_str(&link(
        "/calendar",
        "calendar",
        "Calendar",
        None,
        title == "Calendar",
    ));
    if !plugins.is_empty() {
        let _ = write!(
            nav,
            "<details open><summary>{}Library</summary>",
            icon("folder")
        );
        for p in &catalog::project(plugins, summary) {
            nav.push_str(&link(
                &format!("/library/{}", escape_html(&p.name)),
                &p.schema.ui.icon,
                &p.schema.display_name,
                summary.map(|s| s.counts.get(&p.name).copied().unwrap_or(0)),
                title == p.schema.display_name,
            ));
        }
        nav.push_str(r#"<a href="/libraries#new-library">+ Add library</a></details>"#);
    }
    if summary.is_some_and(|s| s.has_seerr) {
        nav.push_str(&link(
            "/requests",
            "bookmark",
            "Requests",
            None,
            title == "Requests",
        ));
    }
    for (group, symbol, entries) in [
        (
            "Activity",
            "clock",
            &[
                ("Queue", "/queue", "Queue"),
                ("History", "/grabs", "Grabs"),
                ("Blocklist", "", ""),
                ("Candidates", "/candidates", "Candidates"),
            ][..],
        ),
        (
            "Wanted",
            "warning",
            &[("Missing", "/missing", "Missing"), ("Cutoff Unmet", "", "")],
        ),
        (
            "Settings",
            "settings",
            &[
                ("Libraries", "/libraries", "Libraries"),
                ("Profiles", "", ""),
                ("Quality", "", ""),
                ("Custom Formats", "", ""),
                ("Indexers", "/indexers", "Indexers"),
                ("Download Clients", "/download-clients", "Download Clients"),
                ("Import Lists", "", ""),
                ("Connect", "", ""),
                ("Metadata", "/metadata", "Metadata"),
                ("Metadata Source", "/metadata#providers", ""),
                ("Tags", "", ""),
                ("General", "", ""),
                ("UI", "", ""),
                ("Plugin settings", "/settings", "Plugin settings"),
            ],
        ),
        (
            "System",
            "tv",
            &[
                ("Status", "/system/status", "System status"),
                ("Tasks", "", ""),
                ("Backup", "", ""),
                ("Updates", "", ""),
                ("Events", "/file-events", "File Events"),
                ("Log Files", "", ""),
            ],
        ),
    ] {
        let open = if entries.iter().any(|entry| entry.2 == title) {
            " open"
        } else {
            ""
        };
        let _ = write!(
            nav,
            "<details{open}><summary>{}{group}</summary>",
            icon(symbol)
        );
        for &(label, href, page) in entries {
            if href.is_empty() {
                let _ = write!(
                    nav,
                    r#"<span aria-disabled="true" title="Unavailable in the web UI">{label}</span>"#
                );
                continue;
            }
            let current = if title == page {
                r#" aria-current="page""#
            } else {
                ""
            };
            let _ = write!(nav, r#"<a href="{href}"{current}>{label}"#);
            if href == "/queue"
                && let Some(stats) = summary
            {
                let _ = write!(nav, "<b>{}</b>", stats.downloads);
            }
            nav.push_str("</a>");
        }
        nav.push_str("</details>");
    }
    let initials = escape_html(
        &sess
            .username
            .chars()
            .take(2)
            .collect::<String>()
            .to_uppercase(),
    );
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{} - Annatarr</title><link rel="stylesheet" href="/static/style.css"></head>
<body class="app"><aside><div class="brand"><a href="/"><img src="/static/annatarr.png" width="2172" height="724" alt="Annatarr"></a><label for="menu">{menu} Menu</label></div>
<input id="menu" type="checkbox" aria-label="Toggle navigation"><nav>{nav}</nav>
<footer><span class="avatar">{initials}</span><strong>{}</strong><form method="post" action="/logout"><input type="hidden" name="_csrf" value="{}"><button aria-label="Sign out" title="Sign out">{exit}</button></form></footer>
</aside><main>{body}</main></body></html>"#,
        escape_html(title),
        escape_html(&sess.username),
        escape_html(&sess.csrf_token),
        menu = icon("menu"),
        exit = icon("exit")
    )
}

fn metric(href: &str, symbol: &str, label: &str, value: &str, note: &str) -> String {
    format!(
        r#"<a class="metric" href="{href}"><strong>{}{}</strong><b>{value}</b><small>{note}</small></a>"#,
        icon(symbol),
        escape_html(label)
    )
}

pub(super) async fn page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let api = &state.api;
    let (schemas, summary, items) = tokio::join!(api.schemas(), api.summary(), api.recent());
    let mut plugins = schemas.unwrap_or_default();
    plugins.sort_by_key(|p| p.schema.display_name.to_lowercase());
    let summary = summary.ok();
    let mut metrics = String::new();
    let paths = items.as_deref().map(detail_paths).unwrap_or_default();
    let mut shelves = String::new();
    for p in &catalog::project(&plugins, summary.as_ref()) {
        let label = escape_html(&p.schema.display_name);
        let url = format!("/library/{}", escape_html(&p.name));
        let count = summary
            .as_ref()
            .map(|s| s.counts.get(&p.name).unwrap_or(&0).to_string())
            .unwrap_or("—".into());
        metrics.push_str(&metric(
            &url,
            &p.schema.ui.icon,
            &p.schema.display_name,
            &count,
            "Tracked titles",
        ));
        let mut tiles = String::new();
        if let Ok(rows) = &items {
            for item in rows.iter().filter(|v| v.library_slug == p.name) {
                let title = escape_html(&item.title);
                let _ = write!(
                    tiles,
                    r#"<a href="{}" class="poster">{}<strong>{title}</strong></a>"#,
                    paths[&item.id],
                    artwork(item)
                );
            }
        }
        if !tiles.is_empty() {
            let _ = write!(
                shelves,
                r#"<section><div class="section-head"><h2>Recently added · {label}</h2><a href="{url}">View all {}</a></div><div class="shelf">{tiles}</div></section>"#,
                icon("arrow")
            );
        }
    }
    let downloads = summary
        .as_ref()
        .map(|s| s.downloads.to_string())
        .unwrap_or("—".into());
    let size = summary
        .as_ref()
        .map(|s| format_bytes(s.bytes))
        .unwrap_or("—".into());
    metrics.push_str(&metric(
        "/queue",
        "download",
        "Downloads",
        &downloads,
        "Active grabs",
    ));
    metrics.push_str(&metric(
        "/libraries",
        "disk",
        "Storage",
        &size,
        "Observed media files",
    ));
    let discover = if summary.as_ref().is_some_and(|s| s.has_discovery) {
        r#"<a class="add-link" href="/discover">Discover</a>"#
    } else {
        ""
    };
    if shelves.is_empty() {
        let note = if plugins.is_empty() {
            "No plugins are active. Enable a plugin in the configuration and restart Annatarr to start tracking media."
        } else if items.is_err() {
            "Could not load your library."
        } else {
            "Add a title or import a library to see your recent media here."
        };
        shelves =
            format!(r#"<section class="card"><h2>Recently added</h2><p>{note}</p></section>"#);
    }
    let body = format!(
        r##"<div class="dashboard"><div class="welcome"><div><h1>Welcome to Annatarr</h1><p>Your personal media management system</p></div>{discover}</div>
    <div class="metrics">{metrics}</div>
    {shelves}</div>"##
    );
    security_headers_html(
        StatusCode::OK,
        shell(&sess, "Dashboard", &body, &plugins, summary.as_ref()),
    )
}

pub(super) async fn status(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let (health, statuses) = tokio::join!(state.api.health(), state.api.plugins());
    let mode = match health {
        Ok(h) if h.dry_run => "Dry run",
        Ok(_) => "Live downloads",
        Err(_) => "Daemon unavailable",
    };
    let mut rows = String::new();
    let statuses = statuses.unwrap_or_default();
    let active = statuses.iter().filter(|st| st.enabled).count();
    for st in statuses {
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&st.name),
            escape_html(&st.display_name),
            if st.media_type.is_empty() {
                "Discovery".into()
            } else {
                escape_html(&st.media_type)
            },
            if st.enabled { "Enabled" } else { "Disabled" },
            escape_html(&st.effective_hosts.join(", "))
        );
    }
    let body = format!(
        r##"<section id="system" class="card"><div class="section-head"><h1>System status</h1>
    <form method="post" action="/feeds/poll"><input type="hidden" name="_csrf" value="{}"><button>Poll feeds now</button></form></div>
    <p>{mode} · {} active plugins</p><table><thead><tr><th>Plugin</th><th>Section</th><th>Media type</th><th>State</th><th>Effective hosts</th></tr></thead><tbody>{rows}</tbody></table></section>"##,
        escape_html(&sess.csrf_token),
        active
    );
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, "System status", &body).await,
    )
}

pub(super) fn poster_image(properties: &str) -> Option<String> {
    let props: serde_json::Value = serde_json::from_str(properties).ok()?;
    let file = props["poster_path"].as_str()?.strip_prefix('/')?;
    let (name, ext) = file.rsplit_once('.')?;
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !matches!(ext, "jpg" | "jpeg" | "png" | "webp")
    {
        return None;
    }
    Some(format!(
        r#"<img src="https://image.tmdb.org/t/p/w500/{file}" alt="" loading="lazy" referrerpolicy="no-referrer">"#
    ))
}

#[test]
fn poster_uses_only_tmdb_filenames() {
    assert!(
        poster_image(r#"{"poster_path":"/abc.jpg"}"#)
            .unwrap()
            .contains("https://image.tmdb.org/t/p/w500/abc.jpg")
    );
    for path in ["//other.org/a.jpg", "/../a.jpg", "/a.jpg?x", "/a\".jpg", ""] {
        assert!(poster_image(&serde_json::json!({"poster_path":path}).to_string()).is_none());
    }
    assert!(poster_image("{}").is_none());
}

pub(super) fn artwork(item: &MediaItemRow) -> String {
    let title = escape_html(&item.title);
    let demo = std::env::var_os("ANNATARR_DEMO_POSTERS").is_some();
    let image = if demo {
        String::new()
    } else {
        poster_image(&item.properties_json).unwrap_or_default()
    };
    let class = if demo { "demo-art" } else { "" };
    format!(
        r#"<span class="art {class} tint-{}" data-title="{title}" aria-hidden="true"><span>{title}</span>{image}</span>"#,
        item.id.rem_euclid(5)
    )
}

pub(super) async fn posters() -> Response {
    let bytes = match std::env::var_os("ANNATARR_DEMO_POSTERS") {
        Some(path) => match tokio::fs::read(path).await {
            Ok(bytes) => axum::body::Bytes::from(bytes),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
        None => axum::body::Bytes::from_static(include_bytes!(
            "../../../scripts/assets/demo-posters.png"
        )),
    };
    (
        [
            (CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}
