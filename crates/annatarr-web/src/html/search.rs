//! Standalone search application. Stream each source into a script-free page.
use std::time::Instant;

use super::*;
use annatarr_core::{api::service::search::Item, grab::GrabOutcome};
use futures_util::{
    StreamExt,
    stream::{self, FuturesUnordered},
};

pub(super) fn routes() -> Router<WebState> {
    Router::new().route("/search", get(page).post(action))
}

#[derive(Default, Clone)]
pub(crate) struct History {
    recent: Vec<String>,
    saved: Vec<String>,
}
fn remember(list: &mut Vec<String>, value: String) {
    list.retain(|s| s != &value);
    list.insert(0, value);
    list.truncate(20);
}

#[derive(Default, Clone, Deserialize, serde::Serialize)]
#[serde(default)]
struct Filters {
    q: String,
    indexer: String,
    kind: String,
    category: String,
    sort: String,
    min: String,
    max: String,
    days: String,
    seeds: String,
    leeches: String,
}

fn choices(label: &str, name: &str, current: &str, entries: &[(&str, &str)]) -> String {
    let mut html = format!("<label>{label}<select name=\"{name}\">");
    for (id, text) in entries {
        let _ = write!(
            html,
            "<option value=\"{}\"{}>{}</option>",
            escape_html(id),
            if current == *id { " selected" } else { "" },
            escape_html(text)
        );
    }
    html + "</select></label>"
}

