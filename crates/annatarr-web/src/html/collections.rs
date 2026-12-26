//! Auto-discovered TMDB/Radarr collections and user-defined custom collections.

use super::*;
use annatarr_core::db::CreateCollectionRequest;
use serde::Serialize;

#[derive(Debug, Clone, Deserialize, Serialize)]
struct RawCollectionPart {
    #[serde(default, alias = "id")]
    tmdb_id: serde_json::Value,
    #[serde(default)]
    title: String,
    #[serde(default)]
    year: Option<serde_json::Value>,
    #[serde(default)]
    poster_path: Option<String>,
}

struct AutoPartView {
    tmdb_id: String,
    title: String,
    year: String,
    poster_path: String,
    art_html: String,
    in_library: bool,
    detail_href: Option<String>,
}

struct AutoCollectionView {
    collection_id: String,
    title: String,
    overview: String,
    poster_html: Option<String>,
    owned_count: usize,
    total_count: usize,
    missing_count: usize,
    missing_json: String,
    parts: Vec<AutoPartView>,
}

struct CustomMemberView {
    media_id: i64,
    title: String,
    year: String,
    detail_href: String,
    art_html: String,
}

struct PickerItem {
    id: i64,
    label: String,
}

struct CustomCollectionView {
    id: i64,
    title: String,
    overview: String,
    item_count: usize,
    members: Vec<CustomMemberView>,
    available_items: Vec<PickerItem>,
}

#[derive(Template)]
#[template(path = "collections.html")]
struct CollectionsTemplate<'a> {
    display_name: &'a str,
    plugin_name: &'a str,
    csrf: &'a str,
    show_auto_section: bool,
    auto_collections: Vec<AutoCollectionView>,
    custom_collections: Vec<CustomCollectionView>,
    all_library_items: Vec<PickerItem>,
}

fn value_as_id(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.trim().to_owned(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn value_as_year(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::String(s)) => s.trim().chars().take(4).collect(),
        _ => String::new(),
    }
}

fn poster_art_html(title: &str, poster_path: Option<&str>) -> String {
    let tint = title
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_add(b as usize))
        % 5;
    let img = poster_path
        .and_then(|p| {
            dashboard::poster_image(&serde_json::json!({"poster_path": p}).to_string())
        })
        .unwrap_or_default();
    format!(
        r#"<span class="art tint-{tint}" aria-hidden="true"><span>{}</span>{img}</span>"#,
        escape_html(title)
    )
}

