//! HTML library, media, entity, activity, and schema-form views.

use super::*;

pub(super) async fn poll_feeds_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.poll_feeds().await.is_err() {
        return action_failed();
    }
    Redirect::to("/candidates").into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct FindQuery {
    q: Option<String>,
}

struct FindLibraryMatch {
    href: String,
    artwork: String,
    title: String,
    library_label: String,
}

struct FindOnlineHit {
    id: u64,
    year: i64,
    title: String,
    in_library: bool,
    choice_json: String,
}

enum OnlineSearchState {
    Error(String),
    Empty,
    Hits(Vec<FindOnlineHit>),
}

struct FindOnlineResults {
    library_display: String,
    plugin_name: String,
    state: OnlineSearchState,
}

struct FindOtherLibrary<'a> {
    name: &'a str,
    display_name: &'a str,
}

#[derive(Template)]
#[template(path = "find.html")]
struct FindTemplate<'a> {
    q: &'a str,
    encoded_q: String,
    csrf: &'a str,
    library_matches: Vec<FindLibraryMatch>,
    online_results: Option<FindOnlineResults>,
    other_libs: Vec<FindOtherLibrary<'a>>,
}

pub(super) async fn find_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<FindQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let q = query.q.unwrap_or_default().trim().to_owned();
    let (schemas_res, summary_res, media_res) = tokio::join!(
        state.api.schemas(),
        state.api.summary(),
        state.api.list_media(None)
    );
    let mut plugins = schemas_res.unwrap_or_default();
    plugins.sort_by_key(|p| p.schema.display_name.to_lowercase());
    let summary = summary_res.ok();
    let catalogs = catalog::project(&plugins, summary.as_ref());
    let all_items = media_res.unwrap_or_default();
    let paths = detail_paths(&all_items);

    if q.is_empty() {
        let body = FindTemplate {
            q: &q,
            encoded_q: String::new(),
            csrf: &sess.csrf_token,
            library_matches: Vec::new(),
            online_results: None,
            other_libs: Vec::new(),
        }
        .render()
        .expect("render find page");
        let html = dashboard::shell(&sess, "Search media", &body, &plugins, summary.as_ref());
        return security_headers_html(StatusCode::OK, html);
    }

    let needle = q.to_ascii_lowercase();
    let library_matches: Vec<FindLibraryMatch> = all_items
        .iter()
        .filter(|item| {
            if item.title.to_ascii_lowercase().contains(&needle) {
                return true;
            }
            let Some(lib) = catalogs.iter().find(|c| c.name == item.library_slug) else {
                return false;
            };
            let searchable_fields: Vec<&str> = lib
                .schema
                .fields
                .iter()
                .filter(|f| f.searchable)
                .map(|f| f.name.as_str())
                .collect();
            if searchable_fields.is_empty() {
                return false;
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(&item.properties_json) else {
                return false;
            };
            searchable_fields.iter().any(|fname| {
                obj.get(*fname)
                    .map(|v| v.to_string().to_ascii_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
        })
        .map(|item| {
            let lib_label = catalogs
                .iter()
                .find(|c| c.name == item.library_slug)
                .map(|c| c.schema.display_name.as_str())
                .unwrap_or(&item.library_slug);
            FindLibraryMatch {
                href: paths[&item.id].clone(),
                artwork: dashboard::artwork(item),
                title: item.title.clone(),
                library_label: lib_label.to_owned(),
            }
        })
        .collect();

    let online_results = if let Some(movie_lib) = catalogs
        .iter()
        .find(|p| p.schema.media_type == "movie" && p.enrich_enabled)
    {
        let mut known_tmdb: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for row in all_items
            .iter()
            .filter(|r| r.media_type == "movie" && r.library_slug == movie_lib.name)
        {
            if let Ok(props) = serde_json::from_str::<serde_json::Value>(&row.properties_json)
                && let Some(id) = props["tmdb_id"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| props["tmdb_id"].as_u64())
            {
                known_tmdb.insert(id);
            }
        }
        let search_state = match state
            .api
            .movie_match(&annatarr_core::movies::MovieRequest::Search {
                plugin: movie_lib.name.clone(),
                title: q.clone(),
            })
            .await
        {
            Ok(val) => {
                let hits = serde_json::from_value::<Vec<annatarr_core::movies::Candidate>>(val)
                    .unwrap_or_default();
                if hits.is_empty() {
                    OnlineSearchState::Empty
                } else {
                    OnlineSearchState::Hits(
                        hits.into_iter()
                            .map(|hit| {
                                let in_library = known_tmdb.contains(&hit.id);
                                let choice_json = if in_library {
                                    String::new()
                                } else {
                                    serde_json::json!({
                                        "id": hit.id,
                                        "year": hit.year,
                                        "title": hit.title,
                                    })
                                    .to_string()
                                };
                                FindOnlineHit {
                                    id: hit.id,
                                    year: hit.year,
                                    title: hit.title,
                                    in_library,
                                    choice_json,
                                }
                            })
                            .collect(),
                    )
                }
            }
            Err(err) => OnlineSearchState::Error(err.to_string()),
        };
        Some(FindOnlineResults {
            library_display: movie_lib.schema.display_name.clone(),
            plugin_name: movie_lib.name.clone(),
            state: search_state,
        })
    } else {
        None
    };

    let other_libs = catalogs
        .iter()
        .filter(|p| p.schema.media_type != "movie")
        .map(|lib| FindOtherLibrary {
            name: &lib.name,
            display_name: &lib.schema.display_name,
        })
        .collect();
    let encoded_q =
        percent_encoding::utf8_percent_encode(&q, percent_encoding::NON_ALPHANUMERIC).to_string();
    let body = FindTemplate {
        q: &q,
        encoded_q,
        csrf: &sess.csrf_token,
        library_matches,
        online_results,
        other_libs,
    }
    .render()
    .expect("render find page");

    let html = dashboard::shell(&sess, "Search media", &body, &plugins, summary.as_ref());
    security_headers_html(StatusCode::OK, html)
}

#[derive(Debug, Deserialize)]
pub(super) struct LibraryQuery {
    view: Option<String>,
    q: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    sort: Option<String>,
    #[serde(default)]
    dir: Option<String>,
}

pub(super) struct LibOption {
    pub(super) label: &'static str,
    pub(super) href: String,
    pub(super) active: bool,
}

pub(super) struct LibraryFooter {
    pub(super) total_items: usize,
    pub(super) total_files: usize,
    pub(super) monitored_count: usize,
    pub(super) unmonitored_count: usize,
    pub(super) total_size: String,
}

struct LibraryTableRow {
    id: i64,
    title: String,
    monitored: bool,
    cells: Vec<String>,
    enrich_status: String,
    href: String,
}

enum LibraryCollection<'a> {
    Empty,
    Grid(String),
    Table {
        headers: Vec<&'a str>,
        rows: Vec<LibraryTableRow>,
    },
}

#[derive(Template)]
#[template(path = "library.html")]
struct LibraryPageTemplate<'a> {
    display_name: &'a str,
    plugin_name: &'a str,
    search_q: &'a str,
    layout: &'a str,
    is_posters: bool,
    is_covers: bool,
    is_table: bool,
    enrich_enabled: bool,
    csrf: &'a str,
    collection: LibraryCollection<'a>,
    subtitle_summary: String,
    add_href: String,
    active_filter: &'static str,
    active_sort: &'static str,
    active_dir: &'static str,
    active_filter_label: &'static str,
    filter_is_active: bool,
    filter_options: Vec<LibOption>,
    active_sort_label: &'static str,
    sort_dir_icon: &'static str,
    sort_options: Vec<LibOption>,
    az_letters: Vec<String>,
    footer: LibraryFooter,
    has_items: bool,
}

struct EnrichedLibraryItem<'a> {
    item: &'a MediaItemRow,
    props: serde_json::Value,
    has_files: bool,
    size_bytes: i64,
    in_queue: bool,
    monitored: bool,
    status_kind: &'static str,
    status_label: &'static str,
    status_rank: u8,
    year_num: i64,
    year: String,
    tmdb_rating: Option<f64>,
    imdb_rating: Option<f64>,
    rt_rating: Option<f64>,
    ratings: String,
    quality: String,
    size_text: String,
    release_date: String,
    studio: String,
    certification: String,
}

fn normalize_for_queue(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '.' | '_' | '-' => ' ',
            _ => c.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn json_f64(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite() && *n > 0.0)
}

fn build_library_href(
    plugin_name: &str,
    view: Option<&str>,
    q: &str,
    filter: &str,
    sort: &str,
    dir: &str,
) -> String {
    let mut params: Vec<String> = Vec::new();
    if let Some(v) = view {
        params.push(format!("view={v}"));
    }
    if !q.trim().is_empty() {
        let encoded =
            percent_encoding::utf8_percent_encode(q.trim(), percent_encoding::NON_ALPHANUMERIC);
        params.push(format!("q={encoded}"));
    }
    if filter != "all" {
        params.push(format!("filter={filter}"));
    }
    if sort != "title" || dir != "asc" {
        params.push(format!("sort={sort}"));
        params.push(format!("dir={dir}"));
    }
    if params.is_empty() {
        format!("/library/{plugin_name}")
    } else {
        format!("/library/{plugin_name}?{}", params.join("&"))
    }
}