async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(f): Query<Filters>,
) -> Response {
    let Some((sid, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(SearchReply::Options {
        indexers,
        clients,
        dry_run,
    }) = state.api.search(&SearchRequest::Options).await
    else {
        return security_headers_html(StatusCode::BAD_GATEWAY, "Search unavailable".into());
    };
    let mut body = String::from("<header class=\"page-head\"><h1>Search</h1></header>");
    if indexers.is_empty() {
        body.push_str(
            "<p>Configure a Torznab or Newznab indexer in the daemon to start searching.</p>",
        );
    }
    let mut sources = vec![("", "All indexers")];
    sources.extend(indexers.iter().map(|(s, _)| (s.as_str(), s.as_str())));
    let _ = write!(
        body,
        r#"<form class="release-search" method="get" action="/search"><label>Release<input name="q" required maxlength="256" value="{}" placeholder="Search releases"></label>"#,
        escape_html(&f.q)
    );
    body += &choices("Indexer", "indexer", &f.indexer, &sources);
    body += &choices(
        "Protocol",
        "kind",
        &f.kind,
        &[("", "All"), ("torznab", "Torrent"), ("newznab", "Usenet")],
    );
    body += &choices(
        "Sort each indexer by",
        "sort",
        &f.sort,
        &[
            ("", "Newest"),
            ("size", "Largest"),
            ("seeds", "Most seeds"),
            ("leeches", "Most leeches"),
            ("title", "Title"),
        ],
    );
    for (name, label, value) in [
        ("category", "Category ID (e.g. 2000 or 2040)", &f.category),
        ("min", "Min MiB", &f.min),
        ("max", "Max MiB", &f.max),
        ("days", "Max age in days", &f.days),
        ("seeds", "Min seeds", &f.seeds),
        ("leeches", "Min leeches", &f.leeches),
    ] {
        let _ = write!(
            body,
            r#"<label>{label}<input type="number" min="0" max="4294967295" name="{name}" value="{}"></label>"#,
            escape_html(value)
        );
    }
    body += "<button>Search</button></form>";
    for (label, list) in [
        ("Saved this session", sess.searches.saved.as_slice()),
        ("Recent", sess.searches.recent.as_slice()),
    ] {
        if !list.is_empty() {
            let _ = write!(body, "<p>{label} ");
            for query in list {
                if let Ok(prev) = serde_urlencoded::from_str::<Filters>(query) {
                    let _ = write!(
                        body,
                        r#"<a href="/search?{}">{}</a> &nbsp; "#,
                        escape_html(query),
                        escape_html(&prev.q)
                    );
                }
            }
            body += "</p>";
        }
    }
    let render = async |body: String| render_layout(&state, &sess, "Search", &body).await;
    if f.q.trim().is_empty() || indexers.is_empty() {
        return security_headers_html(StatusCode::OK, render(body).await);
    }
    let query = serde_urlencoded::to_string(&f).unwrap();
    if query.len() > 2048
        || f.q.len() > 256
        || [&f.category, &f.min, &f.max, &f.days, &f.seeds, &f.leeches]
            .iter()
            .any(|v| !v.is_empty() && v.parse::<u32>().is_err())
    {
        return security_headers_html(StatusCode::BAD_REQUEST, "Invalid filters".into());
    }
    if let Ok(mut sessions) = state.sessions.write()
        && let Some(s) = sessions.get_mut(&sid)
    {
        remember(&mut s.searches.recent, query.clone());
    }
    let csrf = escape_html(&sess.csrf_token);
    let _ = write!(
        body,
        r#"<form method="post"><input type="hidden" name="_csrf" value="{csrf}"><button name="save" value="{}">Save search for session</button></form>"#,
        escape_html(&query)
    );
    if dry_run {
        body += "<p>Dry run enabled. No downloads will be submitted.</p>";
    }
    let jobs = FuturesUnordered::new();
    for (name, kind) in indexers {
        if (!f.indexer.is_empty() && name != f.indexer) || (!f.kind.is_empty() && kind != f.kind) {
            continue;
        }
        let api = state.api.clone();
        let request = SearchRequest::Query {
            indexer: name.clone(),
            query: f.q.clone(),
            category: f.category.parse().ok(),
        };
        jobs.push(async move {
            let start = Instant::now();
            let reply = api.search(&request).await;
            (name, start.elapsed().as_millis(), reply)
        });
    }
    if jobs.is_empty() {
        body += "<p>No matching indexers.</p>";
    }
    body += "<!--results-->";
    let html = render(body).await;
    let (head, tail) = html.split_once("<!--results-->").unwrap();
    let parts = stream::iter([head.to_owned()])
        .chain(jobs.map(move |(name, ms, result)| {
            let mut section = format!("<h2>{} <small>{ms} ms</small></h2>", escape_html(&name));
            match result {
                Ok(SearchReply::Results { items }) => {
                    section += &table(items, &f, &clients, &csrf, dry_run)
                }
                _ => section += "<p>Search failed. Check indexer connectivity and credentials.</p>",
            }
            section
        }))
        .chain(stream::iter([tail.to_owned()]))
        .map(Ok::<_, std::convert::Infallible>);
    let mut response = security_headers_html(StatusCode::OK, String::new());
    *response.body_mut() = axum::body::Body::from_stream(parts);
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

fn table(mut items: Vec<Item>, f: &Filters, clients: &[String], csrf: &str, dry: bool) -> String {
    let now = chrono::Utc::now().timestamp();
    let age = |i: &Item| i.published.map(|p| now.saturating_sub(p).max(0) as u64);
    let min = |v: Option<u64>, filter: &str, unit: u64| {
        filter
            .parse::<u64>()
            .ok()
            .is_none_or(|n| v.is_some_and(|x| x >= n * unit))
    };
    let max = |v: Option<u64>, filter: &str, unit: u64| {
        filter
            .parse::<u64>()
            .ok()
            .is_none_or(|n| v.is_some_and(|x| x <= n * unit))
    };
    items.retain(|i| {
        min(i.size, &f.min, 1 << 20)
            && max(i.size, &f.max, 1 << 20)
            && max(age(i), &f.days, 86400)
            && min(i.seeds.map(u64::from), &f.seeds, 1)
            && min(i.leeches.map(u64::from), &f.leeches, 1)
    });
    use std::cmp::Reverse;
    match f.sort.as_str() {
        "title" => items.sort_by_key(|i| i.title.to_lowercase()),
        "seeds" => items.sort_by_key(|i| Reverse(i.seeds)),
        "leeches" => items.sort_by_key(|i| Reverse(i.leeches)),
        "size" => items.sort_by_key(|i| Reverse(i.size)),
        _ => items.sort_by_key(|i| Reverse(i.published)),
    }
    if items.is_empty() {
        return "<p>No matching releases.</p>".into();
    }
    let mut options = vec![("", "Automatic")];
    options.extend(clients.iter().map(|s| (s.as_str(), s.as_str())));
    let picker = choices("Client", "client", "", &options);
    let mut html = String::from(
        "<div class=search-table><table><thead><tr><th>Release</th><th>MiB</th><th>Age</th><th>Seeds</th><th>Leeches</th><th>Download</th></tr></thead><tbody>",
    );
    for item in items {
        let number = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or_else(|| "—".into());
        let elapsed = age(&item)
            .map(|s| {
                if s >= 86400 {
                    format!("{}d", s / 86400)
                } else if s >= 3600 {
                    format!("{}h", s / 3600)
                } else {
                    format!("{}m", s / 60)
                }
            })
            .unwrap_or_else(|| "—".into());
        let _ = write!(
            html,
            "<tr><td>{}<br><small>{}</small>",
            escape_html(&item.title),
            escape_html(&item.categories.join(", "))
        );
        if let Some(url) = item.details.filter(|u| u.starts_with("https://")) {
            let _ = write!(
                html,
                r#" <a href="{}" rel="noreferrer">Details</a>"#,
                escape_html(&url)
            );
        }
        let _ = write!(
            html,
            "</td><td>{}</td><td>{elapsed}</td><td>{}</td><td>{}</td><td>",
            item.size
                .map(|s| (s >> 20).to_string())
                .unwrap_or_else(|| "—".into()),
            number(item.seeds),
            number(item.leeches)
        );
        if !dry && clients.is_empty() {
            html += "No client";
        } else {
            let _ = write!(
                html,
                r#"<form method="post" action="/search"><input type="hidden" name="_csrf" value="{csrf}">{picker}<button name="token" value="{}">{}</button></form>"#,
                escape_html(&item.token),
                if dry { "Test grab" } else { "Grab" }
            );
        }
        html += "</td></tr>";
    }
    html + "</tbody></table></div>"
}

async fn action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((sid, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(query) = form_value(&fields, "save") {
        if query.len() > 2048 || serde_urlencoded::from_str::<Filters>(&query).is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if let Ok(mut sessions) = state.sessions.write()
            && let Some(s) = sessions.get_mut(&sid)
        {
            remember(&mut s.searches.saved, query);
        }
        return Redirect::to("/search").into_response();
    }
    let Some(token) = form_value(&fields, "token") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let client = form_value(&fields, "client").filter(|v| !v.is_empty());
    let message = match state
        .api
        .search(&SearchRequest::Grab { token, client })
        .await
    {
        Ok(SearchReply::Grab {
            result: GrabOutcome::Grabbed { .. },
        }) => return Redirect::to("/grabs").into_response(),
        Ok(SearchReply::Grab {
            result: GrabOutcome::AlreadyGrabbed,
        }) => "Already grabbed.",
        Ok(SearchReply::Grab {
            result: GrabOutcome::DryRunWouldGrab,
        }) => "Dry run. No download submitted.",
        _ => "Grab failed. Refresh expired results and check client compatibility.",
    };
    security_headers_html(
        StatusCode::OK,
        render_layout(
            &state,
            &sess,
            "Search",
            &format!(r#"<p>{message}</p><a href="/search">Back to search</a>"#),
        )
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn escapes_and_filters_results() {
        let item = |title: &str, seeds| Item {
            title: title.into(),
            token: "test".into(),
            size: None,
            published: None,
            seeds: Some(seeds),
            leeches: None,
            categories: vec![],
            details: None,
        };
        let f = Filters {
            seeds: "2".into(),
            sort: "seeds".into(),
            ..Default::default()
        };
        let html = table(
            vec![
                item("hidden-release", 1),
                item("<tag>", 2),
                item("first-release", 8),
            ],
            &f,
            &["mock".into()],
            "csrf",
            true,
        );
        assert!(!html.contains("hidden-release") && !html.contains("<tag>"));
        assert!(html.find("first-release").unwrap() < html.find("&lt;tag&gt;").unwrap());
        assert!(html.contains("Test grab") && html.contains("mock"));
    }
}