fn parse_parts(val: Option<&serde_json::Value>) -> Vec<RawCollectionPart> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        if let Some(s) = entry.as_str() {
            if let Ok(part) = serde_json::from_str::<RawCollectionPart>(s) {
                out.push(part);
            }
        } else if let Ok(part) = serde_json::from_value::<RawCollectionPart>(entry.clone()) {
            out.push(part);
        }
    }
    out
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin_name): Path<String>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if let Some(slug) = catalog::legacy(&state, &plugin_name).await {
        return Redirect::to(&format!("/library/{slug}/collections")).into_response();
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

    let (items_res, custom_res) = tokio::join!(
        state.api.list_media(Some(&loaded.name)),
        state.api.list_collections(&loaded.name),
    );
    let items = items_res.unwrap_or_default();
    let custom_records = custom_res.unwrap_or_default();
    let paths = detail_paths(&items);

    let mut tmdb_index: HashMap<String, &MediaItemRow> = HashMap::new();
    let mut items_by_id: HashMap<i64, (&MediaItemRow, String)> = HashMap::new();
    for item in &items {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        let tid = value_as_id(&props["tmdb_id"]);
        if !tid.is_empty() {
            tmdb_index.insert(tid, item);
        }
        let year = presentation::year(&props).unwrap_or_default();
        items_by_id.insert(item.id, (item, year));
    }

    // Group auto-discovered TMDB/Radarr collections.
    struct GroupAcc<'a> {
        collection_id: String,
        title: String,
        overview: String,
        poster_path: Option<String>,
        parts_by_key: BTreeMap<String, RawCollectionPart>,
        owned_items: Vec<(&'a MediaItemRow, serde_json::Value)>,
    }

    let mut groups: BTreeMap<String, GroupAcc<'_>> = BTreeMap::new();
    for item in &items {
        let props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        let cid = value_as_id(&props["collection_id"]);
        let cname = props["collection_name"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        if cid.is_empty() && cname.is_empty() {
            continue;
        }
        let key = if !cid.is_empty() {
            cid.clone()
        } else {
            cname.to_ascii_lowercase()
        };
        let entry = groups.entry(key).or_insert_with(|| GroupAcc {
            collection_id: cid.clone(),
            title: if cname.is_empty() {
                format!("Collection #{cid}")
            } else {
                cname.clone()
            },
            overview: String::new(),
            poster_path: None,
            parts_by_key: BTreeMap::new(),
            owned_items: Vec::new(),
        });
        if entry.overview.is_empty()
            && let Some(ov) = props["collection_overview"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            entry.overview = ov.to_owned();
        }
        if entry.poster_path.is_none()
            && let Some(pp) = props["collection_poster_path"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            entry.poster_path = Some(pp.to_owned());
        }
        for part in parse_parts(props.get("collection_parts")) {
            let pid = value_as_id(&part.tmdb_id);
            let pkey = if !pid.is_empty() {
                pid
            } else {
                part.title.to_ascii_lowercase()
            };
            if !pkey.is_empty() {
                entry.parts_by_key.entry(pkey).or_insert(part);
            }
        }
        entry.owned_items.push((item, props));
    }

    let mut auto_collections: Vec<AutoCollectionView> = groups
        .into_values()
        .map(|mut g| {
            // Ensure every owned item in the group appears even if collection_parts was empty.
            for (item, props) in &g.owned_items {
                let tid = value_as_id(&props["tmdb_id"]);
                let pkey = if !tid.is_empty() {
                    tid.clone()
                } else {
                    item.title.to_ascii_lowercase()
                };
                g.parts_by_key.entry(pkey).or_insert_with(|| RawCollectionPart {
                    tmdb_id: serde_json::Value::String(tid),
                    title: item.title.clone(),
                    year: presentation::year(props).map(serde_json::Value::String),
                    poster_path: props["poster_path"].as_str().map(str::to_owned),
                });
            }
            let mut parts: Vec<AutoPartView> = g
                .parts_by_key
                .into_values()
                .map(|part| {
                    let tmdb_id = value_as_id(&part.tmdb_id);
                    let year = value_as_year(part.year.as_ref());
                    let matched = if !tmdb_id.is_empty() {
                        tmdb_index.get(&tmdb_id).copied()
                    } else {
                        g.owned_items
                            .iter()
                            .find(|(it, _)| it.title.eq_ignore_ascii_case(&part.title))
                            .map(|(it, _)| *it)
                    };
                    if let Some(row) = matched {
                        AutoPartView {
                            tmdb_id,
                            title: row.title.clone(),
                            year,
                            poster_path: part.poster_path.unwrap_or_default(),
                            art_html: dashboard::artwork(row),
                            in_library: true,
                            detail_href: paths.get(&row.id).cloned(),
                        }
                    } else {
                        let art_html = poster_art_html(&part.title, part.poster_path.as_deref());
                        AutoPartView {
                            tmdb_id,
                            title: part.title,
                            year,
                            poster_path: part.poster_path.unwrap_or_default(),
                            art_html,
                            in_library: false,
                            detail_href: None,
                        }
                    }
                })
                .collect();
            parts.sort_by(|a, b| {
                let ya = if a.year.is_empty() { "9999" } else { a.year.as_str() };
                let yb = if b.year.is_empty() { "9999" } else { b.year.as_str() };
                ya.cmp(yb).then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
            let total_count = parts.len();
            let owned_count = parts.iter().filter(|p| p.in_library).count();
            let missing_parts: Vec<serde_json::Value> = parts
                .iter()
                .filter(|p| !p.in_library && !p.tmdb_id.is_empty())
                .map(|p| {
                    serde_json::json!({
                        "tmdb_id": p.tmdb_id,
                        "title": p.title,
                        "year": p.year,
                        "poster_path": p.poster_path,
                    })
                })
                .collect();
            let missing_count = missing_parts.len();
            let missing_json = serde_json::to_string(&missing_parts).unwrap_or_default();
            let poster_html = g
                .poster_path
                .as_deref()
                .map(|pp| poster_art_html(&g.title, Some(pp)));
            AutoCollectionView {
                collection_id: g.collection_id,
                title: g.title,
                overview: g.overview,
                poster_html,
                owned_count,
                total_count,
                missing_count,
                missing_json,
                parts,
            }
        })
        .collect();
    auto_collections.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

    let mut all_library_items: Vec<PickerItem> = items
        .iter()
        .map(|item| {
            let year = items_by_id
                .get(&item.id)
                .map(|(_, y)| y.as_str())
                .unwrap_or_default();
            let label = if year.is_empty() {
                item.title.clone()
            } else {
                format!("{} ({year})", item.title)
            };
            PickerItem { id: item.id, label }
        })
        .collect();
    all_library_items.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));

    let custom_collections: Vec<CustomCollectionView> = custom_records
        .into_iter()
        .map(|rec| {
            let member_set: std::collections::HashSet<i64> = rec.item_ids.iter().copied().collect();
            let members: Vec<CustomMemberView> = rec
                .item_ids
                .iter()
                .filter_map(|mid| {
                    let (item, year) = items_by_id.get(mid)?;
                    Some(CustomMemberView {
                        media_id: item.id,
                        title: item.title.clone(),
                        year: year.clone(),
                        detail_href: paths.get(&item.id).cloned().unwrap_or_default(),
                        art_html: dashboard::artwork(item),
                    })
                })
                .collect();
            let available_items: Vec<PickerItem> = all_library_items
                .iter()
                .filter(|it| !member_set.contains(&it.id))
                .map(|it| PickerItem {
                    id: it.id,
                    label: it.label.clone(),
                })
                .collect();
            CustomCollectionView {
                id: rec.id,
                title: rec.title,
                overview: rec.overview,
                item_count: members.len(),
                members,
                available_items,
            }
        })
        .collect();

    let show_auto_section =
        loaded.schema.media_type == "movie" || !auto_collections.is_empty();

    let body = CollectionsTemplate {
        display_name: &loaded.schema.display_name,
        plugin_name: &loaded.name,
        csrf: &sess.csrf_token,
        show_auto_section,
        auto_collections,
        custom_collections,
        all_library_items,
    }
    .render()
    .expect("render collections page");

    let title = format!("{} · Collections", loaded.schema.display_name);
    let html = render_layout(&state, &sess, &title, &body).await;
    security_headers_html(StatusCode::OK, html)
}

pub(super) async fn create_action(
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
    let title = form_value(&fields, "title")
        .unwrap_or_default()
        .trim()
        .to_owned();
    if title.is_empty() {
        return Redirect::to(&format!("/library/{plugin_name}/collections")).into_response();
    }
    let overview = form_value(&fields, "overview")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let item_ids: Vec<i64> = fields
        .iter()
        .filter(|(k, _)| k == "media_id")
        .filter_map(|(_, v)| v.trim().parse::<i64>().ok())
        .collect();
    let req = CreateCollectionRequest {
        library_slug: plugin_name.clone(),
        kind: "custom".into(),
        tmdb_id: None,
        title,
        overview,
        poster_path: None,
        monitored: true,
        item_ids,
    };
    let _ = state.api.create_collection(&req).await;
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}

pub(super) async fn delete_action(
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
    let owned = state
        .api
        .list_collections(&plugin_name)
        .await
        .unwrap_or_default()
        .iter()
        .any(|c| c.id == id && c.library_slug == plugin_name);
    if owned {
        let _ = state.api.delete_collection(id).await;
    }
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}

pub(super) async fn add_item_action(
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
    if let Some(media_id) = form_value(&fields, "media_id").and_then(|v| v.trim().parse::<i64>().ok()) {
        let col_ok = state
            .api
            .list_collections(&plugin_name)
            .await
            .unwrap_or_default()
            .iter()
            .any(|c| c.id == id && c.library_slug == plugin_name);
        let item_ok = state
            .api
            .get_media(media_id)
            .await
            .is_ok_and(|m| m.library_slug == plugin_name);
        if col_ok && item_ok {
            let _ = state.api.add_collection_item(id, media_id).await;
        }
    }
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}

pub(super) async fn remove_item_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((plugin_name, id, media_id)): Path<(String, i64, i64)>,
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
    let col_ok = state
        .api
        .list_collections(&plugin_name)
        .await
        .unwrap_or_default()
        .iter()
        .any(|c| c.id == id && c.library_slug == plugin_name);
    if col_ok {
        let _ = state.api.remove_collection_item(id, media_id).await;
    }
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}

