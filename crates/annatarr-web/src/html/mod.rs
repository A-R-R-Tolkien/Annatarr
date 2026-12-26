//! HTML pages, routes, shared layout, and static assets for `annatarr-web`.

mod api_keys;
mod calendar;
mod catalog;
mod collections;
mod connections;
mod dashboard;
mod discover;
mod library;
pub(crate) mod matching;
mod metadata;
mod presentation;
#[cfg(feature = "search")]
pub(crate) mod search;
mod seerr;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use annatarr_core::api::service::{
    CreateLibraryRequest, CreateMediaRequest, LibrarySummary, UpdateMediaRequest,
};
use annatarr_core::db::MediaItemRow;
use annatarr_core::entities::Entity;
use annatarr_core::library_scan::DiscoveredFileView;
use annatarr_core::plugin::{FieldDef, LoadedPlugin, MediaSchema, QualityDef};
use anyhow::Result;
use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use super::*;
use library::*;

pub(crate) fn routes() -> Router<WebState> {
    let router = Router::new();
    #[cfg(feature = "search")]
    let router = router.merge(search::routes());
    router
        .route("/static/plugin-updates.js", get(async || javascript(include_str!("plugin-updates.js"))))
        .route(
            "/static/movie-add-modal.js",
            get(async || javascript(include_str!("movie-add-modal.js"))),
        )
        .route("/static/history.js", get(async || javascript(include_str!("history.js"))))
        .route(
            "/static/loader.js",
            get(async || javascript(include_str!("../../frontend/dist/loader.js"))),
        )
        .route(
            "/static/carousel.js",
            get(async || javascript(include_str!("../../frontend/dist/carousel.js"))),
        )
        .route("/static/style.css", get(serve_css))
        .route("/static/annatarr.png", get(serve_logo))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout_submit))
        .route("/", get(dashboard::page))
        .route("/requests", get(seerr::page))
        .route("/requests/{id}/{decision}", post(seerr::decide))
        .route("/system/status", get(dashboard::status))
        .route("/static/demo.png", get(dashboard::posters))
        .route("/feeds/poll", post(poll_feeds_action))
        .route("/movies/match", post(matching::action))
        .route("/{plugin}/{title}", get(media_edit_page))
        .route("/libraries/manage", post(catalog::manage))
        .route("/library/{plugin}/title/{title}", get(media_edit_page))
        .route("/library/{plugin}", get(library_page))
        .route("/library/{plugin}/collections", get(collections::page))
        .route(
            "/library/{plugin}/collections/create",
            post(collections::create_action),
        )
        .route(
            "/library/{plugin}/collections/add-movie",
            post(collections::add_movie_action),
        )
        .route(
            "/library/{plugin}/collections/add-missing",
            post(collections::add_missing_action),
        )
        .route(
            "/library/{plugin}/collections/{id}/delete",
            post(collections::delete_action),
        )
        .route(
            "/library/{plugin}/collections/{id}/items/add",
            post(collections::add_item_action),
        )
        .route(
            "/library/{plugin}/collections/{id}/items/{media_id}/remove",
            post(collections::remove_item_action),
        )
        .route(
            "/library/{plugin}/add",
            get(media_add_page).post(media_create_action),
        )
        .route(
            "/library/{plugin}/discovered/{file_id}/add",
            post(discovered_file_add_action),
        )
        .route(
            "/library/{plugin}/{id}/edit",
            get(legacy_detail).post(media_edit_action),
        )
        .route(
            "/library/{plugin}/{id}/entities/{child}",
            post(entity_action),
        )
        .route("/library/{plugin}/{id}/delete", post(media_delete_action))
        .route("/library/{plugin}/{id}/enrich", post(media_enrich_action))
        .route("/library/{plugin}/{id}/monitor", post(media_monitor_action))
        .route("/candidates", get(candidates_page))
        .route("/candidates/{id}/approve", post(candidate_approve_action))
        .route("/candidates/{id}/reject", post(candidate_reject_action))
        .route("/grabs", get(grabs_page))
        .route("/discover", get(discover::page))
        .route("/find", get(library::find_page))
        .route("/calendar", get(calendar::page))
        .route("/missing", get(missing_page))
        .route("/queue", get(queue_page))
        .route("/file-events", get(file_events_page))
        .route("/metadata", get(metadata::page).post(metadata::save))
        .route("/settings/api-keys/create", post(api_keys::create_action))
        .route(
            "/settings/api-keys/{id}/revoke",
            post(api_keys::revoke_action),
        )
        .route(
            "/settings/api-keys/{id}/delete",
            post(api_keys::delete_action),
        )
        .route("/settings/data/purge", post(presentation::purge_action))
        .route(
            "/settings/general",
            post(presentation::general_settings_action),
        )
        .route(
            "/settings/plugins/check-updates",
            post(presentation::check_plugin_updates_action),
        )
        .route(
            "/settings/plugins/update-all",
            post(presentation::update_all_plugins_action),
        )
        .route(
            "/settings/plugins/{plugin}/update",
            post(presentation::update_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/install",
            post(presentation::install_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/disable",
            post(presentation::disable_plugin_action),
        )
        .route(
            "/settings/plugins/{plugin}/reload",
            post(presentation::reload_plugin_action),
        )
        .route("/settings", get(presentation::settings_page))
        .route("/settings/{plugin}", post(presentation::settings_action))
        .route("/libraries", get(libraries_page))
        .route("/libraries/add", post(library_create_action))
        .route("/libraries/{id}/scan", post(library_scan_action))
        .route("/libraries/{id}/import", post(library_import_action))
        .route("/libraries/{id}/delete", post(library_delete_action))
        .route("/indexers", get(connections::page).post(connections::save))
        .route(
            "/download-clients",
            get(connections::page).post(connections::save),
        )
        .route("/indexers/reload", post(indexers_reload_action))
}

/// Escapes all HTML-significant characters so plugin/feed text can never inject markup or scripts.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

#[derive(Template)]
#[template(path = "error-message.html")]
struct ErrorMessageTemplate<'a> {
    card_tag: Option<&'a str>,
    heading: &'a str,
    message: Option<&'a str>,
    is_error: bool,
    back: Option<(&'a str, &'a str)>,
}

