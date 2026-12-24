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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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

    let mut body = format!(
        r#"<h1>Search media</h1><form class="movie-search" method="get" action="/find"><input type="search" name="q" maxlength="256" value="{}" placeholder="Search movies, shows, or titles…" aria-label="Search media" required><button type="submit">Search</button></form>"#,
        escape_html(&q)
    );

    if q.is_empty() {
        body.push_str("<p>Search across your libraries and enabled movie metadata providers.</p>");
        let html = dashboard::shell(&sess, "Search media", &body, &plugins, summary.as_ref());
        return security_headers_html(StatusCode::OK, html);
    }

    let needle = q.to_ascii_lowercase();
    let matches: Vec<&MediaItemRow> = all_items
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
        .collect();

    body.push_str(r#"<section class="card"><h2>In your library</h2>"#);
    if matches.is_empty() {
        body.push_str("<p>No matching titles in your library.</p>");
    } else {
        body.push_str(r#"<div class="collection posters">"#);
        for item in matches {
            let lib_label = catalogs
                .iter()
                .find(|c| c.name == item.library_slug)
                .map(|c| c.schema.display_name.as_str())
                .unwrap_or(&item.library_slug);
            let _ = write!(
                body,
                r#"<article><a class="tile" href="{}">{}<strong>{}</strong></a><span class="badge">{}</span></article>"#,
                escape_html(&paths[&item.id]),
                dashboard::artwork(item),
                escape_html(&item.title),
                escape_html(lib_label)
            );
        }
        body.push_str("</div>");
    }
    body.push_str("</section>");

    if let Some(movie_lib) = catalogs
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
        let csrf = escape_html(&sess.csrf_token);
        let plugin_esc = escape_html(&movie_lib.name);
        let lib_display = escape_html(&movie_lib.schema.display_name);
        let _ = write!(
            body,
            r#"<section class="card"><h2>Online results · {lib_display}</h2>"#
        );
        match state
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
                    body.push_str("<p>No online movie matches found.</p>");
                } else {
                    body.push_str(
                        "<table><thead><tr><th>Title</th><th>Year</th><th>TMDB ID</th><th>Action</th></tr></thead><tbody>",
                    );
                    for hit in hits {
                        let action = if known_tmdb.contains(&hit.id) {
                            "<strong>In library</strong>".to_owned()
                        } else {
                            let choice = serde_json::json!({
                                "id": hit.id,
                                "year": hit.year,
                                "title": hit.title,
                            });
                            format!(
                                r#"<form class="inline" method="post" action="/movies/match"><input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="plugin" value="{plugin_esc}"><button name="choice" value="{}">Preview &amp; add</button></form>"#,
                                escape_html(&choice.to_string())
                            )
                        };
                        let _ = write!(
                            body,
                            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{action}</td></tr>",
                            escape_html(&hit.title),
                            hit.year,
                            hit.id
                        );
                    }
                    body.push_str("</tbody></table>");
                }
            }
            Err(err) => {
                let _ = write!(
                    body,
                    "<p>Metadata search unavailable. {}</p>",
                    escape_html(&err.to_string())
                );
            }
        }
        body.push_str("</section>");
    }

    let other_libs: Vec<_> = catalogs
        .iter()
        .filter(|p| p.schema.media_type != "movie")
        .collect();
    if !other_libs.is_empty() {
        let encoded_q =
            percent_encoding::utf8_percent_encode(&q, percent_encoding::NON_ALPHANUMERIC);
        body.push_str(r#"<section class="card"><h2>Add to another library</h2><div class="actions">"#);
        for lib in other_libs {
            let _ = write!(
                body,
                r#"<a class="add-link" href="/library/{}/add?title={encoded_q}">+ Add &ldquo;{}&rdquo; to {}</a>"#,
                escape_html(&lib.name),
                escape_html(&q),
                escape_html(&lib.schema.display_name)
            );
        }
        body.push_str("</div></section>");
    }

    let html = dashboard::shell(&sess, "Search media", &body, &plugins, summary.as_ref());
    security_headers_html(StatusCode::OK, html)
}