fn default_sort_dir(sort: &str) -> &'static str {
    match sort {
        "title" | "status" | "studio" | "certification" => "asc",
        _ => "desc",
    }
}

fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, desc: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            let ord = x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
            if desc { ord.reverse() } else { ord }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_opt_str(a: &str, b: &str, desc: bool) -> std::cmp::Ordering {
    match (a.is_empty(), b.is_empty()) {
        (false, false) => {
            let ord = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
            if desc { ord.reverse() } else { ord }
        }
        (false, true) => std::cmp::Ordering::Less,
        (true, false) => std::cmp::Ordering::Greater,
        (true, true) => std::cmp::Ordering::Equal,
    }
}

fn title_letter_bucket(title: &str) -> String {
    for ch in title.chars() {
        if ch.is_ascii_alphabetic() {
            return ch.to_ascii_uppercase().to_string();
        }
        if ch.is_ascii_digit() {
            return "#".to_owned();
        }
    }
    "#".to_owned()
}

pub(super) async fn library_page(
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin_name): Path<String>,
    Query(query): Query<LibraryQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };

    if let Some(slug) = catalog::legacy(&state, &plugin_name).await {
        let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
        return Redirect::to(&format!("/library/{slug}{query}")).into_response();
    }
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        let html = render_layout(
            &state,
            &sess,
            "Not Found",
            &card_error("div", "Plugin not found", None, false, None),
        )
        .await;
        return security_headers_html(StatusCode::NOT_FOUND, html);
    };

    let (media_res, files_res, queue_res) = tokio::join!(
        state.api.list_media(Some(&loaded.name)),
        state.api.list_discovered_files(Some(&loaded.name)),
        state.api.queue(),
    );
    let all_items = media_res.unwrap_or_default();
    let files = files_res.unwrap_or_default();
    let queued_titles: Vec<String> = queue_res
        .ok()
        .map(|snap| {
            snap.queue
                .into_iter()
                .map(|q| normalize_for_queue(&q.title))
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let paths = detail_paths(&all_items);
    let movie_ids: std::collections::HashSet<i64> = all_items
        .iter()
        .filter(|m| m.media_type == "movie")
        .map(|m| m.id)
        .collect();
    let item_ids: std::collections::HashSet<i64> = all_items.iter().map(|m| m.id).collect();

    let mut file_stats: std::collections::HashMap<i64, (usize, i64)> =
        std::collections::HashMap::new();
    let mut total_files: usize = 0;
    let mut total_size_bytes: i64 = 0;
    for f in &files {
        let mut matched_any = false;
        let size = f.size_bytes.max(0);
        for &mid in &f.linked_media_ids {
            if item_ids.contains(&mid) {
                let entry = file_stats.entry(mid).or_insert((0, 0));
                entry.0 += 1;
                entry.1 += size;
                matched_any = true;
            }
        }
        if !matched_any
            && let Some(mid) = f.suggested_media_id
            && !movie_ids.contains(&mid)
            && item_ids.contains(&mid)
        {
            let entry = file_stats.entry(mid).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += size;
            matched_any = true;
        }
        if matched_any {
            total_files += 1;
            total_size_bytes += size;
        }
    }

    let total_items = all_items.len();
    let monitored_count = all_items.iter().filter(|i| i.monitored != 0).count();
    let unmonitored_count = total_items.saturating_sub(monitored_count);
    let total_size = format_bytes(total_size_bytes);
    let title_word = if total_items == 1 { "title" } else { "titles" };
    let subtitle_summary = if total_size_bytes > 0 {
        format!("{total_items} {title_word} · {total_size}")
    } else if total_items > 0 {
        format!("{total_items} {title_word}")
    } else {
        String::new()
    };
    let footer = LibraryFooter {
        total_items,
        total_files,
        monitored_count,
        unmonitored_count,
        total_size,
    };

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let mut enriched: Vec<EnrichedLibraryItem<'_>> = all_items
        .iter()
        .map(|item| {
            let props: serde_json::Value =
                serde_json::from_str(&item.properties_json).unwrap_or_default();
            let (file_count, size_bytes) = file_stats.get(&item.id).copied().unwrap_or((0, 0));
            let has_files = file_count > 0;
            let monitored = item.monitored != 0;
            let norm_title = normalize_for_queue(&item.title);
            let in_queue = norm_title.len() >= 3
                && queued_titles.iter().any(|qt| qt.contains(&norm_title));
            let release_date = props["release_date"]
                .as_str()
                .or_else(|| props["first_air_date"].as_str())
                .map(|s| s.get(..10).unwrap_or(s).trim().to_owned())
                .unwrap_or_default();
            let (status_kind, status_label, status_rank) = if in_queue {
                ("queued", "Queued", 0)
            } else if has_files && monitored {
                ("downloaded-monitored", "Downloaded", 1)
            } else if has_files {
                ("downloaded-unmonitored", "Downloaded", 2)
            } else if !release_date.is_empty() && release_date.as_str() > today.as_str() {
                ("unreleased", "Unreleased", 3)
            } else if monitored {
                ("missing-monitored", "Missing", 4)
            } else {
                ("missing-unmonitored", "Missing", 5)
            };

            let year = props
                .get("year")
                .and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
                })
                .or_else(|| release_date.get(..4).map(str::to_owned))
                .unwrap_or_default();
            let year_num = year.parse::<i64>().unwrap_or(0);

            let tmdb_rating = json_f64(props.get("tmdb_rating"));
            let imdb_rating = json_f64(props.get("imdb_rating"));
            let rt_rating = json_f64(props.get("rotten_tomatoes_rating"));
            let mut rating_parts = Vec::new();
            if let Some(v) = tmdb_rating {
                rating_parts.push(format!("TMDB {v:.1}"));
            }
            if let Some(v) = imdb_rating {
                rating_parts.push(format!("IMDb {v:.1}"));
            }
            if let Some(v) = rt_rating {
                rating_parts.push(format!("RT {v:.0}%"));
            }
            let ratings = rating_parts.join(" · ");

            let quality = props
                .get("quality_cutoff")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                .unwrap_or_default()
                .to_owned();
            let size_text = if size_bytes > 0 {
                format_bytes(size_bytes)
            } else {
                String::new()
            };
            let studio = {
                let s = format_prop_for_display(props.get("studio"));
                if !s.is_empty() {
                    s
                } else {
                    format_prop_for_display(props.get("network"))
                }
            };
            let certification = presentation::certification(&props).unwrap_or_default();

            EnrichedLibraryItem {
                item,
                props,
                has_files,
                size_bytes,
                in_queue,
                monitored,
                status_kind,
                status_label,
                status_rank,
                year_num,
                year,
                tmdb_rating,
                imdb_rating,
                rt_rating,
                ratings,
                quality,
                size_text,
                release_date,
                studio,
                certification,
            }
        })
        .collect();

    let search_q = query.q.unwrap_or_default();
    if !search_q.trim().is_empty() {
        let needle = search_q.trim().to_ascii_lowercase();
        let searchable_fields: Vec<&str> = loaded
            .schema
            .fields
            .iter()
            .filter(|f| f.searchable)
            .map(|f| f.name.as_str())
            .collect();
        enriched.retain(|entry| {
            if entry.item.title.to_ascii_lowercase().contains(&needle) {
                return true;
            }
            searchable_fields.iter().any(|fname| {
                entry
                    .props
                    .get(*fname)
                    .map(|v| v.to_string().to_ascii_lowercase().contains(&needle))
                    .unwrap_or(false)
            })
        });
    }

    const FILTERS: &[(&str, &str)] = &[
        ("all", "All"),
        ("monitored", "Monitored Only"),
        ("unmonitored", "Unmonitored"),
        ("downloaded", "Downloaded"),
        ("missing", "Missing"),
        ("queued", "Queued"),
    ];
    let (active_filter, active_filter_label) = FILTERS
        .iter()
        .copied()
        .find(|(v, _)| query.filter.as_deref() == Some(*v))
        .unwrap_or(("all", "All"));
    let filter_is_active = active_filter != "all";

    match active_filter {
        "monitored" => enriched.retain(|e| e.monitored),
        "unmonitored" => enriched.retain(|e| !e.monitored),
        "downloaded" => enriched.retain(|e| e.has_files),
        "missing" => enriched.retain(|e| !e.has_files && !e.in_queue),
        "queued" => enriched.retain(|e| e.in_queue),
        _ => {}
    }

    const SORTS: &[(&str, &str)] = &[
        ("title", "Title"),
        ("year", "Year"),
        ("added", "Date Added"),
        ("release_date", "Release Date"),
        ("status", "Status"),
        ("tmdb", "TMDB Rating"),
        ("imdb", "IMDb Rating"),
        ("rt", "Rotten Tomatoes"),
        ("size", "Size"),
        ("studio", "Studio"),
        ("certification", "Certification"),
    ];
    let (active_sort, active_sort_label) = SORTS
        .iter()
        .copied()
        .find(|(v, _)| query.sort.as_deref() == Some(*v))
        .unwrap_or(("title", "Title"));
    let active_dir = match query.dir.as_deref() {
        Some("asc") => "asc",
        Some("desc") => "desc",
        _ => default_sort_dir(active_sort),
    };
    let desc = active_dir == "desc";
    let sort_dir_icon = if desc { "↓" } else { "↑" };

    enriched.sort_by(|a, b| {
        let primary = match active_sort {
            "year" => {
                if desc {
                    b.year_num.cmp(&a.year_num)
                } else {
                    a.year_num.cmp(&b.year_num)
                }
            }
            "added" => {
                if desc {
                    b.item.id.cmp(&a.item.id)
                } else {
                    a.item.id.cmp(&b.item.id)
                }
            }
            "release_date" => cmp_opt_str(&a.release_date, &b.release_date, desc),
            "status" => {
                if desc {
                    b.status_rank.cmp(&a.status_rank)
                } else {
                    a.status_rank.cmp(&b.status_rank)
                }
            }
            "tmdb" => cmp_opt_f64(a.tmdb_rating, b.tmdb_rating, desc),
            "imdb" => cmp_opt_f64(a.imdb_rating, b.imdb_rating, desc),
            "rt" => cmp_opt_f64(a.rt_rating, b.rt_rating, desc),
            "size" => {
                if desc {
                    b.size_bytes.cmp(&a.size_bytes)
                } else {
                    a.size_bytes.cmp(&b.size_bytes)
                }
            }
            "studio" => cmp_opt_str(&a.studio, &b.studio, desc),
            "certification" => cmp_opt_str(&a.certification, &b.certification, desc),
            _ => {
                let ord = a
                    .item
                    .title
                    .to_ascii_lowercase()
                    .cmp(&b.item.title.to_ascii_lowercase());
                if desc { ord.reverse() } else { ord }
            }
        };
        primary.then_with(|| {
            a.item
                .title
                .to_ascii_lowercase()
                .cmp(&b.item.title.to_ascii_lowercase())
        })
    });

    let hints = &loaded.schema.ui.library;
    let explicit_view = match query.view.as_deref() {
        Some(view @ ("poster_grid" | "cover_grid" | "data_table")) => Some(view),
        _ => None,
    };
    let layout = explicit_view.unwrap_or(&hints.layout);

    let filter_options: Vec<LibOption> = FILTERS
        .iter()
        .map(|&(value, label)| LibOption {
            label,
            href: build_library_href(
                &loaded.name,
                explicit_view,
                &search_q,
                value,
                active_sort,
                active_dir,
            ),
            active: value == active_filter,
        })
        .collect();

    let sort_options: Vec<LibOption> = SORTS
        .iter()
        .map(|&(value, label)| {
            let next_dir = if value == active_sort {
                if active_dir == "asc" { "desc" } else { "asc" }
            } else {
                default_sort_dir(value)
            };
            LibOption {
                label,
                href: build_library_href(
                    &loaded.name,
                    explicit_view,
                    &search_q,
                    active_filter,
                    value,
                    next_dir,
                ),
                active: value == active_sort,
            }
        })
        .collect();

    let mut az_letters = Vec::new();
    let compute_az = active_sort == "title"
        && matches!(layout, "poster_grid" | "cover_grid")
        && enriched.len() >= 12;

    let collection = if enriched.is_empty() {
        LibraryCollection::Empty
    } else if matches!(layout, "poster_grid" | "cover_grid") {
        let layout_class = if layout == "cover_grid" {
            "covers"
        } else {
            "posters"
        };
        let mut seen_letters = std::collections::HashSet::new();
        let cards: Vec<presentation::MediaCard> = enriched
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let subtitle = hints
                    .subtitle
                    .as_ref()
                    .map(|k| format_prop_for_display(entry.props.get(k)))
                    .unwrap_or_default();
                let badges = hints
                    .badges
                    .iter()
                    .map(|k| format_prop_for_display(entry.props.get(k)))
                    .filter(|t| !t.is_empty())
                    .collect();
                let letter_anchor = if compute_az {
                    let bucket = title_letter_bucket(&entry.item.title);
                    if seen_letters.insert(bucket.clone()) {
                        az_letters.push(bucket.clone());
                        Some(bucket)
                    } else {
                        None
                    }
                } else {
                    None
                };
                presentation::MediaCard {
                    id: entry.item.id,
                    detail: paths[&entry.item.id].clone(),
                    image: dashboard::artwork_with_loading(entry.item, idx >= 12),
                    title: entry.item.title.clone(),
                    status: if entry.monitored {
                        "Monitored".to_owned()
                    } else {
                        "Paused".to_owned()
                    },
                    subtitle,
                    badges,
                    status_kind: entry.status_kind,
                    status_label: entry.status_label,
                    year: entry.year.clone(),
                    ratings: entry.ratings.clone(),
                    quality: entry.quality.clone(),
                    size_text: entry.size_text.clone(),
                    release_date: entry.release_date.clone(),
                    studio: entry.studio.clone(),
                    monitored: entry.monitored,
                    letter_anchor,
                }
            })
            .collect();
        LibraryCollection::Grid(presentation::media_grid(
            &loaded.name,
            layout_class,
            cards,
            &sess.csrf_token,
            loaded.enrich_enabled,
        ))
    } else {
        let columns = presentation::fields(&loaded.schema, &hints.columns);
        let headers = columns.iter().map(|f| f.label.as_str()).collect();
        let rows = enriched
            .iter()
            .map(|entry| {
                let cells = columns
                    .iter()
                    .map(|f| format_prop_for_display(entry.props.get(&f.name)))
                    .collect();
                LibraryTableRow {
                    id: entry.item.id,
                    title: entry.item.title.clone(),
                    monitored: entry.monitored,
                    cells,
                    enrich_status: entry
                        .item
                        .enrich_status
                        .clone()
                        .unwrap_or_else(|| "-".into()),
                    href: paths[&entry.item.id].clone(),
                }
            })
            .collect();
        LibraryCollection::Table { headers, rows }
    };
    let body = LibraryPageTemplate {
        display_name: &loaded.schema.display_name,
        plugin_name: &loaded.name,
        search_q: &search_q,
        layout,
        is_posters: layout == "poster_grid",
        is_covers: layout == "cover_grid",
        is_table: layout == "data_table",
        enrich_enabled: loaded.enrich_enabled,
        csrf: &sess.csrf_token,
        collection,
        subtitle_summary,
        add_href: format!("/library/{}/add", loaded.name),
        active_filter,
        active_sort,
        active_dir,
        active_filter_label,
        filter_is_active,
        filter_options,
        active_sort_label,
        sort_dir_icon,
        sort_options,
        az_letters,
        footer,
        has_items: total_items > 0,
    }
    .render()
    .expect("render library page");
    let page = render_layout(&state, &sess, &loaded.schema.display_name, &body).await;
    security_headers_html(StatusCode::OK, page)
}

