//! All markup and styles live here on the host. Plugin input supplies data only.
use super::*;

pub(super) async fn settings_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if headers.contains_key("x-plugin-panel") {
        return security_headers_html(StatusCode::OK, plugin_panel(&state, &sess, &query).await);
    }
    render_settings_page(&state, &sess, &query, None).await
}

fn plugin_type_label(kind: &annatarr_core::plugin::PluginType) -> String {
    use annatarr_core::plugin::PluginType;
    match kind {
        PluginType::Media(label) => format!("Media ({label})"),
        PluginType::Discovery => "Discovery".into(),
        PluginType::Sidecar => "Sidecar".into(),
        PluginType::Unknown => "Unknown".into(),
    }
}

struct UpdatedNotice<'a> {
    name: &'a str,
    version: Option<&'a str>,
    config_path_differs: bool,
}

struct UpdatedAllNotice<'a> {
    count: &'a str,
    failed: usize,
    config_path_differs: bool,
}

enum SnapshotState<'a> {
    Checked {
        checked_at: Option<&'a str>,
        empty: bool,
        can_update_all: bool,
    },
    Unchecked,
    Error,
}

fn sidecar_activity(status: &annatarr_core::plugin::PluginStatus) -> Option<String> {
    let types = status.effective_media_types.as_ref()?;
    Some(if types.is_empty() {
        "Idle — no compatible media plugins".into()
    } else {
        format!("Active — {}", types.join(", "))
    })
}

struct PluginRow {
    activity: Option<String>,
    name: String,
    official: bool,
    author: String,
    plugin_type: String,
    installed: String,
    available: String,
    status: String,
    install_dialog_idx: Option<usize>,
    can_update: bool,
    can_reload: bool,
    can_disable: bool,
    has_actions: bool,
}

struct InstallDialog {
    idx: usize,
    name: String,
    official: bool,
    author: String,
    description: String,
    requested_hosts: Vec<String>,
    requested_credentials: String,
}

#[derive(Template)]
#[template(path = "plugin-panel.html")]
struct PluginPanelTemplate<'a> {
    checked: bool,
    updated: Option<UpdatedNotice<'a>>,
    updated_all: Option<UpdatedAllNotice<'a>>,
    reloaded: Option<&'a str>,
    installed: Option<&'a str>,
    disabled: Option<&'a str>,
    csrf: &'a str,
    snapshot_state: SnapshotState<'a>,
    rows: Vec<PluginRow>,
    dialogs: Vec<InstallDialog>,
    debug_assertions: bool,
}

async fn plugin_panel(
    state: &WebState,
    sess: &SessionEntry,
    query: &BTreeMap<String, String>,
) -> String {
    let loaded_statuses = state.api.plugins().await.unwrap_or_default();
    let loaded_by_name: BTreeMap<&str, &annatarr_core::plugin::PluginStatus> = loaded_statuses
        .iter()
        .map(|s| (s.name.as_str(), s))
        .collect();
    let mut catalog_names = std::collections::BTreeSet::<String>::new();
    let mut rows = Vec::new();
    let mut dialogs = Vec::new();
    let snapshot_res = state.api.plugin_updates().await;
    let snapshot_state = match &snapshot_res {
        Ok(snapshot) if snapshot.checked_at.is_some() => {
            for (idx, info) in snapshot.plugins.iter().enumerate() {
                catalog_names.insert(info.name.clone());
                let loaded = loaded_by_name.get(info.name.as_str()).copied();
                let installed = info.installed_version.as_deref().unwrap_or("—").to_owned();
                let status = if loaded.is_some_and(|s| s.disabled_due_to_errors) {
                    if info.status == "current" {
                        String::from("disabled (errors)")
                    } else {
                        format!("{} — disabled (errors)", info.status)
                    }
                } else {
                    info.status.clone()
                };
                let install_dialog_idx = if info.can_install {
                    dialogs.push(InstallDialog {
                        idx,
                        name: info.name.clone(),
                        official: info.official,
                        author: info.author.clone(),
                        description: info.description.clone(),
                        requested_hosts: info.requested_hosts.clone(),
                        requested_credentials: info.requested_credentials.join(", "),
                    });
                    Some(idx)
                } else {
                    None
                };
                let can_reload = loaded.is_some();
                let has_actions = info.can_install || info.can_update || can_reload || info.can_disable;
                rows.push(PluginRow {
                    activity: loaded.and_then(sidecar_activity),
                    name: info.name.clone(),
                    official: info.official,
                    author: if info.author.is_empty() {
                        "—".into()
                    } else {
                        info.author.clone()
                    },
                    plugin_type: plugin_type_label(&info.plugin_type),
                    installed,
                    available: info.available_version.clone(),
                    status,
                    install_dialog_idx,
                    can_update: info.can_update,
                    can_reload,
                    can_disable: info.can_disable,
                    has_actions,
                });
            }
            SnapshotState::Checked {
                checked_at: snapshot.checked_at.as_deref(),
                empty: snapshot.plugins.is_empty() && loaded_statuses.is_empty(),
                can_update_all: snapshot.plugins.iter().any(|p| p.can_update),
            }
        }
        Ok(_) => SnapshotState::Unchecked,
        Err(_) => SnapshotState::Error,
    };
    for status in &loaded_statuses {
        if catalog_names.contains(status.name.as_str()) {
            continue;
        }
        let state_label = if status.disabled_due_to_errors {
            "disabled (errors)"
        } else if status.enabled {
            "loaded"
        } else {
            "disabled"
        };
        rows.push(PluginRow {
            activity: sidecar_activity(status),
            name: status.name.clone(),
            official: false,
            author: if status.author.is_empty() {
                "—".into()
            } else {
                status.author.clone()
            },
            plugin_type: plugin_type_label(&status.plugin_type),
            installed: "—".into(),
            available: "—".into(),
            status: state_label.into(),
            install_dialog_idx: None,
            can_update: false,
            can_reload: true,
            can_disable: false,
            has_actions: true,
        });
    }
    PluginPanelTemplate {
        checked: query.contains_key("checked"),
        updated: query.get("updated").map(|name| UpdatedNotice {
            name: name.as_str(),
            version: query.get("version").map(String::as_str),
            config_path_differs: query.contains_key("config_path_differs"),
        }),
        updated_all: query.get("updated_all").map(|count| UpdatedAllNotice {
            count: count.as_str(),
            failed: query
                .get("failed_all")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0),
            config_path_differs: query.contains_key("config_path_differs"),
        }),
        reloaded: query.get("reloaded").map(String::as_str),
        installed: query.get("installed").map(String::as_str),
        disabled: query.get("disabled").map(String::as_str),
        csrf: &sess.csrf_token,
        snapshot_state,
        rows,
        dialogs,
        debug_assertions: cfg!(debug_assertions),
    }
    .render()
    .expect("render plugin panel")
}