#[derive(Debug, Deserialize)]
pub(super) struct LibraryQuery {
    view: Option<String>,
    q: Option<String>,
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
            r#"<div class="card"><h1>Plugin not found</h1></div>"#,
        )
        .await;
        return security_headers_html(StatusCode::NOT_FOUND, html);
    };

    let mut items = state
        .api
        .list_media(Some(&loaded.name))
        .await
        .unwrap_or_default();

    let paths = detail_paths(&items);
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
        items.retain(|item| {
            if item.title.to_ascii_lowercase().contains(&needle) {
                return true;
            }
            if let Ok(obj) = serde_json::from_str::<serde_json::Value>(&item.properties_json) {
                return searchable_fields.iter().any(|fname| {
                    obj.get(*fname)
                        .map(|v| v.to_string().to_ascii_lowercase().contains(&needle))
                        .unwrap_or(false)
                });
            }
            false
        });
    }

    let hints = &loaded.schema.ui.library;
    let layout = match query.view.as_deref() {
        Some(view @ ("poster_grid" | "cover_grid" | "data_table")) => view,
        _ => &hints.layout,
    };
    let collection = if items.is_empty() {
        "<p>No titles found. Use Add to import a file or track a new title.</p>".to_owned()
    } else if matches!(layout, "poster_grid" | "cover_grid") {
        presentation::grid(&loaded, &items, &paths, layout, &sess.csrf_token)
    } else {
        let columns = presentation::fields(&loaded.schema, &hints.columns);
        let mut field_headers = String::new();
        for f in &columns {
            let _ = write!(field_headers, "<th>{}</th>", escape_html(&f.label));
        }

        let mut rows_html = String::new();
        for item in &items {
            let props: serde_json::Value = serde_json::from_str(&item.properties_json)
                .unwrap_or_else(|_| serde_json::json!({}));
            let mut cells = String::new();
            for f in &columns {
                let val_str = format_prop_for_display(props.get(&f.name));
                let _ = write!(cells, "<td>{}</td>", escape_html(&val_str));
            }

            let enrich_btn = if loaded.enrich_enabled {
                format!(
                    r#"<form class="inline" method="post" action="/library/{}/{}/enrich"><input type="hidden" name="_csrf" value="{}"><button type="submit">Refresh metadata</button></form>"#,
                    escape_html(&loaded.name),
                    item.id,
                    escape_html(&sess.csrf_token)
                )
            } else {
                String::new()
            };

            let _ = write!(
                rows_html,
                r#"<tr><td>{}</td><td>{}</td>{}<td>{}</td><td>
  <a href="{}">Details</a>
  {enrich_btn}
</td></tr>"#,
                escape_html(&item.title),
                if item.monitored != 0 { "yes" } else { "no" },
                cells,
                escape_html(item.enrich_status.as_deref().unwrap_or("-")),
                paths[&item.id],
            );
        }

        format!(
            "<table><thead><tr><th>Title</th><th>Monitored</th>{field_headers}<th>Metadata status</th><th>Actions</th></tr></thead><tbody>{rows_html}</tbody></table>"
        )
    };
    let body = format!(
        r#"<div class="card">
<div class="section-head"><h1>{display}</h1><a class="add-link" href="/library/{pname}/add">+ Add to {display}</a></div>
<form method="get" action="/library/{pname}">
  <input type="text" name="q" value="{sq}" placeholder="Search title or searchable fields">
  <button type="submit" name="view" value="{layout}">Filter</button>
  <div class="view-options" role="group" aria-label="View">
    <span>View</span>
    <button name="view" value="poster_grid" aria-pressed="{posters}">Posters</button>
    <button name="view" value="cover_grid" aria-pressed="{covers}">Covers</button>
    <button name="view" value="data_table" aria-pressed="{table}">Table</button>
  </div>
</form>
{collection}
</div>"#,
        display = escape_html(&loaded.schema.display_name),
        pname = escape_html(&loaded.name),
        sq = escape_html(&search_q),
        posters = layout == "poster_grid",
        covers = layout == "cover_grid",
        table = layout == "data_table",
        layout = escape_html(layout),
    );
    let page = render_layout(&state, &sess, &loaded.schema.display_name, &body).await;
    security_headers_html(StatusCode::OK, page)
}