async fn add_missing_movie(
    state: &WebState,
    plugin_name: &str,
    known_tmdb: &mut std::collections::HashSet<String>,
    tmdb_id: &str,
    title: &str,
    year: &str,
    poster_path: &str,
    collection_id: &str,
    collection_name: &str,
) {
    let tmdb_id = tmdb_id.trim();
    let title = title.trim();
    if tmdb_id.is_empty() || title.is_empty() || !known_tmdb.insert(tmdb_id.to_owned()) {
        return;
    }
    let mut props = serde_json::Map::new();
    props.insert("tmdb_id".into(), serde_json::Value::String(tmdb_id.to_owned()));
    if let Ok(y) = year.trim().parse::<i64>() {
        props.insert("year".into(), serde_json::json!(y));
    }
    if !poster_path.trim().is_empty() {
        props.insert(
            "poster_path".into(),
            serde_json::Value::String(poster_path.trim().to_owned()),
        );
    }
    if !collection_id.trim().is_empty() {
        props.insert(
            "collection_id".into(),
            serde_json::Value::String(collection_id.trim().to_owned()),
        );
    }
    if !collection_name.trim().is_empty() {
        props.insert(
            "collection_name".into(),
            serde_json::Value::String(collection_name.trim().to_owned()),
        );
    }
    let _ = state
        .api
        .create_media(&CreateMediaRequest {
            plugin_name: plugin_name.to_owned(),
            title: title.to_owned(),
            monitored: true,
            enrich: true,
            properties: serde_json::Value::Object(props),
        })
        .await;
}

