//! Read-only discovery, with explicit handoff to the movie confirmation flow.
use super::*;
use annatarr_core::plugin::discovery::Recommendation;

#[derive(Deserialize)]
pub(super) struct Filters {
    plugin: Option<String>,
    feed: Option<String>,
    page: Option<u32>,
    library: Option<String>,
}

fn link(source: &Source, number: u32, library: Option<&str>) -> String {
    let dest = library
        .map(|slug| format!("&amp;library={}", escape_html(slug)))
        .unwrap_or_default();
    format!(
        "/discover?plugin={}&amp;feed={}&amp;page={number}{dest}",
        escape_html(&source.plugin),
        escape_html(&source.feed.id)
    )
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(filters): Query<Filters>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let (sources, plugins, summary) = tokio::join!(
        state.api.discovery_sources(),
        state.api.schemas(),
        state.api.summary()
    );
    let plugins = plugins.unwrap_or_default();
    let mut body = String::from("<h1>Discover</h1>");
    let render = |status, body: &str| {
        security_headers_html(
            status,
            dashboard::shell(&sess, "Discover", body, &plugins, summary.as_ref().ok()),
        )
    };
    let Ok(mut sources) = sources else {
        return render(
            StatusCode::BAD_GATEWAY,
            "<h1>Discover</h1><p>Cannot load discovery providers.</p>",
        );
    };
    sources.retain(|s| {
        plugins
            .iter()
            .any(|p| p.schema.media_type == s.feed.media_type)
    });
    if sources.is_empty() {
        body.push_str("<p>No discovery feeds match your enabled media plugins.</p>");
        return render(StatusCode::NOT_FOUND, &body);
    }
    let number = filters.page.unwrap_or(1);
    let Some(current) = sources.iter().find(|s| {
        filters.plugin.as_ref().is_none_or(|p| p == &s.plugin)
            && filters.feed.as_ref().is_none_or(|id| id == &s.feed.id)
            && (1..=10000).contains(&number)
    }) else {
        return render(
            StatusCode::NOT_FOUND,
            r#"<a href="/discover">Browse available feeds</a>"#,
        );
    };
    let (result, library) = tokio::join!(
        state.api.discover(current, number),
        state.api.list_media(None)
    );
    let libraries = catalog::project(&plugins, summary.as_ref().ok());
    let targets = libraries
        .iter()
        .filter(|p| p.schema.media_type == current.feed.media_type)
        .collect::<Vec<_>>();
    let target = targets
        .iter()
        .copied()
        .find(|p| Some(&p.name) == filters.library.as_ref())
        .or_else(|| targets.first().copied());
    let destination = target.map(|p| p.name.as_str());
    body.clear();
    body.push_str(
        r#"<header class="discover-banner"><div class="banner-posters" aria-hidden="true">"#,
    );
    if let Ok(feed) = &result {
        for image in feed.items.iter().filter_map(|item| poster(item, false)).take(8) {
            body.push_str(&image);
        }
    }
    body.push_str(
        r#"</div><h1>Discover</h1></header><nav class="discover-tabs" aria-label="Discovery feeds">"#,
    );
    for source in &sources {
        let active = if std::ptr::eq(source, current) {
            " aria-current=\"page\""
        } else {
            ""
        };
        let _ = write!(
            body,
            r#"<a href="{}"{active}>{}</a>"#,
            link(source, 1, destination),
            escape_html(&source.feed.title)
        );
    }
    let _ = write!(
        body,
        "</nav><p>{} · Page {number}</p>",
        escape_html(&current.plugin)
    );
    if targets.len() > 1 {
        let _ = write!(
            body,
            r#"<form method="get" action="/discover"><input type="hidden" name="plugin" value="{}"><input type="hidden" name="feed" value="{}"><input type="hidden" name="page" value="{number}"><label>Destination library<select name="library">"#,
            escape_html(&current.plugin),
            escape_html(&current.feed.id)
        );
        for p in targets {
            let selected = if destination == Some(&p.name) {
                " selected"
            } else {
                ""
            };
            let _ = write!(
                body,
                r#"<option value="{}"{selected}>{}</option>"#,
                escape_html(&p.name),
                escape_html(&p.schema.display_name)
            );
        }
        body.push_str("</select></label><button>Use library</button></form>");
    }
    let (Ok(result), Ok(library)) = (result, library) else {
        body.push_str(r#"<p>Couldn’t load recommendations or library status. Check the provider’s grants and <a href="/metadata">metadata credentials</a>, then try again.</p>"#);
        return render(StatusCode::BAD_GATEWAY, &body);
    };
    let media = &current.feed.media_type;
    let keys: std::collections::HashSet<_> = result
        .items
        .iter()
        .flat_map(|i| i.external_ids.iter().map(|(key, _)| key.as_str()))
        .collect();
    let mut known = std::collections::HashSet::new();
    for row in library
        .iter()
        .filter(|r| &r.media_type == media && Some(r.library_slug.as_str()) == destination)
    {
        if let Ok(serde_json::Value::Object(props)) = serde_json::from_str(&row.properties_json) {
            for (key, value) in props {
                if !keys.contains(key.as_str()) {
                    continue;
                }
                if let Some(id) = value.as_str() {
                    known.insert((key, id.to_owned()));
                } else if value.is_number() {
                    known.insert((key, value.to_string()));
                }
            }
        }
    }

    if result.items.is_empty() {
        body.push_str("<p>No recommendations on this page.</p>");
    }
    body.push_str(r#"<div class="discover-grid">"#);
    for (idx, item) in result.items.into_iter().enumerate() {
        let owned = item.external_ids.iter().any(|id| known.contains(id));
        body.push_str(&card(&item, owned, target, &sess.csrf_token, idx >= 12));
    }
    body.push_str(r#"</div><div class="discover-tabs">"#);
    if number > 1 {
        let _ = write!(
            body,
            r#"<a href="{}">Previous</a>"#,
            link(current, number - 1, destination)
        );
    }
    if let Some(next) = result.next_page {
        let _ = write!(
            body,
            r#"<a href="{}">Next page →</a>"#,
            link(current, next, destination)
        );
    }
    body.push_str("</div>");
    render(StatusCode::OK, &body)
}

fn poster(item: &Recommendation, lazy: bool) -> Option<String> {
    item.poster
        .as_deref()
        .and_then(|url| url.strip_prefix("https://image.tmdb.org/t/p/w342"))
        .and_then(|path| {
            dashboard::poster_image_with_loading(
                &serde_json::json!({"poster_path":path}).to_string(),
                lazy,
            )
        })
}

fn card(
    item: &Recommendation,
    owned: bool,
    target: Option<&LoadedPlugin>,
    csrf: &str,
    lazy: bool,
) -> String {
    let poster = poster(item, lazy).unwrap_or_else(|| dashboard::icon("film"));
    let year = item.year.map(|y| y.to_string()).unwrap_or_default();
    let mut action = String::new();
    if owned {
        action.push_str("<strong>In library</strong>");
    } else if let Some(plugin) = target.filter(|p| p.schema.media_type == "movie") {
        let id = item
            .external_ids
            .iter()
            .find(|(k, _)| k == "tmdb_id")
            .and_then(|(_, v)| v.parse::<u64>().ok());
        if let (Some(id), Some(year)) = (id, item.year) {
            let choice = serde_json::json!({"id":id,"year":year,"title":item.title});
            let _ = write!(
                action,
                r#"<form method="post" action="/movies/match"><input type="hidden" name="_csrf" value="{}"><input type="hidden" name="plugin" value="{}"><button name="choice" value="{}">Preview &amp; add</button></form>"#,
                escape_html(csrf),
                escape_html(&plugin.name),
                escape_html(&choice.to_string())
            );
        } else {
            action = matching::form(&plugin.name, csrf, &item.title, None, None);
        }
    }
    format!(
        r#"<article><div class="discover-art">{poster}</div><h3>{}</h3><small>{year}</small><p>{}</p>{action}</article>"#,
        escape_html(&item.title),
        escape_html(&item.overview)
    )
}