#[derive(serde::Deserialize)]
pub(super) struct AddQuery {
    title: Option<String>,
    mode: Option<String>,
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
        return security_headers_html(StatusCode::NOT_FOUND, "<h1>Plugin not found</h1>".into());
    };
    let catalog = state
        .api
        .summary()
        .await
        .ok()
        .and_then(|s| s.catalogs.into_iter().find(|c| c.slug == plugin));
    let monitored = catalog.as_ref().is_none_or(|c| c.monitored);
    let default_no = if monitored { "" } else { " selected" };
    let pname = escape_html(&plugin);
    let display = escape_html(&loaded.schema.display_name);
    let csrf = escape_html(&sess.csrf_token);
    let importing = query.mode.as_deref() == Some("import");
    let content = if importing {
        let movie = loaded.schema.media_type == "movie";
        let files = import_panel(&state, &plugin, &csrf, movie).await;
        let (submit, help) = if movie {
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
        format!(
            r#"<form method="post" action="/libraries/add">
        <input type="hidden" name="_csrf" value="{csrf}">
        <input type="hidden" name="plugin_name" value="{pname}">
        <label>Folder on the server <input name="path" placeholder="/media" required></label>
        <button type="submit">{submit}</button>
        </form>
        <p>{help}</p>
        <h2>Unlinked files</h2>
        <a href="/libraries">Manage folders and scan for files</a>{files}"#
        )
    } else {
        let suggested = query.title.as_deref().unwrap_or_default();
        let title = escape_html(suggested);
        let search = if loaded.schema.media_type == "movie" && loaded.enrich_enabled {
            matching::form(&plugin, &csrf, suggested, None, None)
        } else {
            String::new()
        };
        let form_fields_html = render_schema_form_fields(
            &loaded.schema,
            None,
            catalog.as_ref().map(|c| c.quality.as_str()),
        );
        format!(
            r#"{search}<p>Track a title without a file on disk.</p>
<form method="post" action="/library/{pname}/add">
  <input type="hidden" name="_csrf" value="{csrf}">
  <div class="field-row"><label>Title *</label><input type="text" name="title" value="{title}" required></div>
  <div class="field-row"><label>Monitored</label><select name="monitored"><option value="true">Yes</option><option value="false"{default_no}>No</option></select></div>
  {form_fields_html}
  <button type="submit">Add to {display}</button>
</form>
"#
        )
    };
    let body = format!(
        r#"<div class="card">
    <div class="section-head"><h1>Add to {display}</h1><a href="/library/{pname}">Back to {display}</a></div>
    <div class="add-tabs"><a aria-current="{new}" href="/library/{pname}/add">Add new</a>
    <a aria-current="{importing}" href="/library/{pname}/add?mode=import">Import and match</a></div>
    {content}</div>"#,
        new = !importing
    );
    let page = render_layout(
        &state,
        &sess,
        &format!("Add to {}", loaded.schema.display_name),
        &body,
    )
    .await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn import_panel(
    state: &WebState,
    plugin: &str,
    csrf: &str,
    movie: bool,
) -> String {
    let Ok(files) = state.api.list_discovered_files(Some(plugin)).await else {
        return "<p>Could not load files on disk.</p>".into();
    };
    let mut rows = String::new();
    for f in files {
        if !f.linked_media_ids.is_empty() {
            continue;
        }
        let label = if movie && f.suggested_media_id.is_some() {
            "Confirm suggested link"
        } else if movie {
            "Confirm parsed title"
        } else if f.suggested_media_id.is_some() {
            "Link to existing"
        } else {
            "Import as new"
        };
        let mut action = format!(
            r#"<form class="inline" method="post" action="/library/{}/discovered/{}/add"><input type="hidden" name="_csrf" value="{csrf}"><button type="submit">{label}</button></form>"#,
            escape_html(plugin),
            f.file_id
        );
        if movie {
            if f.suggested_media_id.is_none() && f.suggested_properties["year"].is_null() {
                action.clear();
            }
            action.push_str(&matching::form(
                plugin,
                csrf,
                &f.suggested_title,
                Some(f.file_id),
                None,
            ));
        }
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{action}</td></tr>",
            escape_html(&f.suggested_title),
            escape_html(&format_discovered_props(&f.suggested_properties)),
            escape_html(f.quality.as_deref().unwrap_or("-")),
            escape_html(&format_bytes(f.size_bytes)),
            escape_html(&f.file_path)
        );
    }
    if rows.is_empty() {
        return "<p>No unlinked files found.</p>".into();
    }
    format!(
        "<table><thead><tr><th>Parsed Title</th><th>Parsed Fields</th><th>Quality</th><th>Size</th><th>Path</th><th>Action</th></tr></thead><tbody>{rows}</tbody></table>"
    )
}

pub(super) fn file_button(file: &DiscoveredFileView, label: &str) -> String {
    format!(
        r#"<button class="file-button" commandfor="file-{}" command="show-modal">{}</button>"#,
        file.file_id,
        escape_html(label)
    )
}

