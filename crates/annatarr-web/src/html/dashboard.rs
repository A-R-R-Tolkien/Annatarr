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

struct NavLink<'a> {
    href: String,
    icon: String,
    label: &'a str,
    count: Option<i64>,
    active: bool,
}

struct NavEntry<'a> {
    label: &'a str,
    href: Option<&'a str>,
    active: bool,
    count: Option<i64>,
}

struct NavGroup<'a> {
    label: &'a str,
    icon: String,
    open: bool,
    entries: Vec<NavEntry<'a>>,
}

#[derive(Template)]
#[template(path = "nav.html")]
struct NavTemplate<'a> {
    top_links: Vec<NavLink<'a>>,
    libraries: Vec<NavLink<'a>>,
    requests_link: Option<NavLink<'a>>,
    groups: Vec<NavGroup<'a>>,
}

#[derive(Template)]
#[template(path = "topbar-search.html")]
struct TopbarSearchTemplate {
    icon: String,
}

fn topbar_search(
    _sess: &SessionEntry,
    _plugins: &[LoadedPlugin],
    _summary: Option<&LibrarySummary>,
) -> String {
    TopbarSearchTemplate {
        icon: icon("search"),
    }
    .render()
    .expect("render topbar search")
}

pub(super) fn shell(
    sess: &SessionEntry,
    title: &str,
    body: &str,
    plugins: &[LoadedPlugin],
    summary: Option<&LibrarySummary>,
) -> String {
    let mut top_links = vec![NavLink {
        href: "/".into(),
        icon: icon("home"),
        label: "Dashboard",
        count: None,
        active: title == "Dashboard",
    }];
    if summary.is_some_and(|s| s.has_discovery) {
        top_links.push(NavLink {
            href: "/discover".into(),
            icon: icon("compass"),
            label: "Discover",
            count: None,
            active: title == "Discover",
        });
    }
    top_links.push(NavLink {
        href: "/calendar".into(),
        icon: icon("calendar"),
        label: "Calendar",
        count: None,
        active: title == "Calendar",
    });
    let projected = if plugins.is_empty() {
        Vec::new()
    } else {
        catalog::project(plugins, summary)
    };
    let libraries = projected
        .iter()
        .map(|p| NavLink {
            href: format!("/library/{}", p.name),
            icon: icon(&p.schema.ui.icon),
            label: &p.schema.display_name,
            count: summary.map(|s| s.counts.get(&p.name).copied().unwrap_or(0)),
            active: title == p.schema.display_name,
        })
        .collect();
    let requests_link = summary.is_some_and(|s| s.has_seerr).then(|| NavLink {
        href: "/requests".into(),
        icon: icon("bookmark"),
        label: "Requests",
        count: None,
        active: title == "Requests",
    });
    let groups = [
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
    ]
    .into_iter()
    .map(|(label, symbol, entries)| NavGroup {
        label,
        icon: icon(symbol),
        open: entries.iter().any(|entry| entry.2 == title),
        entries: entries
            .iter()
            .map(|&(entry_label, href, page)| NavEntry {
                label: entry_label,
                href: (!href.is_empty()).then_some(href),
                active: title == page,
                count: (href == "/queue")
                    .then_some(summary.map(|s| s.downloads))
                    .flatten(),
            })
            .collect(),
    })
    .collect();
    let nav = NavTemplate {
        top_links,
        libraries,
        requests_link,
        groups,
    }
    .render()
    .expect("render nav");
    #[derive(Template)]
    #[template(path = "layout.html")]
    struct Layout<'a> {
        title: &'a str,
        username: &'a str,
        csrf: &'a str,
        initials: String,
        nav: String,
        menu: String,
        exit: String,
        topbar_search: String,
        body: &'a str,
    }
    Layout {
        title,
        username: &sess.username,
        csrf: &sess.csrf_token,
        initials: sess
            .username
            .chars()
            .take(2)
            .collect::<String>()
            .to_uppercase(),
        nav,
        menu: icon("menu"),
        exit: icon("exit"),
        topbar_search: topbar_search(sess, plugins, summary),
        body,
    }
    .render()
    .expect("render layout")
}

struct Metric {
    href: String,
    icon: String,
    label: String,
    value: String,
    note: &'static str,
}

struct Tile {
    title: String,
    href: String,
    art: String,
    year: String,
    overview: String,
}

