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

struct DiscoverTab {
    href: String,
    title: String,
    active: bool,
}

struct LibraryOption<'a> {
    value: &'a str,
    label: &'a str,
    selected: bool,
}

enum CardAction {
    Owned,
    MovieChoice {
        plugin: String,
        choice_json: String,
    },
    MovieSearch(String),
    AddMedia {
        plugin: String,
        title: String,
        hidden_props: Vec<(String, String)>,
        year: Option<u16>,
    },
    None,
}

struct DiscoverCard {
    poster: String,
    title: String,
    year: String,
    overview: String,
    action: CardAction,
}

#[derive(Template)]
#[template(path = "discover.html")]
struct DiscoverTemplate<'a> {
    banner_posters: Vec<String>,
    tabs: Vec<DiscoverTab>,
    current_plugin: &'a str,
    current_feed_id: &'a str,
    page_number: u32,
    library_options: Vec<LibraryOption<'a>>,
    load_failed: bool,
    cards: Vec<DiscoverCard>,
    csrf: &'a str,
    prev_href: Option<String>,
    next_href: Option<String>,
}

fn link(source: &Source, number: u32, library: Option<&str>) -> String {
    let dest = library
        .map(|slug| format!("&library={slug}"))
        .unwrap_or_default();
    format!(
        "/discover?plugin={}&feed={}&page={number}{dest}",
        source.plugin, source.feed.id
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
    let render = |status, body: &str| {
        security_headers_html(
            status,
            dashboard::shell(&sess, "Discover", body, &plugins, summary.as_ref().ok()),
        )
    };
    let Ok(mut sources) = sources else {
        return render(
            StatusCode::BAD_GATEWAY,
            &error_page("Discover", Some("Cannot load discovery providers."), None),
        );
    };
    sources.retain(|s| {
        plugins
            .iter()
            .any(|p| p.schema.media_type == s.feed.media_type)
    });
    if sources.is_empty() {
        return render(
            StatusCode::NOT_FOUND,
            &error_page(
                "Discover",
                Some("No discovery feeds match your enabled media plugins."),
                None,
            ),
        );
    }
    let number = filters.page.unwrap_or(1);
    let Some(current) = sources.iter().find(|s| {
        filters.plugin.as_ref().is_none_or(|p| p == &s.plugin)
            && filters.feed.as_ref().is_none_or(|id| id == &s.feed.id)
            && (1..=10000).contains(&number)
    }) else {
        return render(
            StatusCode::NOT_FOUND,
            &error_page(
                "Discover",
                None,
                Some(("/discover", "Browse available feeds")),
            ),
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
    let banner_posters = result
        .as_ref()
        .ok()
        .map(|feed| {
            feed.items
                .iter()
                .filter_map(|item| poster(item, false))
                .take(8)
                .collect()
        })
        .unwrap_or_default();
    let tabs = sources
        .iter()
        .map(|source| DiscoverTab {
            href: link(source, 1, destination),
            title: source.feed.title.clone(),
            active: std::ptr::eq(source, current),
        })
        .collect();
    let library_options = if targets.len() > 1 {
        targets
            .iter()
            .map(|p| LibraryOption {
                value: p.name.as_str(),
                label: p.schema.display_name.as_str(),
                selected: destination == Some(p.name.as_str()),
            })
            .collect()
    } else {
        Vec::new()
    };
    let (Ok(result), Ok(library)) = (result, library) else {
        let body = DiscoverTemplate {
            banner_posters,
            tabs,
            current_plugin: &current.plugin,
            current_feed_id: &current.feed.id,
            page_number: number,
            library_options,
            load_failed: true,
            cards: Vec::new(),
            csrf: &sess.csrf_token,
            prev_href: None,
            next_href: None,
        }
        .render()
        .expect("render discover");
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

    let cards = result
        .items
        .into_iter()
        .enumerate()
        .map(|(idx, item)| {
            let owned = item.external_ids.iter().any(|id| known.contains(id));
            build_card(item, owned, target, &sess.csrf_token, idx >= 12)
        })
        .collect();
    let prev_href = (number > 1).then(|| link(current, number - 1, destination));
    let next_href = result.next_page.map(|next| link(current, next, destination));
    let body = DiscoverTemplate {
        banner_posters,
        tabs,
        current_plugin: &current.plugin,
        current_feed_id: &current.feed.id,
        page_number: number,
        library_options,
        load_failed: false,
        cards,
        csrf: &sess.csrf_token,
        prev_href,
        next_href,
    }
    .render()
    .expect("render discover");
    render(StatusCode::OK, &body)
}

fn poster(item: &Recommendation, lazy: bool) -> Option<String> {
    let url = item.poster.as_deref()?;
    if let Some(rest) = url.strip_prefix("https://image.tmdb.org/t/p/") {
        let (size, file) = rest.split_once('/')?;
        if !size.is_empty() && size.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return dashboard::poster_image_with_loading(
                &serde_json::json!({"poster_path": format!("/{file}")}).to_string(),
                lazy,
            );
        }
    }
    if let Some(path) = url.strip_prefix("https://static.tvmaze.com/uploads/images/")
        && posters::validate_tvmaze_path(path).is_some()
    {
        return Some(if lazy {
            format!(r#"<img src="/posters/tvmaze/{path}" alt="" loading="lazy" decoding="async">"#)
        } else {
            format!(r#"<img src="/posters/tvmaze/{path}" alt="">"#)
        });
    }
    None
}

fn build_card(
    item: Recommendation,
    owned: bool,
    target: Option<&LoadedPlugin>,
    csrf: &str,
    lazy: bool,
) -> DiscoverCard {
    let poster = poster(&item, lazy).unwrap_or_else(|| {
        let tint = item
            .title
            .bytes()
            .fold(0usize, |acc, b| acc.wrapping_add(b as usize))
            % 5;
        format!(
            r#"<span class="art tint-{tint}" aria-hidden="true"><span>{}</span></span>"#,
            escape_html(&item.title)
        )
    });
    let year = item.year.map(|y| y.to_string()).unwrap_or_default();
    let action = if owned {
        CardAction::Owned
    } else if let Some(plugin) = target.filter(|p| p.schema.media_type == "movie") {
        let id = item
            .external_ids
            .iter()
            .find(|(k, _)| k == "tmdb_id")
            .and_then(|(_, v)| v.parse::<u64>().ok());
        if let (Some(id), Some(y)) = (id, item.year) {
            let choice = serde_json::json!({"id":id,"year":y,"title":item.title});
            CardAction::MovieChoice {
                plugin: plugin.name.clone(),
                choice_json: choice.to_string(),
            }
        } else {
            CardAction::MovieSearch(matching::form(&plugin.name, csrf, &item.title, None, None))
        }
    } else if let Some(plugin) = target {
        let fields: std::collections::HashSet<&str> =
            plugin.schema.fields.iter().map(|f| f.name.as_str()).collect();
        let hidden_props = item
            .external_ids
            .into_iter()
            .filter(|(k, _)| fields.contains(k.as_str()))
            .collect();
        let y = item.year.filter(|_| fields.contains("year"));
        CardAction::AddMedia {
            plugin: plugin.name.clone(),
            title: item.title.clone(),
            hidden_props,
            year: y,
        }
    } else {
        CardAction::None
    };
    DiscoverCard {
        poster,
        title: item.title,
        year,
        overview: item.overview,
        action,
    }
}