pub(super) fn file_dialog(file: &DiscoveredFileView, title: &str, location: &str) -> String {
    let kind = if file.linked_media_ids.is_empty() {
        "Suggested match"
    } else {
        "Linked"
    };
    format!(
        r#"<dialog class="file-detail" id="file-{id}" aria-labelledby="file-title-{id}">
      <div class="dialog-bar"><h2 id="file-title-{id}">{title} · {location}</h2>
      <button commandfor="file-{id}" command="close" aria-label="Close">×</button></div>
      <dl class="metadata"><dt>Path</dt><dd><code>{path}</code></dd>
      <dt>Size</dt><dd>{size}</dd><dt>Quality</dt><dd>{quality}</dd>
      <dt>Status</dt><dd>{kind}</dd></dl>
      <div class="dialog-buttons"><button commandfor="file-{id}" command="close">Close</button></div>
    </dialog>"#,
        id = file.file_id,
        title = escape_html(title),
        location = escape_html(location),
        path = escape_html(&file.file_path),
        size = format_bytes(file.size_bytes),
        quality = escape_html(file.quality.as_deref().unwrap_or("Unknown"))
    )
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
        let html = render_layout(
            &state,
            &sess,
            "Add Discovered File Error",
            &format!(
                r#"<div class="card"><p class="error">{}</p><a href="/library/{}">Back</a></div>"#,
                escape_html(&err.to_string()),
                escape_html(&plugin_name)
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }

    let schemas = catalog::schemas(&state).await.unwrap_or_default();
    let Some(loaded) = schemas.into_iter().find(|s| s.name == plugin_name) else {
        return security_headers_html(
            StatusCode::NOT_FOUND,
            "<h1>Plugin not found</h1>".to_owned(),
        );
    };

    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let properties = match extract_schema_properties(&loaded.schema, &fields) {
        Ok(p) => p,
        Err(err) => {
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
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
            format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
        );
    }

    Redirect::to(&format!("/library/{}", loaded.name)).into_response()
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
    let mut groups = BTreeMap::<i64, Vec<String>>::new();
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
        let action = if node.monitored { "Pause" } else { "Resume" };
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
        let control = format!(
            r#"<form method="post" action="/library/{}/{}/entities/{}">
            <input type="hidden" name="_csrf" value="{}">
            <button class="secondary" name="monitored" value="{}">{action}</button></form>"#,
            escape_html(&plugin.name),
            node.media_id,
            node.id,
            escape_html(csrf),
            !node.monitored
        );
        let linked = by_entity
            .get(&node.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if group == node.id {
            controls.insert(group, control.clone());
            groups.entry(group).or_default();
            if linked.is_empty() {
                continue;
            }
        }
        let label = match node.title.as_deref().filter(|v| !v.is_empty()) {
            Some(title) => format!("{} · {title}", node.value),
            None => format!("{label} {}", node.value),
        };
        let date = escape_html(node.air_date.as_deref().unwrap_or("—"));
        let mut quality = String::new();
        for (index, file) in linked.iter().enumerate() {
            labels.entry(file.file_id).or_default().push(name.clone());
            let mut text = file.quality.clone().unwrap_or_else(|| "File".into());
            if linked.len() > 1 {
                text.push_str(&format!(" · {}", index + 1));
            }
            quality.push_str(&file_button(file, &text));
        }
        let title = if let [file] = linked {
            file_button(file, &label)
        } else {
            escape_html(&label)
        };
        groups.entry(group).or_default().push(format!(
            r#"<tr><td>{title}</td><td>{date}</td><td>{quality}</td><td>{status}</td><td>{control}</td></tr>"#
        ));
    }
    if groups.is_empty() {
        return "<p>Import files from a library to see individual monitoring controls.</p>"
            .to_owned();
    }
    let mut contents = String::new();
    for (id, rows) in groups {
        let table = format!(
            "<table><thead><tr><th>Title</th><th>Air date</th><th>Quality</th><th>Status</th><th>Action</th></tr></thead><tbody>{}</tbody></table>",
            rows.concat()
        );
        if let Some(name) = paths.get(&id) {
            let (available, total) = counts.get(&id).copied().unwrap_or_default();
            let open = if expanded { " open" } else { "" };
            let _ = write!(
                contents,
                r#"<div class="season-row"><details class="episode-group"{open}><summary>{}<span class="availability" title="Items with files / known items">{available} / {total}</span></summary>{table}</details>{}</div>"#,
                escape_html(name),
                controls[&id]
            );
        } else {
            contents.push_str(&table);
        }
    }
    format!(r#"<section id="monitoring">{contents}</section>"#)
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
        return security_headers_html(StatusCode::FORBIDDEN, "<h1>Invalid CSRF token</h1>".into());
    }
    let Some(enabled) = form_value(&fields, "monitored").and_then(|s| s.parse::<bool>().ok())
    else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            "<h1>Invalid monitoring value</h1>".into(),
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
            "<h1>Plugin not found</h1>".to_owned(),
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
        return security_headers_html(StatusCode::NOT_FOUND, "<h1>Item not found</h1>".into());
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
    let mut file_summary = String::new();
    let mut paths = String::new();
    if files.is_err() {
        file_summary.push_str("<span>File details unavailable</span>");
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
                let _ = write!(
                    paths,
                    "<tr><td><code>{}</code></td><td>Linked</td><td>{duration}</td><td>{}</td></tr>",
                    escape_html(&file.file_path),
                    file_button(file, &label)
                );
            } else {
                file_summary.push_str(&file_button(file, &label));
            }
            label
        };
        dialogs.push_str(&file_dialog(file, &item.title, &location));
    }
    if !paths.is_empty() {
        paths = format!(
            r#"<section class="card"><h2>File paths</h2><table><thead><tr><th>Path</th><th>Status</th><th>Video length</th><th>File details</th></tr></thead><tbody>{paths}</tbody></table></section>"#
        );
    }
    if item.media_type == "movie" && !rows.is_empty() {
        file_summary = if let [file] = rows {
            let size = format_bytes(file.size_bytes);
            if let Some(quality) = file.quality.as_deref().filter(|q| !q.is_empty()) {
                format!("<span>1 file · {} · {size}</span>", escape_html(quality))
            } else {
                format!("<span>1 file · {size}</span>")
            }
        } else {
            let total_size: i64 = rows.iter().map(|f| f.size_bytes).sum();
            format!(
                "<span>{} files · {}</span>",
                rows.len(),
                format_bytes(total_size)
            )
        };
    }
    let metadata = presentation::metadata(&loaded.schema, &props);

    let pname = escape_html(&loaded.name);
    let csrf = escape_html(&sess.csrf_token);
    let base = format!("/library/{pname}/{id}");
    let artwork = dashboard::artwork(&item);
    let backdrop = presentation::backdrop(&props);
    let (scores, reviews) = presentation::reviews(&props);
    let refresh = if loaded.enrich_enabled
        && (item.media_type != "movie" || props["tmdb_id"].is_string())
    {
        format!(
            r#"<form method="post" action="{base}/enrich"><input type="hidden" name="_csrf" value="{csrf}"><button>{}Refresh metadata</button></form>"#,
            dashboard::icon("refresh")
        )
    } else {
        String::new()
    };
    let mut provider = String::new();
    if let Some(id) = props
        .get("tvmaze_id")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
    {
        let _ = write!(
            provider,
            r#"<small>Data from <a href="https://www.tvmaze.com/shows/{id}">TVMaze</a> · <a href="https://creativecommons.org/licenses/by-sa/4.0/">CC BY-SA</a></small> "#
        );
    }
    let status = if item.monitored != 0 {
        "Monitored"
    } else {
        "Paused"
    };
    let monitoring = if loaded.schema.hierarchy.is_empty() {
        String::new()
    } else {
        let prefix = query
            .id
            .map(|id| format!("id={id}&amp;"))
            .unwrap_or_default();
        let toggle = if query.expand {
            "Collapse all"
        } else {
            "Expand all"
        };
        format!(
            r##"<a href="#monitoring">{}Monitoring</a><a href="?{prefix}expand={}#monitoring">{}{toggle}</a>"##,
            dashboard::icon("bookmark"),
            !query.expand,
            dashboard::icon("expand")
        )
    };
    let movie = item.media_type == "movie";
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
        status,
        edit: dashboard::icon("edit"),
        bookmark: dashboard::icon("bookmark"),
        refresh,
        monitoring,
        backdrop,
        artwork,
        scores,
        file_summary,
        dialogs,
        fields_html,
        metadata,
        paths,
        credits,
        overview_credits,
        reviews,
        trailer,
        tmdb: props.get("tmdb_id").is_some(),
        provider,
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