#[derive(serde::Deserialize)]
pub(super) struct AddQuery {
    title: Option<String>,
    mode: Option<String>,
}

enum AddMode<'a> {
    Import {
        submit_label: &'a str,
        help_text: &'a str,
        files_html: String,
    },
    New {
        search_html: String,
        suggested_title: &'a str,
        monitored: bool,
        form_fields_html: String,
    },
}

#[derive(Template)]
#[template(path = "media-add.html")]
struct MediaAddTemplate<'a> {
    display_name: &'a str,
    plugin_name: &'a str,
    csrf: &'a str,
    is_new: bool,
    is_import: bool,
    mode: AddMode<'a>,
}

pub(super) async fn media_add_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
    Query(query): Query<AddQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(slug) = catalog::legacy(&state, &plugin).await {
        let suffix = if query.mode.as_deref() == Some("import") {
            "?mode=import"
        } else {
            ""
        };
        return Redirect::to(&format!("/library/{slug}/add{suffix}")).into_response();
    }
    let Some(loaded) = catalog::schemas(&state)
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|p| p.name == plugin)
    else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            error_page("Plugin not found", None, None),
        );
    };
    let catalog = state
        .api
        .summary()
        .await
        .ok()
        .and_then(|s| s.catalogs.into_iter().find(|c| c.slug == plugin));
    let monitored = catalog.as_ref().is_none_or(|c| c.monitored);
    let importing = query.mode.as_deref() == Some("import");
    let mode = if importing {
        let movie = loaded.schema.media_type == "movie";
        let files_html = import_panel(&state, &plugin, &sess.csrf_token, movie).await;
        let (submit_label, help_text) = if movie {
            (
                "Scan folder for review",
                "Review and confirm each movie before linking it. Files stay in place.",
            )
        } else {
            (
                "Add folder and match files",
                "Scan subfolders, match files to existing titles and add new titles automatically. Files stay in place.",
            )
        };
        AddMode::Import {
            submit_label,
            help_text,
            files_html,
        }
    } else {
        let suggested = query.title.as_deref().unwrap_or_default();
        let search_html = if loaded.schema.media_type == "movie" && loaded.enrich_enabled {
            matching::form(&plugin, &sess.csrf_token, suggested, None, None)
        } else {
            String::new()
        };
        let form_fields_html = render_schema_form_fields(
            &loaded.schema,
            None,
            catalog.as_ref().map(|c| c.quality.as_str()),
        );
        AddMode::New {
            search_html,
            suggested_title: suggested,
            monitored,
            form_fields_html,
        }
    };
    let body = MediaAddTemplate {
        display_name: &loaded.schema.display_name,
        plugin_name: &plugin,
        csrf: &sess.csrf_token,
        is_new: !importing,
        is_import: importing,
        mode,
    }
    .render()
    .expect("render media add page");
    let page = render_layout(
        &state,
        &sess,
        &format!("Add to {}", loaded.schema.display_name),
        &body,
    )
    .await;
    security_headers_html(StatusCode::OK, page)
}