struct SelectOption<'a> {
    value: &'a str,
    label: &'a str,
    selected: bool,
}

struct GeneralSettingsView<'a> {
    dry_run: bool,
    max_grabs_per_cycle: usize,
    imports_enabled: bool,
    download_root: Option<&'a str>,
    method_options: Vec<SelectOption<'a>>,
    imports_fallback_to_copy: bool,
}

enum PluginPref<'a> {
    MetadataProviderLink(&'a str),
    Select {
        name: &'a str,
        label: &'a str,
        help: &'a str,
        options: Vec<SelectOption<'a>>,
    },
}

struct PluginSettingsCard<'a> {
    display_name: &'a str,
    plugin_name: &'a str,
    prefs: Vec<PluginPref<'a>>,
}

enum DormantState {
    Loaded(Vec<String>),
    Error,
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPageTemplate<'a> {
    saved: bool,
    key_revoked: bool,
    key_deleted: bool,
    deleted: bool,
    csrf: &'a str,
    general: Option<GeneralSettingsView<'a>>,
    plugin_panel: String,
    no_plugins: bool,
    plugin_cards: Vec<PluginSettingsCard<'a>>,
    dormant: DormantState,
    api_keys_section: String,
}

pub(super) async fn render_settings_page(
    state: &WebState,
    sess: &SessionEntry,
    query: &BTreeMap<String, String>,
    newly_created_key: Option<&annatarr_core::api::CreatedApiKey>,
) -> Response {
    let Ok(plugins) = state.api.schemas().await else {
        return action_failed();
    };
    let runtime_view = state.api.runtime_settings().await.ok();
    let general = runtime_view.as_ref().map(|view| {
        let rt = &view.settings;
        let method_options = [
            (
                "auto",
                "Automatic (hardlink for torrents, move for NZBs)",
                annatarr_core::importer::Method::Auto,
            ),
            (
                "hardlink",
                "Hardlink",
                annatarr_core::importer::Method::Hardlink,
            ),
            ("move", "Move", annatarr_core::importer::Method::Move),
            ("copy", "Copy", annatarr_core::importer::Method::Copy),
        ]
        .into_iter()
        .map(|(value, label, method)| SelectOption {
            value,
            label,
            selected: rt.imports_method == method,
        })
        .collect();
        GeneralSettingsView {
            dry_run: rt.dry_run,
            max_grabs_per_cycle: rt.max_grabs_per_cycle,
            imports_enabled: rt.imports_enabled,
            download_root: view
                .download_root
                .as_deref()
                .filter(|_| view.download_root_configured),
            method_options,
            imports_fallback_to_copy: rt.imports_fallback_to_copy,
        }
    });
    let panel_html = plugin_panel(state, sess, query).await;
    let no_plugins = plugins.is_empty();
    let plugin_cards = plugins
        .iter()
        .filter(|p| !p.schema.settings.is_empty())
        .map(|plugin| {
            let schema = &plugin.schema;
            let prefs = schema
                .settings
                .iter()
                .map(|pref| {
                    let current = schema
                        .values
                        .get(&pref.name)
                        .unwrap_or(&pref.initial);
                    if pref.name == "metadata_provider" {
                        PluginPref::MetadataProviderLink(current.as_str())
                    } else {
                        let opts: Vec<&str> = if pref.kind == "toggle" {
                            vec!["true", "false"]
                        } else {
                            pref.options.iter().map(String::as_str).collect()
                        };
                        let options = opts
                            .into_iter()
                            .map(|value| {
                                let label = match value {
                                    "true" => "Enabled",
                                    "false" => "Disabled",
                                    "none" => "None",
                                    "provider" => "Provider default",
                                    _ => value,
                                };
                                SelectOption {
                                    value,
                                    label,
                                    selected: current == value,
                                }
                            })
                            .collect();
                        PluginPref::Select {
                            name: &pref.name,
                            label: &pref.label,
                            help: &pref.help,
                            options,
                        }
                    }
                })
                .collect();
            PluginSettingsCard {
                display_name: &schema.display_name,
                plugin_name: &plugin.name,
                prefs,
            }
        })
        .collect();
    let dormant = match state.api.dormant_plugins().await {
        Ok(names) => DormantState::Loaded(names),
        Err(_) => DormantState::Error,
    };
    let api_keys_section = api_keys::render_section(state, &sess.csrf_token, newly_created_key).await;
    let body = SettingsPageTemplate {
        saved: query.contains_key("saved"),
        key_revoked: query.contains_key("key_revoked"),
        key_deleted: query.contains_key("key_deleted"),
        deleted: query.contains_key("deleted"),
        csrf: &sess.csrf_token,
        general,
        plugin_panel: panel_html,
        no_plugins,
        plugin_cards,
        dormant,
        api_keys_section,
    }
    .render()
    .expect("render settings");
    let page = render_layout(state, sess, "Plugin settings", &body).await;
    let mut resp = security_headers_html(StatusCode::OK, page);
    if newly_created_key.is_some() {
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        );
    }
    resp
}