async fn existing_tmdb_ids(state: &WebState, plugin_name: &str) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    for row in state.api.list_media(Some(plugin_name)).await.unwrap_or_default() {
        if let Ok(props) = serde_json::from_str::<serde_json::Value>(&row.properties_json) {
            let id = value_as_id(&props["tmdb_id"]);
            if !id.is_empty() {
                set.insert(id);
            }
        }
    }
    set
}

pub(super) async fn add_movie_action(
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
    let tmdb_id = form_value(&fields, "tmdb_id").unwrap_or_default();
    let title = form_value(&fields, "title").unwrap_or_default();
    let year = form_value(&fields, "year").unwrap_or_default();
    let poster_path = form_value(&fields, "poster_path").unwrap_or_default();
    let collection_id = form_value(&fields, "collection_id").unwrap_or_default();
    let collection_name = form_value(&fields, "collection_name").unwrap_or_default();
    let mut known = existing_tmdb_ids(&state, &plugin_name).await;
    add_missing_movie(
        &state,
        &plugin_name,
        &mut known,
        &tmdb_id,
        &title,
        &year,
        &poster_path,
        &collection_id,
        &collection_name,
    )
    .await;
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}

pub(super) async fn add_missing_action(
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
    let collection_id = form_value(&fields, "collection_id").unwrap_or_default();
    let collection_name = form_value(&fields, "collection_name").unwrap_or_default();
    let parts_json = form_value(&fields, "parts_json").unwrap_or_default();
    if let Ok(parts) = serde_json::from_str::<Vec<RawCollectionPart>>(&parts_json) {
        let mut known = existing_tmdb_ids(&state, &plugin_name).await;
        for part in parts {
            let tmdb_id = value_as_id(&part.tmdb_id);
            let year = value_as_year(part.year.as_ref());
            let poster_path = part.poster_path.unwrap_or_default();
            add_missing_movie(
                &state,
                &plugin_name,
                &mut known,
                &tmdb_id,
                &part.title,
                &year,
                &poster_path,
                &collection_id,
                &collection_name,
            )
            .await;
        }
    }
    Redirect::to(&format!("/library/{plugin_name}/collections")).into_response()
}