struct Shelf {
    label: String,
    href: String,
    tiles: Vec<Tile>,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct Dashboard {
    metrics: Vec<Metric>,
    shelves: Vec<Shelf>,
    featured: Option<Tile>,
    backdrop: String,
    arrow: String,
    discover: bool,
    empty_note: &'static str,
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
    let mut metrics = Vec::new();
    let rows = items.as_deref().unwrap_or_default();
    let paths = detail_paths(rows);
    let tile = |item: &MediaItemRow| {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        let year = props["year"]
            .as_i64()
            .map(|y| y.to_string())
            .or_else(|| props["year"].as_str().map(str::to_owned))
            .or_else(|| {
                props["release_date"]
                    .as_str()
                    .or_else(|| props["first_air_date"].as_str())
                    .and_then(|d| d.get(..4))
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let overview = props["overview"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        Tile {
            title: item.title.clone(),
            href: paths[&item.id].clone(),
            art: artwork(item),
            year,
            overview,
        }
    };
    let mut shelves = Vec::new();
    for p in &catalog::project(&plugins, summary.as_ref()) {
        let label = p.schema.display_name.clone();
        let href = format!("/library/{}", p.name);
        let value = summary
            .as_ref()
            .map(|s| s.counts.get(&p.name).unwrap_or(&0).to_string())
            .unwrap_or("—".into());
        metrics.push(Metric {
            href: href.clone(),
            icon: icon(&p.schema.ui.icon),
            label: label.clone(),
            value,
            note: "",
        });
        let tiles: Vec<_> = rows
            .iter()
            .filter(|v| v.library_slug == p.name)
            .map(tile)
            .collect();
        if !tiles.is_empty() {
            shelves.push(Shelf { label, href, tiles });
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
    metrics.push(Metric {
        href: "/queue".into(),
        icon: icon("download"),
        label: "Downloads".into(),
        value: downloads,
        note: "Active grabs",
    });
    metrics.push(Metric {
        href: "/libraries".into(),
        icon: icon("disk"),
        label: "Storage".into(),
        value: size,
        note: "Observed media files",
    });
    let empty_note = if plugins.is_empty() {
        "No plugins are active. Enable a plugin in the configuration and restart Annatarr to start tracking media."
    } else if items.is_err() {
        "Could not load your library."
    } else {
        "Add a title or import a library to see your recent media here."
    };
    let body = Dashboard {
        metrics,
        shelves,
        empty_note,
        arrow: icon("arrow"),
        discover: summary.as_ref().is_some_and(|s| s.has_discovery),
        featured: rows.first().map(tile),
        backdrop: rows
            .first()
            .map(|item| {
                presentation::backdrop(
                    &serde_json::from_str(&item.properties_json).unwrap_or_default(),
                )
            })
            .unwrap_or_default(),
    }
    .render()
    .expect("render dashboard");
    security_headers_html(
        StatusCode::OK,
        shell(&sess, "Dashboard", &body, &plugins, summary.as_ref()),
    )
}

struct StatusRow {
    name: String,
    display_name: String,
    media_type: String,
    enabled: bool,
    hosts: String,
}

#[derive(Template)]
#[template(path = "system-status.html")]
struct SystemStatusTemplate<'a> {
    csrf: &'a str,
    mode: &'static str,
    active: usize,
    rows: Vec<StatusRow>,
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
    let statuses = statuses.unwrap_or_default();
    let active = statuses.iter().filter(|st| st.enabled).count();
    let rows = statuses
        .into_iter()
        .map(|st| StatusRow {
            name: st.name,
            display_name: st.display_name,
            media_type: if st.media_type.is_empty() {
                "Discovery".into()
            } else {
                st.media_type
            },
            enabled: st.enabled,
            hosts: st.effective_hosts.join(", "),
        })
        .collect();
    let body = SystemStatusTemplate {
        csrf: &sess.csrf_token,
        mode,
        active,
        rows,
    }
    .render()
    .expect("render system status");
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, "System status", &body).await,
    )
}

pub(super) fn poster_image(properties: &str) -> Option<String> {
    poster_image_with_loading(properties, false)
}

pub(super) fn poster_src(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(path) = raw.strip_prefix("https://artworks.thetvdb.com/") {
        posters::validate_nested_path(path)?;
        return Some(format!("/posters/tvdb/{path}"));
    }
    if let Some(rest) = raw.strip_prefix("https://thetvdb.com/banners/") {
        let path = format!("banners/{rest}");
        posters::validate_nested_path(&path)?;
        return Some(format!("/posters/tvdb/{path}"));
    }
    if let Some(path) = raw.strip_prefix("https://static.tvmaze.com/uploads/images/") {
        posters::validate_tvmaze_path(path)?;
        return Some(format!("/posters/tvmaze/{path}"));
    }
    if let Some(rest) = raw.strip_prefix("https://image.tmdb.org/t/p/") {
        let (size, file) = rest.split_once('/')?;
        if !size.is_empty() && size.bytes().all(|b| b.is_ascii_alphanumeric()) {
            posters::validate_filename(file)?;
            return Some(format!("/posters/{file}"));
        }
        return None;
    }
    let file = raw.strip_prefix('/')?;
    posters::validate_filename(file)?;
    Some(format!("/posters/{file}"))
}

pub(super) fn poster_image_with_loading(properties: &str, lazy: bool) -> Option<String> {
    let props: serde_json::Value = serde_json::from_str(properties).ok()?;
    let src = poster_src(props["poster_path"].as_str()?)?;
    if lazy {
        Some(format!(
            r#"<img src="{src}" alt="" loading="lazy" decoding="async">"#
        ))
    } else {
        Some(format!(r#"<img src="{src}" alt="">"#))
    }
}

#[test]
fn poster_uses_only_tmdb_filenames() {
    let eager = poster_image(r#"{"poster_path":"/abc.jpg"}"#).unwrap();
    assert!(eager.contains(r#"src="/posters/abc.jpg""#));
    assert!(!eager.contains(r#"loading="lazy""#));
    let lazy = poster_image_with_loading(r#"{"poster_path":"/abc.jpg"}"#, true).unwrap();
    assert!(lazy.contains(r#"src="/posters/abc.jpg""#));
    assert!(lazy.contains(r#"loading="lazy""#));
    let tvdb = poster_image(
        r#"{"poster_path":"https://artworks.thetvdb.com/banners/v4/series/76290/posters/61f2a1.jpg"}"#,
    )
    .unwrap();
    assert!(tvdb.contains(r#"src="/posters/tvdb/banners/v4/series/76290/posters/61f2a1.jpg""#));
    let tvmaze = poster_image(
        r#"{"poster_path":"https://static.tvmaze.com/uploads/images/medium_portrait/1/2.jpg"}"#,
    )
    .unwrap();
    assert!(tvmaze.contains(r#"src="/posters/tvmaze/medium_portrait/1/2.jpg""#));
    for path in [
        "//other.org/a.jpg",
        "https://evil.example/a.jpg",
        "/../a.jpg",
        "/a.jpg?x",
        "/a\".jpg",
        "",
    ] {
        assert!(poster_image(&serde_json::json!({"poster_path":path}).to_string()).is_none());
    }
    assert!(poster_image("{}").is_none());
}

#[test]
fn topbar_search_targets_media_find() {
    let sess = SessionEntry {
        username: "admin".into(),
        csrf_token: "tok&1".into(),
        expires_at: Utc::now(),
        #[cfg(feature = "search")]
        searches: search::History::default(),
        pending: Vec::new(),
    };
    let html = topbar_search(&sess, &[], None);
    assert!(html.contains(r#"method="get""#));
    assert!(html.contains(r#"action="/find""#));
    assert!(html.contains(r#"name="q""#));
}

pub(super) fn artwork(item: &MediaItemRow) -> String {
    artwork_with_loading(item, false)
}

#[derive(Template)]
#[template(path = "artwork.html")]
struct ArtworkTemplate<'a> {
    demo: bool,
    tint: i64,
    title: &'a str,
    image: String,
}

pub(super) fn artwork_with_loading(item: &MediaItemRow, lazy: bool) -> String {
    let demo = std::env::var_os("ANNATARR_DEMO_POSTERS").is_some();
    let image = if demo {
        String::new()
    } else {
        poster_image_with_loading(&item.properties_json, lazy).unwrap_or_default()
    };
    ArtworkTemplate {
        demo,
        tint: item.id.rem_euclid(5),
        title: &item.title,
        image,
    }
    .render()
    .expect("render artwork")
}

pub(super) async fn posters() -> Response {
    let bytes = match std::env::var_os("ANNATARR_DEMO_POSTERS") {
        Some(path) => match tokio::fs::read(path).await {
            Ok(bytes) => axum::body::Bytes::from(bytes),
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        },
        None => axum::body::Bytes::from_static(include_bytes!(
            "../../../../scripts/assets/demo-posters.png"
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
