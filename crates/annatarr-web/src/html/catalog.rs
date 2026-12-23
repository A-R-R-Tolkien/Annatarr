//! Named libraries and their effective presentation defaults.
use super::*;
use annatarr_core::catalog::{Catalog, Change};

pub(super) fn project(
    plugins: &[LoadedPlugin],
    summary: Option<&LibrarySummary>,
) -> Vec<LoadedPlugin> {
    let Some(summary) = summary else {
        return Vec::new();
    };
    summary
        .catalogs
        .iter()
        .filter_map(|c| {
            let mut p = plugins.iter().find(|p| p.name == c.plugin_name)?.clone();
            p.name = c.slug.clone();
            p.schema.display_name = c.name.clone();
            if !c.layout.is_empty() {
                p.schema.ui.library.layout = c.layout.clone();
            }
            p.enrich_enabled &= c.metadata_enabled;
            Some(p)
        })
        .collect()
}

pub(super) async fn schemas(state: &WebState) -> Result<Vec<LoadedPlugin>> {
    let (schemas, summary) = tokio::try_join!(state.api.schemas(), state.api.summary())?;
    Ok(project(&schemas, Some(&summary)))
}

pub(super) async fn legacy(state: &WebState, key: &str) -> Option<String> {
    state
        .api
        .summary()
        .await
        .ok()?
        .catalogs
        .into_iter()
        .find(|c| c.is_default && c.plugin_name == key && c.slug != key)
        .map(|c| c.slug)
}

fn options(choices: &[(&str, &str)], current: &str) -> String {
    choices
        .iter()
        .map(|(value, label)| {
            let selected = if *value == current { " selected" } else { "" };
            format!(
                r#"<option value="{}"{selected}>{}</option>"#,
                escape_html(value),
                escape_html(label)
            )
        })
        .collect()
}

pub(super) fn settings(rows: &[Catalog], plugins: &[LoadedPlugin], csrf: &str) -> String {
    let mut html = String::from(
        r#"<section class="card"><h1>Libraries</h1><p>Each library has its own titles, folders and defaults. Renaming a library keeps its URL.</p>"#,
    );
    for c in rows {
        let Some(p) = plugins.iter().find(|p| p.name == c.plugin_name) else {
            continue;
        };
        let name = escape_html(&c.name);
        let slug = escape_html(&c.slug);
        let id = c.id;
        let layout = options(
            &[
                ("", "Plugin default"),
                ("poster_grid", "Posters"),
                ("cover_grid", "Covers"),
                ("data_table", "Table"),
            ],
            &c.layout,
        );
        let mut qualities = vec![("", "Plugin default")];
        qualities.extend(
            p.schema
                .qualities
                .iter()
                .map(|q| (q.label.as_str(), q.label.as_str())),
        );
        let quality = options(&qualities, &c.quality);
        let checked = |b| if b { " checked" } else { "" };
        let _ = write!(
            html,
            r#"<details class="library-editor"><summary>{name} · /library/{slug}</summary>
        <form method="post" action="/libraries/manage">
        <input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="id" value="{id}">
        <input type="hidden" name="plugin" value="{}">
        <label>Library name<input name="name" value="{name}" maxlength="80" required></label>
        <label>Default view<select name="layout">{layout}</select></label>
        <label>Quality cutoff for new titles<select name="quality">{quality}</select></label>
        <label><input type="checkbox" name="monitored"{}> Monitor new titles</label>
        <label><input type="checkbox" name="metadata"{}> Enable metadata refresh</label>
        <button>Save changes</button></form>"#,
            escape_html(&c.plugin_name),
            checked(c.monitored),
            checked(c.metadata_enabled)
        );
        if !c.is_default {
            let _ = write!(
                html,
                r#"<details><summary>Remove library</summary><form method="post" action="/libraries/manage">
            <input type="hidden" name="_csrf" value="{csrf}"><input type="hidden" name="id" value="{id}">
            <label>Only empty libraries can be removed. Files stay on disk. Type {name} to confirm.<input name="confirmation" required></label>
            <button class="danger">Remove library</button></form></details>"#
            );
        }
        html.push_str("</details>");
    }
    let choices = plugins
        .iter()
        .map(|p| (p.name.as_str(), p.schema.display_name.as_str()))
        .collect::<Vec<_>>();
    let _ = write!(
        html,
        r#"<form id="new-library" class="library-editor" method="post" action="/libraries/manage">
    <h2>Add library</h2><input type="hidden" name="_csrf" value="{csrf}">
    <label>Name<input name="name" placeholder="Kids Movies" maxlength="80" required></label>
    <label>Media plugin<select name="plugin">{}</select></label>
    <input type="hidden" name="monitored" value="on"><input type="hidden" name="metadata" value="on">
    <button>Create library</button></form></section>"#,
        options(&choices, "")
    );
    html
}

pub(super) async fn manage(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let get = |key| form_value(&fields, key).unwrap_or_default();
    let id = match form_value(&fields, "id")
        .map(|s| s.parse::<i64>())
        .transpose()
    {
        Ok(id) => id,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let change = if let Some(confirmation) = form_value(&fields, "confirmation") {
        let Some(id) = id else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        Change::Remove { id, confirmation }
    } else {
        Change::Save {
            id,
            plugin: get("plugin"),
            name: get("name"),
            layout: get("layout"),
            quality: get("quality"),
            monitored: get("monitored") == "on",
            metadata_enabled: get("metadata") == "on",
        }
    };
    if let Err(err) = state.api.change_catalog(&change).await {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            render_libraries_view(&state, &sess, Some(&err.to_string())).await,
        );
    }
    Redirect::to("/libraries").into_response()
}