pub(super) fn error_page(
    heading: &str,
    message: Option<&str>,
    back: Option<(&str, &str)>,
) -> String {
    ErrorMessageTemplate {
        card_tag: None,
        heading,
        message,
        is_error: false,
        back,
    }
    .render()
    .expect("render error message")
}

pub(super) fn card_error(
    card_tag: &str,
    heading: &str,
    message: Option<&str>,
    is_error: bool,
    back: Option<(&str, &str)>,
) -> String {
    ErrorMessageTemplate {
        card_tag: Some(card_tag),
        heading,
        message,
        is_error,
        back,
    }
    .render()
    .expect("render card error")
}

pub(super) fn inline_error(message: &str) -> String {
    #[derive(Template)]
    #[template(path = "inline-error.html")]
    struct InlineError<'a> {
        message: &'a str,
    }
    InlineError { message }
        .render()
        .expect("render inline error")
}

fn security_headers_html(status: StatusCode, body: String) -> Response {
    let mut resp = (status, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    h.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    h.insert("Referrer-Policy", HeaderValue::from_static("no-referrer"));
    resp
}

fn javascript(source: &'static str) -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "private, no-cache"),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        source,
    )
}

async fn serve_logo() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "private, max-age=86400"),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        include_bytes!("annatarr.png").as_slice(),
    )
}

async fn serve_css() -> Response {
    let css = include_str!("style.css");
    let mut resp = (StatusCode::OK, css).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/css; charset=utf-8"),
    );
    h.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    h.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[derive(Debug, Deserialize)]
struct LoginQuery {
    error: Option<String>,
}

async fn login_page(Query(q): Query<LoginQuery>) -> Response {
    #[derive(Template)]
    #[template(path = "login.html")]
    struct Login {
        error: bool,
        logo: String,
    }
    let html = Login {
        error: q.error.is_some(),
        logo: dashboard::icon("film"),
    }
    .render()
    .expect("render login");
    security_headers_html(StatusCode::OK, html)
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

async fn login_submit(State(state): State<WebState>, Form(form): Form<LoginForm>) -> Response {
    let u_ok = ct_eq(&form.username, &state.auth.username);
    let p_ok = ct_eq(&form.password, &state.auth.password);
    if !(u_ok && p_ok) {
        #[derive(Template)]
        #[template(path = "login-error.html")]
        struct LoginError;
        return security_headers_html(
            StatusCode::UNAUTHORIZED,
            LoginError.render().expect("render login error"),
        );
    }

    let (sid, _csrf) = state.create_session(&form.username);
    let secure_attr = if state.auth.cookie_secure {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/{secure_attr}");
    let mut resp = Redirect::to("/").into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(STRICT_CSP),
    );
    resp
}

async fn logout_submit(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((sid, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return security_headers_html(
            StatusCode::FORBIDDEN,
            error_page("403 Invalid CSRF token", None, None),
        );
    }
    state.destroy_session(&sid);
    let clear = format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    let mut resp = Redirect::to("/login").into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp
}

async fn render_layout(
    state: &WebState,
    sess: &SessionEntry,
    title: &str,
    body_html: &str,
) -> String {
    let (plugins, summary) = tokio::join!(state.api.schemas(), state.api.summary());
    let mut plugins = plugins.unwrap_or_default();
    plugins.sort_by_key(|p| p.schema.display_name.to_lowercase());
    dashboard::shell(sess, title, body_html, &plugins, summary.ok().as_ref())
}