struct ImportRow {
    file_id: i64,
    suggested_title: String,
    parsed_props: String,
    quality: String,
    size: String,
    file_path: String,
    confirm_label: Option<&'static str>,
    match_form: Option<String>,
}

enum ImportPanelState {
    Error,
    Empty,
    Rows(Vec<ImportRow>),
}

#[derive(Template)]
#[template(path = "import-panel.html")]
struct ImportPanelTemplate<'a> {
    plugin: &'a str,
    csrf: &'a str,
    state: ImportPanelState,
}

pub(super) async fn import_panel(
    state: &WebState,
    plugin: &str,
    csrf: &str,
    movie: bool,
) -> String {
    let Ok(files) = state.api.list_discovered_files(Some(plugin)).await else {
        return ImportPanelTemplate {
            plugin,
            csrf,
            state: ImportPanelState::Error,
        }
        .render()
        .expect("render import panel");
    };
    let rows: Vec<ImportRow> = files
        .into_iter()
        .filter(|f| f.linked_media_ids.is_empty())
        .map(|f| {
            let label = if movie && f.suggested_media_id.is_some() {
                "Confirm suggested link"
            } else if movie {
                "Confirm parsed title"
            } else if f.suggested_media_id.is_some() {
                "Link to existing"
            } else {
                "Import as new"
            };
            let confirm_label =
                if movie && f.suggested_media_id.is_none() && f.suggested_properties["year"].is_null()
                {
                    None
                } else {
                    Some(label)
                };
            let match_form = movie.then(|| {
                matching::form(plugin, csrf, &f.suggested_title, Some(f.file_id), None)
            });
            ImportRow {
                file_id: f.file_id,
                suggested_title: f.suggested_title,
                parsed_props: format_discovered_props(&f.suggested_properties),
                quality: f.quality.unwrap_or_else(|| "-".into()),
                size: format_bytes(f.size_bytes),
                file_path: f.file_path,
                confirm_label,
                match_form,
            }
        })
        .collect();
    let panel_state = if rows.is_empty() {
        ImportPanelState::Empty
    } else {
        ImportPanelState::Rows(rows)
    };
    ImportPanelTemplate {
        plugin,
        csrf,
        state: panel_state,
    }
    .render()
    .expect("render import panel")
}

#[derive(Template)]
#[template(path = "file-button.html")]
struct FileButtonTemplate<'a> {
    file_id: i64,
    label: &'a str,
}

pub(super) fn file_button(file: &DiscoveredFileView, label: &str) -> String {
    FileButtonTemplate {
        file_id: file.file_id,
        label,
    }
    .render()
    .expect("render file button")
}

#[derive(Template)]
#[template(path = "file-dialog.html")]
struct FileDialogTemplate<'a> {
    file_id: i64,
    title: &'a str,
    location: &'a str,
    path: &'a str,
    size: String,
    quality: &'a str,
    kind: &'static str,
}

pub(super) fn file_dialog(file: &DiscoveredFileView, title: &str, location: &str) -> String {
    let kind = if file.linked_media_ids.is_empty() {
        "Suggested match"
    } else {
        "Linked"
    };
    FileDialogTemplate {
        file_id: file.file_id,
        title,
        location,
        path: &file.file_path,
        size: format_bytes(file.size_bytes),
        quality: file.quality.as_deref().unwrap_or("Unknown"),
        kind,
    }
    .render()
    .expect("render file dialog")
}

pub(super) async fn discovered_file_add_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, file_id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if !state
        .api
        .list_discovered_files(Some(&plugin_name))
        .await
        .is_ok_and(|files| {
            files
                .iter()
                .any(|f| f.file_id == file_id && f.library_slug == plugin_name)
        })
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(err) = state.api.add_discovered_file(file_id).await {
        let msg = err.to_string();
        let html = render_layout(
            &state,
            &sess,
            "Add Discovered File Error",
            &card_error(
                "div",
                "Add Discovered File Error",
                Some(&msg),
                true,
                Some((&format!("/library/{plugin_name}"), "Back")),
            ),
        )
        .await;
        return security_headers_html(StatusCode::BAD_REQUEST, html);
    }
    Redirect::to(&format!("/library/{plugin_name}")).into_response()
}

pub(super) async fn media_create_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin_name): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }

    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            error_page("Plugin not found", None, None),
        );
    };

    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let properties = match extract_schema_properties(&loaded.schema, &fields) {
        Ok(p) => p,
        Err(err) => {
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                inline_error(&err.to_string()),
            );
        }
    };

    if let Err(err) = state
        .api
        .create_media(&CreateMediaRequest {
            plugin_name: loaded.name.clone(),
            title,
            monitored,
            properties,
            enrich: false,
        })
        .await
    {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            inline_error(&err.to_string()),
        );
    }

    Redirect::to(&format!("/library/{}", loaded.name)).into_response()
}

struct EntityControl {
    media_id: i64,
    entity_id: i64,
    monitored: bool,
    next_monitored: bool,
}

enum EntityTitle {
    Button(String),
    Text(String),
}

struct EntityRow {
    title: EntityTitle,
    date: String,
    quality_buttons: Vec<String>,
    status: &'static str,
    media_id: i64,
    entity_id: i64,
    monitored: bool,
    next_monitored: bool,
}

struct EntityGroup {
    name: Option<String>,
    available: usize,
    total: usize,
    control: Option<EntityControl>,
    rows: Vec<EntityRow>,
}

#[derive(Template)]
#[template(path = "entity-panel.html")]
struct EntityPanelTemplate<'a> {
    plugin_name: &'a str,
    csrf: &'a str,
    expanded: bool,
    groups: Vec<EntityGroup>,
}

pub(super) fn entity_panel(
    plugin: &LoadedPlugin,
    nodes: &[Entity],
    csrf: &str,
    expanded: bool,
    files: &[DiscoveredFileView],
    labels: &mut HashMap<i64, Vec<String>>,
) -> String {
    let mut by_entity = HashMap::<i64, Vec<&DiscoveredFileView>>::new();
    for file in files {
        for &id in &file.linked_entity_ids {
            by_entity.entry(id).or_default().push(file);
        }
    }
    let mut controls = HashMap::new();
    let mut paths = HashMap::new();
    let accordion = plugin
        .schema
        .ui
        .sections
        .iter()
        .find(|s| s.component == "accordion");
    let mut groups = BTreeMap::<i64, Vec<EntityRow>>::new();
    let mut group_of = HashMap::new();
    let mut counts = HashMap::<i64, (usize, usize)>::new();
    for node in nodes {
        let Some(parent) = node.parent_id else {
            continue;
        };
        let label = plugin
            .schema
            .fields
            .iter()
            .find(|f| f.name == node.kind)
            .map(|f| f.label.as_str())
            .unwrap_or(&node.kind);
        let prefix = paths
            .get(&parent)
            .map(|s| format!("{s} / "))
            .unwrap_or_default();
        let name = format!("{prefix}{label} {}", node.value);
        paths.insert(node.id, name.clone());
        let status = if node.effective {
            "Monitored"
        } else if node.monitored {
            "Paused by parent"
        } else {
            "Paused"
        };
        let group = if accordion.is_some_and(|s| {
            s.entity
                .as_ref()
                .map_or(node.depth == 1, |v| v == &node.kind)
        }) {
            node.id
        } else {
            *group_of.get(&parent).unwrap_or(&0)
        };
        group_of.insert(node.id, group);
        if node.depth as usize == plugin.schema.hierarchy.len() {
            let (available, total) = counts.entry(group).or_default();
            *available += usize::from(node.file_count > 0);
            *total += 1;
        }
        let linked = by_entity
            .get(&node.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if group == node.id {
            controls.insert(
                group,
                EntityControl {
                    media_id: node.media_id,
                    entity_id: node.id,
                    monitored: node.monitored,
                    next_monitored: !node.monitored,
                },
            );
            groups.entry(group).or_default();
            if linked.is_empty() {
                continue;
            }
        }
        let label = match node.title.as_deref().filter(|v| !v.is_empty()) {
            Some(title) => format!("{} · {title}", node.value),
            None => format!("{label} {}", node.value),
        };
        let date = node.air_date.clone().unwrap_or_else(|| "—".into());
        let mut quality_buttons = Vec::new();
        for (index, file) in linked.iter().enumerate() {
            labels.entry(file.file_id).or_default().push(name.clone());
            let mut text = file.quality.clone().unwrap_or_else(|| "File".into());
            if linked.len() > 1 {
                text.push_str(&format!(" · {}", index + 1));
            }
            quality_buttons.push(file_button(file, &text));
        }
        let title = if let [file] = linked {
            EntityTitle::Button(file_button(file, &label))
        } else {
            EntityTitle::Text(label)
        };
        groups.entry(group).or_default().push(EntityRow {
            title,
            date,
            quality_buttons,
            status,
            media_id: node.media_id,
            entity_id: node.id,
            monitored: node.monitored,
            next_monitored: !node.monitored,
        });
    }
    let groups = groups
        .into_iter()
        .map(|(id, rows)| {
            let (available, total) = counts.get(&id).copied().unwrap_or_default();
            EntityGroup {
                name: paths.get(&id).cloned(),
                available,
                total,
                control: controls.remove(&id),
                rows,
            }
        })
        .collect();
    EntityPanelTemplate {
        plugin_name: &plugin.name,
        csrf,
        expanded,
        groups,
    }
    .render()
    .expect("render entity panel")
}

pub(super) async fn entity_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin, id, child)): Path<(String, i64, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("Invalid CSRF token", None, None),
        );
    }
    let Some(enabled) = form_value(&fields, "monitored").and_then(|s| s.parse::<bool>().ok())
    else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page("Invalid monitoring value", None, None),
        );
    };
    let Ok(item) = state.api.get_media(id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if item.library_slug != plugin {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.api.monitor_entity(id, child, enabled).await.is_err() {
        return action_failed();
    }
    let path = redirect_path(&state, &item).await;
    let separator = if path.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{path}{separator}expand=true#monitoring")).into_response()
}

#[derive(serde::Deserialize)]
pub(super) struct DetailQuery {
    #[serde(default)]
    expand: bool,
    id: Option<i64>,
}

pub(super) fn title_slug(title: &str) -> String {
    let mut title = title.to_owned();
    if let Some((base, year)) = title.strip_suffix(')').and_then(|t| t.rsplit_once(" ("))
        && year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
    {
        title = format!("{base} {year}");
    }
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

pub(super) fn detail_path(item: &MediaItemRow) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    const SAFE: &percent_encoding::AsciiSet =
        &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'~');
    format!(
        "/library/{}/title/{}",
        utf8_percent_encode(&item.library_slug, SAFE),
        utf8_percent_encode(&title_slug(&item.title), SAFE)
    )
}