#[derive(Template)]
#[template(path = "media.html")]
struct MediaPage<'a> {
    title: &'a str,
    pname: &'a str,
    library: &'a str,
    csrf: &'a str,
    nonce: &'a str,
    status: &'a str,
    id: i64,
    movie: bool,
    monitored: bool,
    files_failed: bool,
    refresh: String,
    monitoring: String,
    edit: String,
    backdrop: String,
    artwork: String,
    scores: String,
    bookmark: String,
    file_summary: String,
    dialogs: String,
    fields_html: String,
    metadata: String,
    paths: String,
    credits: String,
    overview_credits: String,
    reviews: String,
    trailer: String,
    tmdb: bool,
    provider: String,
    hierarchy: String,
}

const PROVIDER_FIELDS: &[&str] = &[
    "tmdb_credits",
    "tmdb_reviews",
    "backdrop_path",
    "tmdb_rating",
    "tmdb_votes",
    "imdb_rating",
    "youtube_trailer_id",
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            "<h1>Plugin not found</h1>".to_owned(),
        );
    };
    let title = form_value(&fields, "title").unwrap_or_default();
    let monitored = form_value(&fields, "monitored").as_deref() != Some("false");
    let Ok(mut properties) = extract_schema_properties(&loaded.schema, &fields) else {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            "<h1>Invalid property values</h1>".to_owned(),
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
            format!("<p class=\"error\">{}</p>", escape_html(&err.to_string())),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            let body = format!(
                r#"<section class="card"><h1>Metadata refresh failed</h1><p>{}</p><a href="/library/{}/{id}/edit">Back to details</a></section>"#,
                escape_html(&error.to_string()),
                escape_html(&plugin_name)
            );
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                render_layout(&state, &sess, "Metadata refresh", &body).await,
            );
        }
    }
}

