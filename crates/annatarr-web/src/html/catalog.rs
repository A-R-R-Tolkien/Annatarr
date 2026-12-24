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

struct SelectOption<'a> {
    value: &'a str,
    label: &'a str,
    selected: bool,
}

struct CatalogEditorRow<'a> {
    id: i64,
    name: &'a str,
    slug: &'a str,
    plugin_name: &'a str,
    layout_options: Vec<SelectOption<'a>>,
    quality_options: Vec<SelectOption<'a>>,
    monitored: bool,
    metadata_enabled: bool,
    is_default: bool,
}

#[derive(Template)]
#[template(path = "catalog-settings.html")]
struct CatalogSettingsTemplate<'a> {
    csrf: &'a str,
    rows: Vec<CatalogEditorRow<'a>>,
    plugin_options: Vec<SelectOption<'a>>,
}

pub(super) fn settings(rows: &[Catalog], plugins: &[LoadedPlugin], csrf: &str) -> String {
    let editor_rows = rows
        .iter()
        .filter_map(|c| {
            let p = plugins.iter().find(|p| p.name == c.plugin_name)?;
            let layout_options = [
                ("", "Plugin default"),
                ("poster_grid", "Posters"),
                ("cover_grid", "Covers"),
                ("data_table", "Table"),
            ]
            .into_iter()
            .map(|(value, label)| SelectOption {
                value,
                label,
                selected: value == c.layout,
            })
            .collect();
            let mut quality_options = vec![SelectOption {
                value: "",
                label: "Plugin default",
                selected: c.quality.is_empty(),
            }];
            quality_options.extend(p.schema.qualities.iter().map(|q| SelectOption {
                value: q.label.as_str(),
                label: q.label.as_str(),
                selected: q.label == c.quality,
            }));
            Some(CatalogEditorRow {
                id: c.id,
                name: &c.name,
                slug: &c.slug,
                plugin_name: &c.plugin_name,
                layout_options,
                quality_options,
                monitored: c.monitored,
                metadata_enabled: c.metadata_enabled,
                is_default: c.is_default,
            })
        })
        .collect();
    let plugin_options = plugins
        .iter()
        .map(|p| SelectOption {
            value: p.name.as_str(),
            label: p.schema.display_name.as_str(),
            selected: false,
        })
        .collect();
    CatalogSettingsTemplate {
        csrf,
        rows: editor_rows,
        plugin_options,
    }
    .render()
    .expect("render catalog settings")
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