// Count before filtering so search results keep the same links as the full library.
pub(super) fn detail_paths(items: &[MediaItemRow]) -> HashMap<i64, String> {
    let mut paths = HashMap::new();
    let mut counts = HashMap::new();
    for item in items {
        let path = detail_path(item);
        *counts.entry(path.clone()).or_insert(0) += 1;
        paths.insert(item.id, path);
    }
    for (id, path) in &mut paths {
        if counts[path] > 1 {
            let _ = write!(path, "?id={id}");
        }
    }
    paths
}

pub(super) async fn redirect_path(state: &WebState, item: &MediaItemRow) -> String {
    let path = detail_path(item);
    if let Ok(items) = state.api.list_media(Some(&item.library_slug)).await
        && !items
            .iter()
            .any(|other| other.id != item.id && detail_path(other) == path)
    {
        return path;
    }
    format!("{path}?id={}", item.id)
}

pub(super) async fn legacy_detail(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin, id)): Path<(String, i64)>,
) -> Response {
    if state.validate_session(&headers).is_none() {
        return Redirect::to("/login").into_response();
    }
    match state.api.get_media(id).await {
        Ok(item) if item.library_slug == plugin || item.plugin_name == plugin => {
            Redirect::to(&redirect_path(&state, &item).await).into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct MediaFilePathRow {
    path: String,
    duration: String,
    button_html: String,
}

#[derive(Template)]
#[template(path = "media-file-paths.html")]
struct MediaFilePathsTemplate {
    rows: Vec<MediaFilePathRow>,
}

struct MonitoringLinks {
    expand_icon: String,
    query_id: Option<i64>,
    expanded: bool,
    next_expand: bool,
}

pub(super) async fn media_edit_page(
    Query(query): Query<DetailQuery>,
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, title)): Path<(String, String)>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(slug) = catalog::legacy(&state, &plugin_name).await {
        let path =
            percent_encoding::utf8_percent_encode(&title, percent_encoding::NON_ALPHANUMERIC);
        let suffix = query.id.map(|id| format!("?id={id}")).unwrap_or_default();
        return Redirect::to(&format!("/library/{slug}/title/{path}{suffix}")).into_response();
    }
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            error_page("Plugin not found", None, None),
        );
    };
    let Ok(items) = state.api.list_media(Some(&plugin_name)).await else {
        return action_failed();
    };
    let candidates = items
        .iter()
        .filter(|item| item.library_slug == plugin_name && query.id.is_none_or(|id| item.id == id));
    // Preserve exact legacy title links and never guess between duplicate slugs.
    let Some(item) = candidates
        .clone()
        .find(|item| item.title == title)
        .or_else(|| {
            let mut matches = candidates.filter(|item| title_slug(&item.title) == title);
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
        .cloned()
    else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            error_page("Item not found", None, None),
        );
    };
    let id = item.id;
    let mut labels = HashMap::new();
    let mut files = state.api.list_discovered_files(Some(&plugin_name)).await;
    if let Ok(rows) = &mut files {
        rows.retain(|f| {
            f.linked_media_ids.contains(&id)
                || (item.media_type != "movie" && f.suggested_media_id == Some(id))
        });
    }
    let rows = files.as_deref().unwrap_or_default();
    let hierarchy = if loaded.schema.hierarchy.is_empty() {
        String::new()
    } else {
        match state.api.entities(id).await {
            Ok(nodes) => entity_panel(
                &loaded,
                &nodes,
                &sess.csrf_token,
                query.expand,
                rows,
                &mut labels,
            ),
            Err(_) => "<p>Monitoring details unavailable.</p>".to_owned(),
        }
    };
    let props: serde_json::Value =
        serde_json::from_str(&item.properties_json).unwrap_or_else(|_| serde_json::json!({}));
    let fields_html = render_schema_form_fields(&loaded.schema, Some(&props), None);
    let mut dialogs = String::new();
    let mut file_summary_text: Option<String> = None;
    let mut file_summary_buttons: Vec<String> = Vec::new();
    let mut path_rows = Vec::new();
    if files.is_err() {
        file_summary_text = Some("File details unavailable".into());
    }
    for (index, file) in rows.iter().enumerate() {
        let location = if let Some(names) = labels.get(&file.file_id) {
            names.join(", ")
        } else {
            // Movies and files linked directly to the title have no episode row.
            let label = format!(
                "{} · {}",
                file.quality.as_deref().unwrap_or("File"),
                format_bytes(file.size_bytes)
            );
            let label = if rows.len() > 1 {
                format!("{} · {label}", index + 1)
            } else {
                label
            };
            if item.media_type == "movie" {
                let duration = matching::video_seconds(&state, file.file_id)
                    .await
                    .map(matching::length)
                    .unwrap_or_else(|| "Unavailable".into());
                path_rows.push(MediaFilePathRow {
                    path: file.file_path.clone(),
                    duration,
                    button_html: file_button(file, &label),
                });
            } else {
                file_summary_buttons.push(file_button(file, &label));
            }
            label
        };
        dialogs.push_str(&file_dialog(file, &item.title, &location));
    }
    let paths = if path_rows.is_empty() {
        String::new()
    } else {
        MediaFilePathsTemplate { rows: path_rows }
            .render()
            .expect("render media file paths")
    };
    if item.media_type == "movie" && !rows.is_empty() {
        file_summary_buttons.clear();
        file_summary_text = Some(if let [file] = rows {
            let size = format_bytes(file.size_bytes);
            if let Some(quality) = file.quality.as_deref().filter(|q| !q.is_empty()) {
                format!("1 file · {quality} · {size}")
            } else {
                format!("1 file · {size}")
            }
        } else {
            let total_size: i64 = rows.iter().map(|f| f.size_bytes).sum();
            format!("{} files · {}", rows.len(), format_bytes(total_size))
        });
    }
    let metadata = presentation::metadata(&loaded.schema, &props);

    let artwork = dashboard::artwork(&item);
    let backdrop = presentation::backdrop(&props);
    let (scores, reviews) = presentation::reviews(&props);
    let certification = presentation::certification(&props);
    let year = presentation::year(&props);
    let runtime_text = presentation::runtime_text(&props);
    let refresh_icon = (loaded.enrich_enabled
        && (item.media_type != "movie" || props["tmdb_id"].is_string()))
    .then(|| dashboard::icon("refresh"));
    let tvmaze_id = props
        .get("tvmaze_id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok());
    let monitoring = (!loaded.schema.hierarchy.is_empty()).then(|| MonitoringLinks {
        expand_icon: dashboard::icon("expand"),
        query_id: query.id,
        expanded: query.expand,
        next_expand: !query.expand,
    });
    let movie = item.media_type == "movie";
    let babel_enabled = if movie {
        state
            .api
            .plugins()
            .await
            .unwrap_or_default()
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case("babel") && p.enabled && !p.disabled_due_to_errors)
    } else {
        false
    };
    let file_facts = {
        let quality_raw = format_prop_for_display(props.get("quality_cutoff"));
        let quality_profile = if quality_raw.is_empty()
            || quality_raw.eq_ignore_ascii_case("none")
            || quality_raw.eq_ignore_ascii_case("any")
        {
            "Any".to_owned()
        } else {
            quality_raw
        };
        let size = (!rows.is_empty()).then(|| {
            let total_size: i64 = rows.iter().map(|f| f.size_bytes).sum();
            format_bytes(total_size)
        });
        let path = rows.first().map(|f| {
            std::path::Path::new(&f.file_path)
                .parent()
                .and_then(|p| p.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&f.file_path)
                .to_owned()
        });
        FileFacts {
            downloaded: !rows.is_empty(),
            quality_profile,
            size,
            path,
            babel_enabled,
        }
    };
    let trailer = if movie {
        presentation::trailer(&props, &item.title)
    } else {
        String::new()
    };
    let has_trailer = !trailer.is_empty();
    let credits = if movie {
        presentation::credits(&props)
    } else {
        String::new()
    };
    let overview_credits = if movie {
        presentation::overview_credits(&props)
    } else {
        String::new()
    };
    let nonce = if credits.is_empty() {
        String::new()
    } else {
        format!("{:032x}", rand::random::<u128>())
    };
    let body = MediaPage {
        title: &item.title,
        pname: &loaded.name,
        library: &loaded.schema.display_name,
        csrf: &sess.csrf_token,
        nonce: &nonce,
        id,
        movie,
        monitored: item.monitored != 0,
        files_failed: files.is_err(),
        edit: dashboard::icon("edit"),
        bookmark: dashboard::icon("bookmark"),
        refresh_icon,
        monitoring,
        backdrop,
        artwork,
        scores,
        certification,
        year,
        runtime_text,
        file_facts,
        file_summary_text,
        file_summary_buttons,
        dialogs,
        fields_html,
        metadata,
        paths,
        credits,
        overview_credits,
        reviews,
        trailer,
        tmdb: props.get("tmdb_id").is_some(),
        tvmaze_id,
        hierarchy,
    }
    .render()
    .expect("render media page");
    let page = render_layout(&state, &sess, &item.title, &body).await;
    let mut response = security_headers_html(StatusCode::OK, page);
    if !nonce.is_empty() || has_trailer {
        let mut policy = if nonce.is_empty() {
            STRICT_CSP.to_owned()
        } else {
            STRICT_CSP.replace(
                "script-src ",
                &format!("script-src 'nonce-{nonce}' 'strict-dynamic' "),
            )
        };
        if has_trailer {
            policy.push_str("; frame-src https://www.youtube-nocookie.com");
        }
        response.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(&policy).expect("valid content security policy"),
        );
    }
    response
}