pub(super) async fn missing_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let (Ok(mut items), Ok(files), Ok(plugins)) = tokio::join!(
        state.api.list_media(None),
        state.api.list_discovered_files(None),
        state.api.schemas(),
    ) else {
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            render_layout(
                &state,
                &sess,
                "Missing",
                "<h1>Missing</h1><p>Library data unavailable.</p>",
            )
            .await,
        );
    };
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
    let mut rows = String::new();
    for item in items
        .iter()
        .filter(|item| item.monitored != 0 && !present.contains(&item.id))
    {
        let _ = write!(
            rows,
            r#"<tr><td><a href="{}">{}</a></td><td>{}</td></tr>"#,
            escape_html(&paths[&item.id]),
            escape_html(&item.title),
            escape_html(&item.library_slug)
        );
    }
    if rows.is_empty() {
        rows.push_str(r#"<tr><td colspan="2">No missing titles.</td></tr>"#);
    }
    let body = format!(
        r#"<section class="card"><h1>Missing</h1><p>Monitored titles with no matching files in scanned libraries. Partially collected titles are excluded.</p><table><thead><tr><th>Title</th><th>Library</th></tr></thead><tbody>{rows}</tbody></table></section>"#
    );
    security_headers_html(
        StatusCode::OK,
        render_layout(&state, &sess, "Missing", &body).await,
    )
}