pub(super) async fn general_settings_action(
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
            error_page("Invalid CSRF token", None, None),
        );
    }
    let max_grabs_per_cycle = form_value(&fields, "max_grabs_per_cycle")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let imports_method = match form_value(&fields, "imports_method").as_deref() {
        Some("hardlink") => annatarr_core::importer::Method::Hardlink,
        Some("move") => annatarr_core::importer::Method::Move,
        Some("copy") => annatarr_core::importer::Method::Copy,
        Some("auto") | None => annatarr_core::importer::Method::Auto,
        _ => {
            return security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Invalid import method",
                    None,
                    Some(("/settings", "Back to settings")),
                ),
            );
        }
    };
    let next = annatarr_core::config::RuntimeSettings {
        dry_run: form_value(&fields, "dry_run").is_some(),
        max_grabs_per_cycle,
        imports_enabled: form_value(&fields, "imports_enabled").is_some(),
        imports_method,
        imports_fallback_to_copy: form_value(&fields, "imports_fallback_to_copy").is_some(),
    };
    if let Err(err) = state.api.save_runtime_settings(&next).await {
        let msg = err.to_string();
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Settings could not be saved",
                Some(&msg),
                Some(("/settings", "Back to settings")),
            ),
        );
    }
    Redirect::to("/settings?saved=1").into_response()
}

pub(super) async fn check_plugin_updates_action(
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
            error_page("Invalid CSRF token", None, None),
        );
    }
    if let Err(err) = state.api.check_plugin_updates().await {
        let msg = err.to_string();
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            error_page(
                "Could not check plugin updates",
                Some(&msg),
                Some(("/settings", "Back to settings")),
            ),
        );
    }
    Redirect::to("/settings?checked=1").into_response()
}