struct FileFacts {
    downloaded: bool,
    quality_profile: String,
    size: Option<String>,
    path: Option<String>,
    babel_enabled: bool,
}

#[derive(Template)]
#[template(path = "media.html")]
struct MediaPage<'a> {
    title: &'a str,
    pname: &'a str,
    library: &'a str,
    csrf: &'a str,
    nonce: &'a str,
    id: i64,
    movie: bool,
    monitored: bool,
    files_failed: bool,
    refresh_icon: Option<String>,
    monitoring: Option<MonitoringLinks>,
    edit: String,
    backdrop: String,
    artwork: String,
    scores: String,
    certification: Option<String>,
    year: Option<String>,
    runtime_text: Option<String>,
    file_facts: FileFacts,
    bookmark: String,
    file_summary_text: Option<String>,
    file_summary_buttons: Vec<String>,
    dialogs: String,
    fields_html: String,
    metadata: String,
    paths: String,
    credits: String,
    overview_credits: String,
    reviews: String,
    trailer: String,
    tmdb: bool,
    tvmaze_id: Option<u64>,
    hierarchy: String,
}

const PROVIDER_FIELDS: &[&str] = &[
    "tmdb_credits",
    "tmdb_reviews",
    "backdrop_path",
    "tmdb_rating",
    "tmdb_votes",
    "imdb_rating",
    "rotten_tomatoes_rating",
    "youtube_trailer_id",
    "collection_id",
    "collection_name",
    "collection_overview",
    "collection_poster_path",
    "collection_parts",
];

pub(super) async fn media_edit_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    let Some(existing) = state
        .api
        .get_media(id)
        .await
        .ok()
        .filter(|m| m.library_slug == plugin_name)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            error_page("Plugin not found", None, None),
        );
    };
    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let Ok(mut properties) = extract_schema_properties(&loaded.schema, &fields) else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page("Invalid property values", None, None),
        );
    };

    let saved: serde_json::Value =
        serde_json::from_str(&existing.properties_json).unwrap_or_default();
    for &key in PROVIDER_FIELDS {
        if let Some(value) = saved.get(key) {
            properties[key] = value.clone();
        }
    }
    match state
        .api
        .update_media(
            id,
            &UpdateMediaRequest {
                title,
                monitored,
                properties,
            },
        )
        .await
    {
        Ok(item) => Redirect::to(&redirect_path(&state, &item).await).into_response(),
        Err(err) => security_headers_html(
            StatusCode::BAD_REQUEST,
            inline_error(&err.to_string()),
        ),
    }
}

pub(super) async fn media_monitor_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let wants_json = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"));
    let Some((_, sess)) = state.validate_session(&headers) else {
        if wants_json {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    let Some(existing) = state
        .api
        .get_media(id)
        .await
        .ok()
        .filter(|m| m.library_slug == plugin_name)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let monitored = match form_value(&fields, "monitored").as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => existing.monitored == 0,
    };
    let properties: serde_json::Value =
        serde_json::from_str(&existing.properties_json).unwrap_or_else(|_| serde_json::json!({}));
    match state
        .api
        .update_media(
            id,
            &UpdateMediaRequest {
                title: existing.title,
                monitored,
                properties,
            },
        )
        .await
    {
        Ok(updated) => {
            if wants_json {
                let body =
                    serde_json::json!({ "monitored": updated.monitored != 0 }).to_string();
                let mut resp = (StatusCode::OK, body).into_response();
                let h = resp.headers_mut();
                h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                h.insert(
                    CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(STRICT_CSP),
                );
                h.insert(
                    "X-Content-Type-Options",
                    HeaderValue::from_static("nosniff"),
                );
                h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
                resp
            } else {
                Redirect::to(&redirect_path(&state, &updated).await).into_response()
            }
        }
        Err(err) => security_headers_html(
            StatusCode::BAD_REQUEST,
            inline_error(&err.to_string()),
        ),
    }
}

pub(super) async fn media_delete_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if !state
        .api
        .get_media(id)
        .await
        .is_ok_and(|m| m.library_slug == plugin_name)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.api.delete_media(id).await.is_err() {
        return action_failed();
    }
    Redirect::to(&format!("/library/{plugin_name}")).into_response()
}

pub(super) async fn media_enrich_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id)): Path<(String, i64)>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if !state
        .api
        .get_media(id)
        .await
        .is_ok_and(|m| m.library_slug == plugin_name)
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Ok(item) = state.api.get_media(id).await
        && item.media_type == "movie"
    {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        if !props["tmdb_id"].is_string() {
            return Redirect::to(&redirect_path(&state, &item).await).into_response();
        }
    }
    match state.api.enrich_media(id).await {
        Ok(item) => Redirect::to(&redirect_path(&state, &item).await).into_response(),
        Err(error) => {
            let msg = error.to_string();
            let back = format!("/library/{plugin_name}/{id}/edit");
            let body = card_error(
                "section",
                "Metadata refresh failed",
                Some(&msg),
                false,
                Some((&back, "Back to details")),
            );
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                render_layout(&state, &sess, "Metadata refresh", &body).await,
            );
        }
    }
}

fn humanize_client_type(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "sabnzbd" => "SABnzbd".to_owned(),
        "qbittorrent" => "qBittorrent".to_owned(),
        "torznab" => "Torznab".to_owned(),
        "newznab" => "Newznab".to_owned(),
        "rss" => "RSS".to_owned(),
        _ => kind.to_owned(),
    }
}

fn state_badge_class(state: &str) -> &'static str {
    let s = state.to_ascii_lowercase();
    if s.contains("complete")
        || s.contains("import")
        || s.contains("approv")
        || s.contains("grab")
        || s.contains("active")
        || s.contains("seed")
        || s.contains("ok")
        || s.contains("accept")
    {
        "ok"
    } else if s.contains("fail")
        || s.contains("error")
        || s.contains("reject")
        || s.contains("revok")
        || s.contains("abort")
    {
        "danger"
    } else if s.contains("download")
        || s.contains("queue")
        || s.contains("pend")
        || s.contains("wait")
        || s.contains("review")
        || s.contains("pause")
        || s.contains("dry")
    {
        "warn"
    } else {
        "muted"
    }
}