pub(super) async fn candidates_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_candidates().await.unwrap_or_default();
    let mut table_rows = String::new();
    for c in &rows {
        let parsed_detail = summarize_parsed_json(&c.candidate.parsed_json);
        let _ = write!(
            table_rows,
            r#"<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><span class="badge">{}</span></td><td>{}</td><td>{}</td><td>
  <form class="inline" method="post" action="/candidates/{}/approve"><input type="hidden" name="_csrf" value="{}"><button type="submit">Approve</button></form>
  <form class="inline" method="post" action="/candidates/{}/reject"><input type="hidden" name="_csrf" value="{}"><button class="danger" type="submit">Reject</button></form>
</td></tr>"#,
            escape_html(c.release_title.as_deref().unwrap_or("-")),
            escape_html(c.release_indexer.as_deref().unwrap_or("-")),
            escape_html(&c.candidate.plugin_name),
            escape_html(c.media_title.as_deref().unwrap_or("-")),
            escape_html(&c.candidate.action),
            escape_html(c.candidate.reason.as_deref().unwrap_or("")),
            escape_html(&parsed_detail),
            c.candidate.id,
            escape_html(&sess.csrf_token),
            c.candidate.id,
            escape_html(&sess.csrf_token),
        );
    }

    let body = format!(
        r#"<div class="card"><h1>Candidates</h1><p>To retry a failed download, check the client queue first, then choose Approve again.</p>
<table><thead><tr><th>Release</th><th>Indexer</th><th>Plugin</th><th>Matched</th><th>Action</th><th>Reason</th><th>Parsed Details</th><th>Review</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Candidates", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) fn action_failed() -> Response {
    security_headers_html(
        StatusCode::BAD_GATEWAY,
        "<h1>Action failed</h1><p>Check the daemon and client logs before retrying.</p>".to_owned(),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            format!(
                r#"<h1>Submission failed</h1><p>{detail}</p><a href="/candidates">Back to candidates</a>"#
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.reject_candidate(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/candidates").into_response()
}

pub(super) async fn grabs_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_grabs().await.unwrap_or_default();
    let mut table_rows = String::new();
    for g in &rows {
        let _ = write!(
            table_rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(g.release_title.as_deref().unwrap_or("-")),
            escape_html(g.media_title.as_deref().unwrap_or("-")),
            escape_html(&g.grab.client_type),
            escape_html(g.grab.client_ref.as_deref().unwrap_or("-")),
            escape_html(&g.grab.state),
            if g.grab.dry_run != 0 { "yes" } else { "no" },
            escape_html(&g.grab.updated_at),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Grabs</h1>
<table><thead><tr><th>Release</th><th>Media</th><th>Client</th><th>Ref</th><th>State</th><th>Dry Run</th><th>Updated</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Grabs", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn queue_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(snap) = state.api.queue().await else {
        return security_headers_html(StatusCode::BAD_GATEWAY, "<h1>Download queue unavailable</h1><p>Check the daemon and configured download clients.</p>".to_owned());
    };
    let mut q_rows = String::new();
    for item in snap.queue.iter().chain(snap.history.iter()) {
        let _ = write!(
            q_rows,
            "<tr><td>{}</td><td>{}</td><td>{:?}</td><td>{:.0}%</td><td>{}</td></tr>",
            escape_html(&item.client_type),
            escape_html(&item.title),
            item.state,
            item.progress * 100.0,
            escape_html(&item.client_ref),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Download Queue &amp; History</h1>
<table><thead><tr><th>Client</th><th>Title</th><th>State</th><th>Progress</th><th>Ref</th></tr></thead>
<tbody>{q_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "Queue", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn file_events_page(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let rows = state.api.list_file_events().await.unwrap_or_default();
    let mut table_rows = String::new();
    for ev in &rows {
        let _ = write!(
            table_rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            escape_html(&ev.event_type),
            escape_html(&ev.path),
            ev.size_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            escape_html(&ev.detected_at),
        );
    }
    let body = format!(
        r#"<div class="card"><h1>Observed File Events</h1>
<table><thead><tr><th>Event</th><th>Path</th><th>Size</th><th>Detected</th></tr></thead>
<tbody>{table_rows}</tbody></table></div>"#
    );
    let page = render_layout(&state, &sess, "File Events", &body).await;
    security_headers_html(StatusCode::OK, page)
}

pub(super) async fn definitions_panel(state: &WebState, sess: &SessionEntry) -> String {
    let defs = state.api.list_indexers().await.unwrap_or_default();
    let mut rows = String::new();
    for d in &defs {
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
            escape_html(&d.name),
            escape_html(&d.kind),
            escape_html(&d.version),
            escape_html(d.previous_version.as_deref().unwrap_or("-")),
            escape_html(&d.sha256.chars().take(12).collect::<String>()),
            escape_html(&d.installed_at),
        );
    }
    format!(
        r#"<details class="card"><summary>Indexer definitions</summary>
<form method="post" action="/indexers/reload"><input type="hidden" name="_csrf" value="{}"><button type="submit">Reload Definitions</button></form>
<table><thead><tr><th>Name</th><th>Kind</th><th>Version</th><th>Previous</th><th>SHA-256</th><th>Installed</th></tr></thead>
<tbody>{rows}</tbody></table></details>"#,
        escape_html(&sess.csrf_token)
    )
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.reload_indexers().await.is_err() {
        return action_failed();
    }
    Redirect::to("/indexers").into_response()
}

pub(super) async fn render_libraries_view(
    state: &WebState,
    sess: &SessionEntry,
    error_msg: Option<&str>,
) -> String {
    let libs = state.api.list_libraries().await.unwrap_or_default();
    let schemas = state.api.schemas().await.unwrap_or_default();

    if schemas.is_empty() {
        return render_layout(state, sess, "Libraries", r#"<h1>Libraries</h1><p>Enable a plugin and restart Annatarr to add or scan folders. <a href="/settings">Review retained data</a></p>"#).await;
    }
    let summary = state.api.summary().await.ok();
    let catalogs = summary
        .as_ref()
        .map(|s| s.catalogs.as_slice())
        .unwrap_or_default();
    let settings = catalog::settings(catalogs, &schemas, &escape_html(&sess.csrf_token));
    let mut rows = String::new();
    for lib in &libs {
        let scan_label = if schemas
            .iter()
            .any(|s| s.name == lib.plugin_name && s.schema.media_type == "movie")
        {
            "Scan &amp; Review"
        } else {
            "Scan &amp; Add Items"
        };
        let _ = write!(
            rows,
            r#"<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>
  <form class="inline" method="post" action="/libraries/{}/scan"><input type="hidden" name="_csrf" value="{}"><button type="submit">Scan Now</button></form>
  <form class="inline" method="post" action="/libraries/{}/import"><input type="hidden" name="_csrf" value="{}"><button type="submit">{scan_label}</button></form>
  <details><summary>Detach folder</summary><form method="post" action="/libraries/{}/delete"><input type="hidden" name="_csrf" value="{}"><p>Stop watching this folder and clear its file associations? Files stay on disk.</p><button class="danger" type="submit">Confirm detach</button></form></details>
</td></tr>"#,
            escape_html(&lib.path),
            escape_html(
                catalogs
                    .iter()
                    .find(|c| c.id == lib.catalog_id)
                    .map(|c| c.name.as_str())
                    .unwrap_or(&lib.library_slug)
            ),
            lib.file_count,
            escape_html(&lib.created_at),
            lib.id,
            escape_html(&sess.csrf_token),
            lib.id,
            escape_html(&sess.csrf_token),
            lib.id,
            escape_html(&sess.csrf_token),
        );
    }

    let mut plugin_options = String::new();
    for c in catalogs {
        let _ = write!(
            plugin_options,
            r#"<option value="{}">{}</option>"#,
            escape_html(&c.slug),
            escape_html(&c.name)
        );
    }

    let err_html = error_msg
        .map(|m| format!(r#"<p class="error">{}</p>"#, escape_html(m)))
        .unwrap_or_default();

    let body = format!(
        r#"{err_html}{settings}<div class="card">
<h2>Library folders</h2>
<p>Configured directories are observed read-only for existing quality information and live filesystem events.</p>
<table>
  <thead><tr><th>Directory Path</th><th>Library</th><th>Observed Files</th><th>Added</th><th>Actions</th></tr></thead>
  <tbody>{rows}</tbody>
</table>
</div>
<div class="card">
<h2>Add Library Folder</h2>
<form method="post" action="/libraries/add">
  <input type="hidden" name="_csrf" value="{csrf}">
  <div class="field-row"><label>Directory Path *</label><input type="text" name="path" placeholder="/media/shows" required></div>
  <div class="field-row"><label>Library *</label><select name="plugin_name" required>{plugin_options}</select></div>
  <div class="field-row"><label>On adding a folder</label><select name="scan"><option value="import" selected>Scan and import (movies require review)</option><option value="true">Scan only for manual review</option><option value="false">Skip initial scan</option></select></div>
  <button type="submit">Add folder</button>
</form>
</div>"#,
        csrf = escape_html(&sess.csrf_token),
    );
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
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
            "<h1>403 Invalid CSRF token</h1>".to_owned(),
        );
    }
    if state.api.delete_library(id).await.is_err() {
        return action_failed();
    }
    Redirect::to("/libraries").into_response()
}

pub(super) fn render_schema_form_fields(
    schema: &MediaSchema,
    existing: Option<&serde_json::Value>,
    quality: Option<&str>,
) -> String {
    let mut ranked_qualities: Vec<&QualityDef> = schema.qualities.iter().collect();
    ranked_qualities.sort_by_key(|q| q.rank);

    let mut out = String::new();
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
                let _ = write!(
                    out,
                    r#"<input type="hidden" name="prop_{}" value="{}">"#,
                    escape_html(&f.name),
                    escape_html(&format_prop_for_display(Some(value)))
                );
            }
            continue;
        }
        let grp = f.group.clone().unwrap_or_else(|| "Properties".to_owned());
        groups.entry(grp).or_default().push(f);
    }

    for (group_name, fields) in groups {
        let _ = write!(
            out,
            "<fieldset><legend>{}</legend>",
            escape_html(&group_name)
        );
        for f in fields {
            let current_val = existing
                .and_then(|obj| obj.get(&f.name))
                .map(|v| format_prop_for_display(Some(v)))
                .or_else(|| {
                    quality
                        .filter(|_| f.name == "quality_cutoff")
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let req_attr = if f.required { " required" } else { "" };
            let req_mark = if f.required { " *" } else { "" };
            let input_name = format!("prop_{}", f.name);

            let _ = write!(
                out,
                r#"<div class="field-row"><label for="{}">{}{}</label>"#,
                escape_html(&input_name),
                escape_html(&f.label),
                req_mark
            );
            match f.widget.as_deref() {
                Some("textarea") => {
                    let _ = write!(
                        out,
                        r#"<textarea id="{0}" name="{}" rows="3"{req_attr}>{}</textarea>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                Some("date") => {
                    let _ = write!(
                        out,
                        r#"<input type="date" id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                Some("select") if f.name.contains("quality") => {
                    let _ = write!(
                        out,
                        r#"<select id="{0}" name="{}"{req_attr}><option value="">-- none --</option>"#,
                        escape_html(&input_name)
                    );
                    for q in &ranked_qualities {
                        let sel = if q.label == current_val {
                            " selected"
                        } else {
                            ""
                        };
                        let _ = write!(
                            out,
                            r#"<option value="{}"{sel}>{}</option>"#,
                            escape_html(&q.label),
                            escape_html(&q.label)
                        );
                    }
                    out.push_str("</select>");
                }
                _ if f.kind == "flag" => {
                    let sel_true = if current_val == "true" {
                        " selected"
                    } else {
                        ""
                    };
                    let sel_false = if current_val == "false" {
                        " selected"
                    } else {
                        ""
                    };
                    let _ = write!(
                        out,
                        r#"<select id="{0}" name="{}"><option value="">-- unset --</option><option value="true"{sel_true}>Yes</option><option value="false"{sel_false}>No</option></select>"#,
                        escape_html(&input_name)
                    );
                }
                _ if f.kind == "int" || f.kind == "real" => {
                    let step = if f.kind == "real" {
                        r#" step="any""#
                    } else {
                        ""
                    };
                    let _ = write!(
                        out,
                        r#"<input type="number"{step} id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
                _ => {
                    let input_type = if f.kind == "date" { "date" } else { "text" };
                    let _ = write!(
                        out,
                        r#"<input type="{input_type}" id="{0}" name="{}" value="{}"{req_attr}>"#,
                        escape_html(&input_name),
                        escape_html(&current_val)
                    );
                }
            }
            out.push_str("</div>");
        }
        out.push_str("</fieldset>");
    }
    out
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