pub(super) async fn update_plugin_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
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
    match state.api.update_plugin(&plugin).await {
        Ok(res) => {
            let enc = percent_encoding::NON_ALPHANUMERIC;
            let name = percent_encoding::utf8_percent_encode(&res.name, enc);
            let version = percent_encoding::utf8_percent_encode(&res.version, enc);
            let suffix = if res.config_path_differs {
                "&config_path_differs=1"
            } else {
                ""
            };
            Redirect::to(&format!(
                "/settings?updated={name}&version={version}{suffix}"
            ))
            .into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Plugin update failed",
                    Some(&msg),
                    Some(("/settings", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn update_all_plugins_action(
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
            error_page("Invalid CSRF token", None, None),
        );
    }
    match state.api.update_all_plugins().await {
        Ok(res) => {
            let mut url = format!("/settings?updated_all={}", res.updated.len());
            if !res.failed.is_empty() {
                let _ = write!(url, "&failed_all={}", res.failed.len());
            }
            if res.updated.iter().any(|u| u.config_path_differs) {
                url.push_str("&config_path_differs=1");
            }
            Redirect::to(&url).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_GATEWAY,
                error_page(
                    "Plugin update failed",
                    Some(&msg),
                    Some(("/settings", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn install_plugin_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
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
    let approved_hosts: Vec<String> = fields
        .iter()
        .filter(|(k, _)| k == "host")
        .map(|(_, v)| v.clone())
        .collect();
    let force = cfg!(debug_assertions) && form_value(&fields, "force").is_some();
    match state
        .api
        .install_plugin(
            &plugin,
            &annatarr_core::api::service::InstallPluginRequest {
                approved_hosts,
                force,
            },
        )
        .await
    {
        Ok(res) => {
            let name = percent_encoding::utf8_percent_encode(
                &res.name,
                percent_encoding::NON_ALPHANUMERIC,
            );
            Redirect::to(&format!("/settings?installed={name}")).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Plugin install failed",
                    Some(&msg),
                    Some(("/settings", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn disable_plugin_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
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
    match state.api.disable_plugin(&plugin).await {
        Ok(()) => {
            let name =
                percent_encoding::utf8_percent_encode(&plugin, percent_encoding::NON_ALPHANUMERIC);
            Redirect::to(&format!("/settings?disabled={name}")).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Could not disable plugin",
                    Some(&msg),
                    Some(("/settings", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn reload_plugin_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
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
    match state.api.reload_plugin(&plugin).await {
        Ok(loaded) => {
            let name = percent_encoding::utf8_percent_encode(
                &loaded.name,
                percent_encoding::NON_ALPHANUMERIC,
            );
            Redirect::to(&format!("/settings?reloaded={name}")).into_response()
        }
        Err(err) => {
            let msg = err.to_string();
            security_headers_html(
                StatusCode::BAD_REQUEST,
                error_page(
                    "Plugin reload failed",
                    Some(&msg),
                    Some(("/settings", "Back to settings")),
                ),
            )
        }
    }
}

pub(super) async fn purge_action(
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
            error_page("Invalid CSRF token", None, None),
        );
    }
    let name = form_value(&fields, "name").unwrap_or_default();
    let confirmation = form_value(&fields, "confirmation").unwrap_or_default();
    if name.is_empty()
        || name != confirmation
        || state.api.purge_plugin(&name, &confirmation).await.is_err()
    {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Deletion could not be confirmed",
                None,
                Some(("/settings", "Check the inactive plugin name and try again")),
            ),
        );
    }
    Redirect::to("/settings?deleted=1").into_response()
}

pub(super) async fn settings_action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(plugin): Path<String>,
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
    let values = if form_value(&fields, "_reset").as_deref() == Some("true") {
        fields
            .into_iter()
            .filter(|(key, _)| key == "metadata_provider")
            .collect()
    } else {
        fields.into_iter().filter(|(k, _)| k != "_csrf").collect()
    };
    if state.api.save_settings(&plugin, &values).await.is_err() {
        return security_headers_html(
            StatusCode::BAD_REQUEST,
            error_page(
                "Settings could not be saved",
                None,
                Some(("/settings", "Review plugin options")),
            ),
        );
    }
    Redirect::to("/settings?saved=1").into_response()
}

pub(super) fn fields<'a>(schema: &'a MediaSchema, keys: &[String]) -> Vec<&'a FieldDef> {
    if keys.is_empty() {
        return schema.fields.iter().collect();
    }
    keys.iter()
        .filter_map(|key| schema.fields.iter().find(|field| field.name == *key))
        .collect()
}

fn genre_values(val: Option<&serde_json::Value>) -> Vec<String> {
    match val {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(serde_json::Value::String(s)) => s
            .split([',', '·'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn initials(name: &str) -> (String, Option<String>) {
    let mut parts = name.split_whitespace();
    let first = parts
        .next()
        .and_then(|word| word.chars().next())
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_owned());
    let second = parts
        .last()
        .and_then(|word| word.chars().next())
        .map(|ch| ch.to_uppercase().to_string());
    (first, second)
}

const MOVIE_OVERVIEW_FIELDS: &[&str] = &[
    "release_date",
    "runtime",
    "studio",
    "quality_cutoff",
    "overview",
    "genres",
];

enum MetadataEntry<'a> {
    Genres {
        label: &'a str,
        genres: Vec<String>,
    },
    Text {
        label: &'a str,
        value: String,
    },
}

struct MetadataPanel<'a> {
    synopsis: Option<String>,
    entries: Vec<MetadataEntry<'a>>,
}

#[derive(Template)]
#[template(path = "metadata-panel.html")]
struct MetadataPanelTemplate<'a> {
    panels: Vec<MetadataPanel<'a>>,
}

fn build_metadata_entry<'a>(field: &'a FieldDef, props: &serde_json::Value) -> Option<MetadataEntry<'a>> {
    if field.name == "genres" {
        let genres = genre_values(props.get(&field.name));
        return (!genres.is_empty()).then_some(MetadataEntry::Genres {
            label: &field.label,
            genres,
        });
    }
    let text = format_prop_for_display(props.get(&field.name));
    (!text.is_empty()).then_some(MetadataEntry::Text {
        label: &field.label,
        value: text,
    })
}

pub(super) fn metadata(schema: &MediaSchema, props: &serde_json::Value) -> String {
    let mut panels = Vec::new();
    for panel in schema
        .ui
        .sections
        .iter()
        .filter(|s| s.component == "metadata_panel")
    {
        let mut synopsis = None;
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for field in fields(schema, &panel.fields) {
            seen.insert(field.name.as_str());
            if field.name == "overview" {
                let text = format_prop_for_display(props.get(&field.name));
                if !text.is_empty() {
                    synopsis = Some(text);
                }
                continue;
            }
            if let Some(entry) = build_metadata_entry(field, props) {
                entries.push(entry);
            }
        }
        if schema.media_type == "movie" {
            for &key in MOVIE_OVERVIEW_FIELDS {
                if seen.contains(key) {
                    continue;
                }
                if let Some(field) = schema.fields.iter().find(|f| f.name == key) {
                    seen.insert(field.name.as_str());
                    if field.name == "overview" {
                        let text = format_prop_for_display(props.get(&field.name));
                        if !text.is_empty() {
                            synopsis = Some(text);
                        }
                        continue;
                    }
                    if let Some(entry) = build_metadata_entry(field, props) {
                        entries.push(entry);
                    }
                } else if key == "studio" {
                    let text = format_prop_for_display(props.get("studio"));
                    if !text.is_empty() {
                        seen.insert("studio");
                        entries.push(MetadataEntry::Text {
                            label: "Studio",
                            value: text,
                        });
                    }
                }
            }
        }
        if synopsis.is_some() || !entries.is_empty() {
            panels.push(MetadataPanel { synopsis, entries });
        }
    }
    if panels.is_empty() {
        return String::new();
    }
    MetadataPanelTemplate { panels }
        .render()
        .expect("render metadata panel")
}

pub(super) struct MediaCard {
    pub(super) id: i64,
    pub(super) detail: String,
    pub(super) image: String,
    pub(super) title: String,
    pub(super) status: String,
    pub(super) subtitle: String,
    pub(super) badges: Vec<String>,
    pub(super) status_kind: &'static str,
    pub(super) status_label: &'static str,
    pub(super) year: String,
    pub(super) ratings: String,
    pub(super) quality: String,
    pub(super) size_text: String,
    pub(super) release_date: String,
    pub(super) studio: String,
    pub(super) monitored: bool,
    pub(super) letter_anchor: Option<String>,
}

#[derive(Template)]
#[template(path = "media-grid.html")]
struct MediaGridTemplate<'a> {
    plugin_name: &'a str,
    layout_class: &'a str,
    cards: Vec<MediaCard>,
}

pub(super) fn media_grid(
    plugin_name: &str,
    layout_class: &str,
    cards: Vec<MediaCard>,
    _csrf: &str,
    _enrich_enabled: bool,
) -> String {
    MediaGridTemplate {
        plugin_name,
        layout_class,
        cards,
    }
    .render()
    .expect("render media grid")
}

fn validate_youtube_id(raw: &str) -> Option<&str> {
    let id = raw.trim();
    (id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

fn extract_youtube_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if let Some(id) = validate_youtube_id(trimmed) {
        return Some(id);
    }
    if let Some(rest) = trimmed
        .strip_prefix("https://www.youtube.com/watch?v=")
        .or_else(|| trimmed.strip_prefix("https://youtube.com/watch?v="))
        .or_else(|| trimmed.strip_prefix("https://youtu.be/"))
    {
        let candidate = rest.split(['&', '?', '#']).next().unwrap_or(rest);
        return validate_youtube_id(candidate);
    }
    None
}

#[derive(Template)]
#[template(path = "trailer.html")]
struct TrailerTemplate<'a> {
    id: &'a str,
    title: &'a str,
}

pub(super) fn trailer(props: &serde_json::Value, title: &str) -> String {
    let raw = props["youtube_trailer_id"]
        .as_str()
        .or_else(|| props["youtube_trailer"].as_str())
        .or_else(|| props["trailer_id"].as_str());
    let Some(id) = raw.and_then(extract_youtube_id) else {
        return String::new();
    };
    TrailerTemplate { id, title }
        .render()
        .expect("render trailer")
}

#[derive(Template)]
#[template(path = "backdrop.html")]
struct BackdropTemplate<'a> {
    src: &'a str,
}

pub(super) fn backdrop(props: &serde_json::Value) -> String {
    let Some(path) = props["backdrop_path"].as_str().map(str::trim) else {
        return String::new();
    };
    if props["poster_path"] == path {
        return String::new();
    }
    let src = if let Some(rel) = path.strip_prefix("https://artworks.thetvdb.com/") {
        if posters::validate_nested_path(rel).is_some() {
            format!("/posters/tvdb/{rel}")
        } else {
            return String::new();
        }
    } else if let Some(rest) = path.strip_prefix("https://thetvdb.com/banners/") {
        let rel = format!("banners/{rest}");
        if posters::validate_nested_path(&rel).is_some() {
            format!("/posters/tvdb/{rel}")
        } else {
            return String::new();
        }
    } else if let Some(rel) = path.strip_prefix("https://static.tvmaze.com/uploads/images/") {
        if posters::validate_tvmaze_path(rel).is_some() {
            format!("/posters/tvmaze/{rel}")
        } else {
            return String::new();
        }
    } else if let Some(file) = path
        .strip_prefix('/')
        .filter(|f| posters::validate_filename(f).is_some())
    {
        format!("/backdrops/{file}")
    } else {
        return String::new();
    };
    BackdropTemplate { src: &src }
        .render()
        .expect("render backdrop")
}

struct ScoreItem {
    source: &'static str,
    class: &'static str,
    score: String,
}

#[derive(Template)]
#[template(path = "review-scores.html")]
struct ReviewScoresTemplate {
    scores: Vec<ScoreItem>,
    has_reviews: bool,
}

struct ReviewItem<'a> {
    author: &'a str,
    text: &'a str,
}

#[derive(Template)]
#[template(path = "review-list.html")]
struct ReviewListTemplate<'a> {
    reviews: Vec<ReviewItem<'a>>,
}

pub(super) fn year(props: &serde_json::Value) -> Option<String> {
    props["year"]
        .as_i64()
        .filter(|&y| y > 0)
        .map(|y| y.to_string())
        .or_else(|| {
            props["year"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            props["release_date"]
                .as_str()
                .or_else(|| props["first_air_date"].as_str())
                .and_then(|d| d.trim().get(..4))
                .filter(|y| y.bytes().all(|b| b.is_ascii_digit()))
                .map(str::to_owned)
        })
}

pub(super) fn runtime_text(props: &serde_json::Value) -> Option<String> {
    let mins = props["runtime"]
        .as_u64()
        .or_else(|| props["runtime"].as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|&m| m > 0)?;
    let hours = mins / 60;
    let rem = mins % 60;
    Some(match (hours, rem) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    })
}

pub(super) fn certification(props: &serde_json::Value) -> Option<String> {
    let items: Vec<&str> = match props.get("certifications") {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect(),
        Some(serde_json::Value::String(s)) => s
            .split([',', '·'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let chosen = items
        .iter()
        .copied()
        .find(|s| s.to_ascii_uppercase().starts_with("US:"))
        .or_else(|| items.first().copied())?;
    let stripped = match chosen.split_once(':') {
        Some((prefix, rest))
            if prefix.len() == 2 && prefix.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            rest.trim()
        }
        _ => chosen,
    };
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

pub(super) fn reviews(props: &serde_json::Value) -> (String, String) {
    let mut scores = Vec::new();
    for (key, source, class) in [
        ("tmdb_rating", "TMDB", "tmdb"),
        ("imdb_rating", "IMDb", "imdb"),
    ] {
        if let Some(score) = props[key].as_f64().filter(|v| *v > 0.0 && *v <= 10.0) {
            scores.push(ScoreItem {
                source,
                class,
                score: format!("{score:.1}"),
            });
        }
    }
    if let Some(rt) = props["rotten_tomatoes_rating"]
        .as_f64()
        .filter(|v| *v > 0.0 && *v <= 100.0)
    {
        scores.push(ScoreItem {
            source: "RT",
            class: "rt",
            score: format!("{}%", rt.round() as i64),
        });
    }
    let review_items: Vec<ReviewItem<'_>> = props["tmdb_reviews"]
        .as_array()
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|row| row.as_str().and_then(|s| s.split_once('\n')))
        .map(|(author, text)| ReviewItem { author, text })
        .collect();
    let has_reviews = !review_items.is_empty();
    let excerpts = if has_reviews {
        ReviewListTemplate {
            reviews: review_items,
        }
        .render()
        .expect("render review list")
    } else {
        String::new()
    };
    let scores_html = if !scores.is_empty() || has_reviews {
        ReviewScoresTemplate {
            scores,
            has_reviews,
        }
        .render()
        .expect("render review scores")
    } else {
        String::new()
    };
    (scores_html, excerpts)
}

#[test]
fn review_content_and_backdrop_are_validated() {
    let mut props = serde_json::json!({
        "poster_path": "/cover.jpg",
        "backdrop_path": "/cover.jpg",
        "tmdb_rating": 8.6,
        "rotten_tomatoes_rating": 96.0,
        "certifications": ["GB:U", "US:NR"],
        "tmdb_reviews": ["Ada\n<script>"]
    });
    assert!(backdrop(&props).is_empty());
    props["backdrop_path"] = "/scene.jpg".into();
    assert!(backdrop(&props).contains("/backdrops/scene.jpg"));
    let (scores, text) = reviews(&props);
    assert!(scores.contains("8.6") && !scores.contains("/10"));
    assert!(scores.contains(r#"<b class="rt">RT</b> 96%"#));
    assert!(text.contains("&#60;script&#62;") && !text.contains("<script>"));
    assert_eq!(certification(&props).as_deref(), Some("NR"));
    assert_eq!(
        certification(&serde_json::json!({"certifications": ["PG-13"]})).as_deref(),
        Some("PG-13")
    );
    assert_eq!(
        certification(&serde_json::json!({"certifications": ["GB:15"]})).as_deref(),
        Some("15")
    );
    assert_eq!(certification(&serde_json::json!({})), None);
    assert_eq!(
        year(&serde_json::json!({"year": 1957})).as_deref(),
        Some("1957")
    );
    assert_eq!(
        year(&serde_json::json!({"release_date": "1957-04-10"})).as_deref(),
        Some("1957")
    );
    assert_eq!(year(&serde_json::json!({})), None);
    assert_eq!(
        runtime_text(&serde_json::json!({"runtime": 97})).as_deref(),
        Some("1h 37m")
    );
    assert_eq!(
        runtime_text(&serde_json::json!({"runtime": 60})).as_deref(),
        Some("1h")
    );
    assert_eq!(
        runtime_text(&serde_json::json!({"runtime": "45"})).as_deref(),
        Some("45m")
    );
    assert_eq!(runtime_text(&serde_json::json!({"runtime": 0})), None);
}

type ParsedCredit = (String, String, Option<String>, String, Option<String>);

fn parse_credits(props: &serde_json::Value) -> (Vec<ParsedCredit>, Vec<ParsedCredit>) {
    let mut cast = Vec::new();
    let mut crew = Vec::new();
    for entry in props["tmdb_credits"].as_array().into_iter().flatten() {
        type Credit = (String, String, Option<String>, Option<String>);
        let Some((kind, name, role, photo)) = entry
            .as_str()
            .and_then(|s| serde_json::from_str::<Credit>(s).ok())
        else {
            continue;
        };
        let (first_initial, second_initial) = initials(&name);
        let role = role.unwrap_or_default();
        let photo = photo.and_then(|path| {
            path.strip_prefix('/')
                .filter(|file| posters::validate_filename(file).is_some())
                .map(str::to_owned)
        });
        match kind.as_str() {
            "cast" => cast.push((name, role, photo, first_initial, second_initial)),
            "crew" => crew.push((name, role, photo, first_initial, second_initial)),
            _ => {}
        }
    }
    (cast, crew)
}

struct OverviewPerson {
    name: String,
    role: String,
    photo: Option<String>,
    first_initial: String,
    second_initial: Option<String>,
}

#[derive(Template)]
#[template(path = "overview-credits.html")]
struct OverviewCreditsTemplate {
    people: Vec<OverviewPerson>,
}

pub(super) fn overview_credits(props: &serde_json::Value) -> String {
    let (cast, crew) = parse_credits(props);
    if cast.is_empty() && crew.is_empty() {
        return String::new();
    }
    let cast_take = cast.len().min(4).max(6usize.saturating_sub(crew.len())).min(cast.len());
    let crew_take = 6usize.saturating_sub(cast_take).min(crew.len());
    let people = cast
        .into_iter()
        .take(cast_take)
        .chain(crew.into_iter().take(crew_take))
        .map(
            |(name, role, photo, first_initial, second_initial)| OverviewPerson {
                name,
                role,
                photo,
                first_initial,
                second_initial,
            },
        )
        .collect();
    OverviewCreditsTemplate { people }
        .render()
        .expect("render overview credits")
}

pub(super) fn credits(props: &serde_json::Value) -> String {
    struct Person {
        name: String,
        role: String,
        photo: Option<String>,
        first_initial: String,
        second_initial: Option<String>,
    }
    struct Group {
        label: &'static str,
        people: Vec<Person>,
    }
    #[derive(Template)]
    #[template(path = "credits.html")]
    struct Credits {
        groups: [Group; 2],
    }
    let (cast, crew) = parse_credits(props);
    let to_people = |rows: Vec<ParsedCredit>| {
        rows.into_iter()
            .map(|(name, role, photo, first_initial, second_initial)| Person {
                name,
                role,
                photo,
                first_initial,
                second_initial,
            })
            .collect()
    };
    let groups = [
        Group {
            label: "Cast",
            people: to_people(cast),
        },
        Group {
            label: "Crew",
            people: to_people(crew),
        },
    ];
    if groups.iter().all(|g| g.people.is_empty()) {
        return String::new();
    }
    Credits { groups }.render().expect("render credits")
}

#[test]
fn credits_escape_names_and_validate_images() {
    let html = credits(
        &serde_json::json!({"tmdb_credits":[r#"["cast","A & B","Hero","/actor.jpg"]"#,r#"["cast","Maya Lin","Clara",null]"#,r#"["cast","Cher","Self",null]"#,r#"["crew","Director","Film","/../bad.jpg"]"#]}),
    );
    assert!(html.contains("A &#38; B") && html.contains("/posters/actor.jpg"));
    assert!(html.contains(r#"<span class="person-monogram" aria-hidden="true"><i>M</i><i>L</i></span>"#));
    assert!(html.contains(r#"<span class="person-monogram" aria-hidden="true"><i>C</i></span>"#));
    assert!(html.contains("Crew") && !html.contains("bad.jpg"));
    assert!(html.contains("data-island=\"carousel\""));
    assert!(credits(&serde_json::json!({})).is_empty());
}

#[test]
fn metadata_renders_genre_pills() {
    let schema = MediaSchema {
        media_type: "movie".into(),
        display_name: "Movies".into(),
        fields: vec![
            FieldDef {
                name: "genres".into(),
                label: "Genres".into(),
                kind: "strings".into(),
                required: false,
                searchable: false,
                group: None,
                widget: None,
            },
            FieldDef {
                name: "release_date".into(),
                label: "Release Date".into(),
                kind: "date".into(),
                required: false,
                searchable: false,
                group: None,
                widget: None,
            },
        ],
        hierarchy: Vec::new(),
        ui: annatarr_core::plugin::presentation::Ui {
            icon: "film".into(),
            library: Default::default(),
            sections: vec![annatarr_core::plugin::presentation::Section {
                component: "metadata_panel".into(),
                fields: vec!["genres".into()],
                entity: None,
            }],
        },
        settings: Vec::new(),
        values: Default::default(),
        qualities: Vec::new(),
    };
    let arr_html = metadata(
        &schema,
        &serde_json::json!({"genres": ["Drama", "Mystery"], "release_date": "2025-10-17"}),
    );
    assert!(arr_html.contains(r#"<dd class="genre-pills">"#));
    assert!(arr_html.contains(r#"<span class="genre-pill">Drama</span>"#));
    assert!(arr_html.contains(r#"<span class="genre-pill">Mystery</span>"#));
    assert!(arr_html.contains("<dt>Release Date</dt><dd>2025-10-17</dd>"));
    let str_html = metadata(&schema, &serde_json::json!({"genres": "Drama · Thriller"}));
    assert!(str_html.contains(r#"<span class="genre-pill">Thriller</span>"#));
}

#[test]
fn overview_credits_caps_at_six_and_escapes() {
    let html = overview_credits(&serde_json::json!({
        "tmdb_credits": [
            r#"["cast","Maya Lin","Clara",null]"#,
            r#"["cast","Daniel Okafor","Thomas",null]"#,
            r#"["cast","Sofia Lind","Helena",null]"#,
            r#"["cast","Rafael Torres","Mateo",null]"#,
            r#"["cast","Extra Actor","Extra",null]"#,
            r#"["crew","Elena & Novak","Director","/dir.jpg"]"#,
            r#"["crew","Kenji Sato","Cinematography","/../bad.jpg"]"#,
            r#"["crew","Third Crew","Sound",null]"#
        ]
    }));
    assert!(html.contains(r##"<section class="overview-credits"><div class="section-head"><h2>Cast &amp; crew</h2><a href="#credits">All cast &amp; crew →</a></div>"##));
    assert_eq!(html.matches("<article>").count(), 6);
    assert!(html.contains(r#"<span class="person-monogram" aria-hidden="true"><i>M</i><i>L</i></span>"#));
    assert!(html.contains("Elena &#38; Novak"));
    assert!(html.contains("/posters/dir.jpg"));
    assert!(!html.contains("Extra Actor"));
    assert!(!html.contains("bad.jpg"));
    assert!(!html.contains("Third Crew"));
    assert!(overview_credits(&serde_json::json!({})).is_empty());
}

#[test]
fn trailer_validates_youtube_id_and_escapes_title() {
    let valid = trailer(
        &serde_json::json!({"youtube_trailer_id": "dQw4w9WgXcQ"}),
        "A & <B>",
    );
    assert!(valid.contains(r#"src="https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ""#));
    assert!(valid.contains(r#"title="A &#38; &#60;B&#62; trailer""#));

    let fallback = trailer(&serde_json::json!({"trailer_id": " _aBc-123456 "}), "Film");
    assert!(fallback.contains(r#"embed/_aBc-123456""#));

    let from_url = trailer(
        &serde_json::json!({"youtube_trailer": "https://www.youtube.com/watch?v=vKQi3bBA1y8"}),
        "The Matrix",
    );
    assert!(from_url.contains(r#"src="https://www.youtube-nocookie.com/embed/vKQi3bBA1y8""#));

    let from_short_url = trailer(
        &serde_json::json!({"youtube_trailer": "https://youtu.be/vKQi3bBA1y8?si=abc"}),
        "The Matrix",
    );
    assert!(from_short_url.contains(r#"src="https://www.youtube-nocookie.com/embed/vKQi3bBA1y8""#));

    for bad in [
        "",
        "short",
        "too-long-video-id",
        "../bad12345",
        "javascript:alert(1)",
        "dQw4w9WgXc!",
    ] {
        assert!(trailer(&serde_json::json!({"youtube_trailer_id": bad}), "Film").is_empty());
    }
    assert!(trailer(&serde_json::json!({}), "Film").is_empty());
}