fn humanize_state(state: &str) -> String {
    let mut out = String::with_capacity(state.len() + 4);
    for (i, ch) in state.chars().enumerate() {
        if ch == '_' || ch == '-' {
            out.push(' ');
        } else if i > 0 && ch.is_uppercase() && !out.ends_with(' ') {
            out.push(' ');
            out.push(ch.to_ascii_lowercase());
        } else if i == 0 {
            for c in ch.to_uppercase() {
                out.push(c);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_short_timestamp(ts: &str) -> String {
    if ts.len() >= 16 && ts.as_bytes().get(10) == Some(&b'T') {
        format!("{} {}", &ts[..10], &ts[11..16])
    } else if ts.len() >= 10 {
        ts[..10].to_owned()
    } else {
        ts.to_owned()
    }
}

struct MissingRow {
    href: String,
    title: String,
    library_name: String,
}

#[derive(Template)]
#[template(path = "missing.html")]
struct MissingTemplate {
    rows: Vec<MissingRow>,
}

pub(super) async fn missing_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let (Ok(mut items), Ok(files), Ok(plugins), summary) = tokio::join!(
        state.api.list_media(None),
        state.api.list_discovered_files(None),
        state.api.schemas(),
        state.api.summary(),
    ) else {
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            render_layout(
                &state,
                &sess,
                "Missing",
                &error_page("Missing", Some("Library data unavailable."), None),
            )
            .await,
        );
    };
    let summary = summary.ok();
    let catalogs = summary
        .as_ref()
        .map(|s| s.catalogs.as_slice())
        .unwrap_or_default();
    items.retain(|item| plugins.iter().any(|p| p.name == item.plugin_name));
    let movie_ids: std::collections::HashSet<_> = items
        .iter()
        .filter(|m| m.media_type == "movie")
        .map(|m| m.id)
        .collect();
    let present: std::collections::HashSet<_> = files
        .iter()
        .flat_map(|file| {
            file.linked_media_ids
                .iter()
                .copied()
                .chain(file.suggested_media_id.filter(|id| !movie_ids.contains(id)))
        })
        .collect();
    let paths = detail_paths(&items);
    let rows = items
        .iter()
        .filter(|item| item.monitored != 0 && !present.contains(&item.id))
        .map(|item| {
            let library_name = catalogs
                .iter()
                .find(|c| c.slug == item.library_slug)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| item.library_slug.clone());
            MissingRow {
                href: paths[&item.id].clone(),
                title: item.title.clone(),
                library_name,
            }
        })
        .collect();
    let body = MissingTemplate { rows }
        .render()
        .expect("render missing page");
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, "Missing", &body).await,
    )
}

struct CandidateRow<'a> {
    id: i64,
    release_title: &'a str,
    release_indexer: &'a str,
    plugin_name: &'a str,
    media_title: &'a str,
    action: String,
    action_badge: &'static str,
    reason: &'a str,
    parsed_detail: String,
}

#[derive(Template)]
#[template(path = "candidates.html")]
struct CandidatesTemplate<'a> {
    csrf: &'a str,
    rows: Vec<CandidateRow<'a>>,
}

pub(super) async fn candidates_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let raw_rows = state.api.list_candidates().await.unwrap_or_default();
    let rows = raw_rows
        .iter()
        .map(|c| CandidateRow {
            id: c.candidate.id,
            release_title: c.release_title.as_deref().unwrap_or("-"),
            release_indexer: c.release_indexer.as_deref().unwrap_or("-"),
            plugin_name: &c.candidate.plugin_name,
            media_title: c.media_title.as_deref().unwrap_or("-"),
            action: humanize_state(&c.candidate.action),
            action_badge: state_badge_class(&c.candidate.action),
            reason: c.candidate.reason.as_deref().unwrap_or(""),
            parsed_detail: summarize_parsed_json(&c.candidate.parsed_json),
        })
        .collect();

    let body = CandidatesTemplate {
        csrf: &sess.csrf_token,
        rows,
    }
    .render()
    .expect("render candidates page");
    let page = render_layout(&state, &sess, "Candidates", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) fn action_failed() -> Response {
    security_headers_html(
        StatusCode::BAD_GATEWAY,
        error_page(
            "Action failed",
            Some("Check the daemon and client logs before retrying."),
            None,
        ),
    )
}

pub(super) async fn candidate_approve_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if let Err(err) = state.api.approve_candidate(id).await {
        let message = err.to_string();
        let detail = message
            .split_once("Retry available in ")
            .and_then(|(_, rest)| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map(|seconds| format!("Retry available in {seconds} seconds."))
            .unwrap_or_else(|| "Check the download client queue before trying again.".to_owned());
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            error_page(
                "Submission failed",
                Some(&detail),
                Some(("/candidates", "Back to candidates")),
            ),
        );
    }
    Redirect::to("/candidates").into_response()
}

pub(super) async fn candidate_reject_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.reject_candidate(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/candidates").into_response()
}

struct GrabRow<'a> {
    release_title: &'a str,
    media_title: &'a str,
    client_label: String,
    client_ref: &'a str,
    state: String,
    state_badge: &'static str,
    dry_run: bool,
    updated_at: &'a str,
    updated_label: String,
}

#[derive(Template)]
#[template(path = "grabs.html")]
struct GrabsTemplate<'a> {
    rows: Vec<GrabRow<'a>>,
}

pub(super) async fn grabs_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let raw_rows = state.api.list_grabs().await.unwrap_or_default();
    let rows = raw_rows
        .iter()
        .map(|g| GrabRow {
            release_title: g.release_title.as_deref().unwrap_or("-"),
            media_title: g.media_title.as_deref().unwrap_or("-"),
            client_label: humanize_client_type(&g.grab.client_type),
            client_ref: g.grab.client_ref.as_deref().unwrap_or("-"),
            state: humanize_state(&g.grab.state),
            state_badge: state_badge_class(&g.grab.state),
            dry_run: g.grab.dry_run != 0,
            updated_at: &g.grab.updated_at,
            updated_label: format_short_timestamp(&g.grab.updated_at),
        })
        .collect();
    let body = GrabsTemplate { rows }
        .render()
        .expect("render grabs page");
    let page = render_layout(&state, &sess, "Grabs", &body).await;
    security_headers_html(StatusCode::OK, page)
}

struct QueueRow {
    client_label: String,
    title: String,
    state: String,
    state_badge: &'static str,
    progress: String,
    progress_pct: u8,
    client_ref: String,
}

#[derive(Template)]
#[template(path = "queue.html")]
struct QueueTemplate {
    rows: Vec<QueueRow>,
}

pub(super) async fn queue_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(snap) = state.api.queue().await else {
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            error_page(
                "Download queue unavailable",
                Some("Check the daemon and configured download clients."),
                None,
            ),
        );
    };
    let rows = snap
        .queue
        .iter()
        .chain(snap.history.iter())
        .map(|item| {
            let raw_state = format!("{:?}", item.state);
            let pct = (item.progress * 100.0).clamp(0.0, 100.0).round() as u8;
            QueueRow {
                client_label: humanize_client_type(&item.client_type),
                title: item.title.clone(),
                state_badge: state_badge_class(&raw_state),
                state: humanize_state(&raw_state),
                progress: pct.to_string(),
                progress_pct: pct,
                client_ref: item.client_ref.clone(),
            }
        })
        .collect();
    let body = QueueTemplate { rows }
        .render()
        .expect("render queue page");
    let page = render_layout(&state, &sess, "Queue", &body).await;
    security_headers_html(StatusCode::OK, page)
}

struct FileEventRow {
    event_type: String,
    path: String,
    size: String,
    detected_at: String,
}

#[derive(Template)]
#[template(path = "file-events.html")]
struct FileEventsTemplate {
    rows: Vec<FileEventRow>,
}

pub(super) async fn file_events_page(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let raw_rows = state.api.list_file_events().await.unwrap_or_default();
    let rows = raw_rows
        .into_iter()
        .map(|ev| FileEventRow {
            event_type: ev.event_type,
            path: ev.path,
            size: ev
                .size_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            detected_at: ev.detected_at,
        })
        .collect();
    let body = FileEventsTemplate { rows }
        .render()
        .expect("render file events page");
    let page = render_layout(&state, &sess, "File Events", &body).await;
    security_headers_html(StatusCode::OK, page)
}

struct IndexerDefRow {
    name: String,
    kind: String,
    version: String,
    previous_version: String,
    sha256_prefix: String,
    installed_at: String,
}

#[derive(Template)]
#[template(path = "indexer-definitions.html")]
struct IndexerDefinitionsTemplate<'a> {
    csrf: &'a str,
    rows: Vec<IndexerDefRow>,
}

pub(super) async fn definitions_panel(state: &WebState, sess: &SessionEntry) -> String {
    let defs = state.api.list_indexers().await.unwrap_or_default();
    let rows = defs
        .into_iter()
        .map(|d| IndexerDefRow {
            name: d.name,
            kind: humanize_client_type(&d.kind),
            version: d.version,
            previous_version: d.previous_version.unwrap_or_else(|| "—".into()),
            sha256_prefix: d.sha256.chars().take(12).collect(),
            installed_at: format_short_timestamp(&d.installed_at),
        })
        .collect();
    IndexerDefinitionsTemplate {
        csrf: &sess.csrf_token,
        rows,
    }
    .render()
    .expect("render indexer definitions")
}

pub(super) async fn indexers_reload_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.reload_indexers().await.is_err() {
        return action_failed();
    }
    Redirect::to("/indexers").into_response()
}

struct LibraryFolderRow {
    id: i64,
    path: String,
    library_name: String,
    file_count: i64,
    created_at: String,
    is_movie: bool,
}

#[derive(Template)]
#[template(path = "libraries.html")]
struct LibrariesTemplate<'a> {
    error_msg: Option<&'a str>,
    settings_html: String,
    csrf: &'a str,
    rows: Vec<LibraryFolderRow>,
    catalog_options: Vec<(&'a str, &'a str)>,
}

pub(super) async fn render_libraries_view(
    state: &WebState,
    sess: &SessionEntry,
    error_msg: Option<&str>,
) -> String {
    let libs = state.api.list_libraries().await.unwrap_or_default();
    let schemas = state.api.schemas().await.unwrap_or_default();

    if schemas.is_empty() {
        return render_layout(
            state,
            sess,
            "Libraries",
            &error_page(
                "Libraries",
                Some("Enable a plugin and restart Annatarr to add or scan folders."),
                Some(("/settings", "Review retained data")),
            ),
        )
        .await;
    }
    let summary = state.api.summary().await.ok();
    let catalogs = summary
        .as_ref()
        .map(|s| s.catalogs.as_slice())
        .unwrap_or_default();
    let settings_html = catalog::settings(catalogs, &schemas, &sess.csrf_token);
    let rows = libs
        .into_iter()
        .map(|lib| {
            let is_movie = schemas
                .iter()
                .any(|s| s.name == lib.plugin_name && s.schema.media_type == "movie");
            let library_name = catalogs
                .iter()
                .find(|c| c.id == lib.catalog_id)
                .map(|c| c.name.clone())
                .unwrap_or(lib.library_slug);
            LibraryFolderRow {
                id: lib.id,
                path: lib.path,
                library_name,
                file_count: lib.file_count,
                created_at: format_short_timestamp(&lib.created_at),
                is_movie,
            }
        })
        .collect();
    let catalog_options = catalogs
        .iter()
        .map(|c| (c.slug.as_str(), c.name.as_str()))
        .collect();
    let body = LibrariesTemplate {
        error_msg,
        settings_html,
        csrf: &sess.csrf_token,
        rows,
        catalog_options,
    }
    .render()
    .expect("render libraries view");
    render_layout(state, sess, "Libraries", &body).await
}

pub(super) async fn libraries_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let page = render_libraries_view(&state, &sess, None).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn library_create_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }

    let path = form_value(&fields, "path").unwrap_or_default();
    let plugin_name = form_value(&fields, "plugin_name").unwrap_or_default();
    let mode = form_value(&fields, "scan");
    let library = match state
        .api
        .create_library(&CreateLibraryRequest {
            path,
            plugin_name,
            // Bulk import already scans the folder.
            scan: mode.as_deref() == Some("true"),
        })
        .await
    {
        Ok(library) => library,
        Err(err) => {
            let page = render_libraries_view(&state, &sess, Some(&err.to_string())).await;
            return security_headers_html(StatusCode::BAD_REQUEST, page);
        }
    };
    if matches!(mode.as_deref(), None | Some("import"))
        && let Err(err) = state.api.import_library(library.id).await
    {
        let message =
            format!("Folder saved, but import failed. Retry with Scan & Add Items. {err}");
        let page = render_libraries_view(&state, &sess, Some(&message)).await;
        return security_headers_html(StatusCode::INTERNAL_SERVER_ERROR, page);
    }

    if mode.as_deref() != Some("false") && is_movie(&state, &library.plugin_name).await {
        return Redirect::to(&format!(
            "/library/{}/add?mode=import",
            library.library_slug
        ))
        .into_response();
    }
    Redirect::to("/libraries").into_response()
}

pub(super) async fn is_movie(state: &WebState, plugin: &str) -> bool {
    state
        .api
        .schemas()
        .await
        .unwrap_or_default()
        .iter()
        .any(|p| p.name == plugin && p.schema.media_type == "movie")
}

pub(super) async fn library_scan_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.scan_library(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/libraries").into_response()
}

pub(super) async fn library_import_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.import_library(id).await.is_err() {
        return action_failed();
    }
    if let Some(lib) = state
        .api
        .list_libraries()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|l| l.id == id)
        && is_movie(&state, &lib.plugin_name).await
    {
        return Redirect::to(&format!("/library/{}/add?mode=import", lib.library_slug))
            .into_response();
    }
    Redirect::to("/libraries").into_response()
}

pub(super) async fn library_delete_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    if state.api.delete_library(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/libraries").into_response()
}

struct QualityOption<'a> {
    value: &'a str,
    selected: bool,
}

enum FieldWidget<'a> {
    Textarea,
    Date,
    QualitySelect(Vec<QualityOption<'a>>),
    FlagSelect,
    Number { step_any: bool },
    Text,
}

struct FormFieldView<'a> {
    input_name: String,
    label: &'a str,
    required: bool,
    value: String,
    widget: FieldWidget<'a>,
}

struct FieldGroupView<'a> {
    name: String,
    fields: Vec<FormFieldView<'a>>,
}

#[derive(Template)]
#[template(path = "schema-form-fields.html")]
struct SchemaFormFieldsTemplate<'a> {
    hidden_fields: Vec<(&'a str, String)>,
    groups: Vec<FieldGroupView<'a>>,
}

pub(super) fn render_schema_form_fields(
    schema: &MediaSchema,
    existing: Option<&serde_json::Value>,
    quality: Option<&str>,
) -> String {
    let mut ranked_qualities: Vec<&QualityDef> = schema.qualities.iter().collect();
    ranked_qualities.sort_by_key(|q| q.rank);

    let mut hidden_fields = Vec::new();
    let mut groups: BTreeMap<String, Vec<&FieldDef>> = BTreeMap::new();
    for f in &schema.fields {
        if PROVIDER_FIELDS.contains(&f.name.as_str())
            || matches!(f.name.as_str(), "entity_metadata" | "match_candidates")
        {
            continue;
        }
        // Hierarchy fields and their sibling inputs describe children, not the title.
        if existing.is_some()
            && f.group.is_some()
            && schema
                .fields
                .iter()
                .any(|child| schema.hierarchy.contains(&child.name) && child.group == f.group)
        {
            if let Some(value) = existing.and_then(|obj| obj.get(&f.name)) {
                hidden_fields.push((f.name.as_str(), format_prop_for_display(Some(value))));
            }
            continue;
        }
        let grp = f.group.clone().unwrap_or_else(|| "Properties".to_owned());
        groups.entry(grp).or_default().push(f);
    }

    let groups = groups
        .into_iter()
        .map(|(group_name, fields)| {
            let field_views = fields
                .into_iter()
                .map(|f| {
                    let value = existing
                        .and_then(|obj| obj.get(&f.name))
                        .map(|v| format_prop_for_display(Some(v)))
                        .or_else(|| {
                            quality
                                .filter(|_| f.name == "quality_cutoff")
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    let widget = match f.widget.as_deref() {
                        Some("textarea") => FieldWidget::Textarea,
                        Some("date") => FieldWidget::Date,
                        Some("select") if f.name.contains("quality") => FieldWidget::QualitySelect(
                            ranked_qualities
                                .iter()
                                .map(|q| QualityOption {
                                    value: q.label.as_str(),
                                    selected: q.label == value,
                                })
                                .collect(),
                        ),
                        _ if f.kind == "flag" => FieldWidget::FlagSelect,
                        _ if f.kind == "int" || f.kind == "real" => FieldWidget::Number {
                            step_any: f.kind == "real",
                        },
                        _ if f.kind == "date" => FieldWidget::Date,
                        _ => FieldWidget::Text,
                    };
                    FormFieldView {
                        input_name: format!("prop_{}", f.name),
                        label: &f.label,
                        required: f.required,
                        value,
                        widget,
                    }
                })
                .collect();
            FieldGroupView {
                name: group_name,
                fields: field_views,
            }
        })
        .collect();
    SchemaFormFieldsTemplate {
        hidden_fields,
        groups,
    }
    .render()
    .expect("render schema form fields")
}

pub(super) fn extract_schema_properties(
    schema: &MediaSchema,
    fields: &[(String, String)],
) -> Result<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for f in &schema.fields {
        let key = format!("prop_{}", f.name);
        let Some(raw) = form_value(fields, &key) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = match f.kind.as_str() {
            "int" => {
                let n: i64 = trimmed
                    .parse()
                    .map_err(|_| anyhow::anyhow!("'{}' must be an integer", f.label))?;
                serde_json::Value::Number(n.into())
            }
            "real" => {
                let r: f64 = trimmed
                    .parse()
                    .map_err(|_| anyhow::anyhow!("'{}' must be a number", f.label))?;
                let num = serde_json::Number::from_f64(r)
                    .ok_or_else(|| anyhow::anyhow!("'{}' invalid float", f.label))?;
                serde_json::Value::Number(num)
            }
            "flag" => serde_json::Value::Bool(trimmed == "true"),
            "strings" => {
                let arr: Vec<serde_json::Value> = trimmed
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| serde_json::Value::String(s.to_owned()))
                    .collect();
                serde_json::Value::Array(arr)
            }
            _ => serde_json::Value::String(trimmed.to_owned()),
        };
        map.insert(f.name.clone(), val);
    }
    Ok(serde_json::Value::Object(map))
}

pub(super) fn format_prop_for_display(val: Option<&serde_json::Value>) -> String {
    match val {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Some(other) => other.to_string(),
    }
}

pub(super) fn format_discovered_props(val: &serde_json::Value) -> String {
    let Some(obj) = val.as_object() else {
        return String::new();
    };
    if obj.is_empty() {
        return "-".to_owned();
    }
    obj.iter()
        .map(|(k, v)| format!("{k}={}", format_prop_for_display(Some(v))))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn format_bytes(bytes: i64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn summarize_parsed_json(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return String::new();
    };
    let quality = val.get("quality").and_then(|v| v.as_str()).unwrap_or("-");
    let title = val
        .get("media_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    format!("{title} [{quality}]")
}
