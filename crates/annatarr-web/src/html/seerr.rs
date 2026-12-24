//! Seerr inbox. Decisions use authenticated, CSRF-protected forms.
use super::*;
use annatarr_core::api::service::seerr::{Decision, Item, Reply, Request};

#[derive(Deserialize, Default)]
pub(super) struct Inbox {
    #[serde(default)]
    page: u32,
}

fn card(item: &Item, csrf: &str, page: u32, libraries: &[LoadedPlugin]) -> String {
    let id = item.id;
    let title = escape_html(&item.title);
    let user = escape_html(&item.requester);
    let kind = if item.tv { "TV" } else { "Movie" };
    let resolution = if item.uhd { " · 4K" } else { "" };
    let seasons = if item.seasons.is_empty() {
        String::new()
    } else {
        format!(
            " · Seasons {}",
            item.seasons
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut html = format!(
        r#"<article class="card request"><div><small>#{id} · {kind}{resolution}{seasons}</small><h2>{title}</h2><p>Requested by {user}</p></div><div class="actions">"#
    );
    for (action, label, style, notice) in [
        (
            "approve",
            "Approve",
            "",
            "Seerr may start a download immediately, even when Annatarr is in dry run.",
        ),
        (
            "decline",
            "Deny",
            "secondary",
            "Seerr will mark this request as declined.",
        ),
    ] {
        let mut destination = String::new();
        if action == "approve" {
            let kind = if item.tv { "show" } else { "movie" };
            let choices = libraries
                .iter()
                .filter(|p| p.schema.media_type == kind)
                .map(|p| {
                    format!(
                        r#"<option value="{}">{}</option>"#,
                        escape_html(&p.name),
                        escape_html(&p.schema.display_name)
                    )
                })
                .collect::<String>();
            if !choices.is_empty() {
                destination = format!(
                    r#"<input type="hidden" name="title" value="{title}"><label>After approval<select name="library"><option value="">Seerr only</option>{choices}</select><small>Select a library to review and add this title locally.</small></label>"#
                );
            }
        }
        let _ = write!(
            html,
            r#"<button class="{style}" commandfor="{action}-{id}" command="show-modal">{label}</button>
        <dialog id="{action}-{id}" aria-labelledby="heading-{action}-{id}">
        <div class="card"><h2 id="heading-{action}-{id}">{label} {title}?</h2><p>#{id} · {user}{resolution}{seasons}</p><p>{notice}</p></div>
        <form class="dialog-buttons" method="post" action="/requests/{id}/{action}?page={page}">
        <input type="hidden" name="_csrf" value="{}">{destination}
        <button type="button" class="secondary" commandfor="{action}-{id}" command="close">Cancel</button>
        <button type="submit">{label} request</button></form></dialog>"#,
            escape_html(csrf)
        );
    }
    html.push_str("</div></article>");
    html
}

async fn render(state: &WebState, sess: &SessionEntry, reply: Reply, page: u32) -> Response {
    let mut body = String::from(
        r#"<div class="section-head"><h1>Seerr requests</h1><a href="/requests">Refresh</a></div>"#,
    );
    let (status, message) = match reply {
        Reply::Pending { items, more } => {
            if items.is_empty() {
                body.push_str("<p>No pending requests on this page.</p>");
            }
            let libraries = catalog::schemas(state).await.unwrap_or_default();
            for item in items {
                body.push_str(&card(&item, &sess.csrf_token, page, &libraries));
            }
            if page > 0 {
                let _ = write!(
                    body,
                    r#"<a href="/requests?page={}">Previous</a> "#,
                    page - 1
                );
            }
            if more && page < u32::MAX {
                let _ = write!(
                    body,
                    r#"<a href="/requests?page={}">Next page</a>"#,
                    page + 1
                );
            }
            (StatusCode::OK, "")
        }
        Reply::Disabled => (
            StatusCode::NOT_FOUND,
            "Seerr is not configured on the daemon.",
        ),
        Reply::Unauthorized => (
            StatusCode::BAD_GATEWAY,
            "Seerr denied access. Check the API key and request permissions.",
        ),
        Reply::Conflict => (
            StatusCode::CONFLICT,
            "Seerr rejected this decision. Refresh to check whether the request is still pending.",
        ),
        _ => (
            StatusCode::BAD_GATEWAY,
            "Unable to confirm the result with Seerr. Refresh before retrying.",
        ),
    };
    if !message.is_empty() {
        let _ = write!(body, "<p role=\"alert\">{message}</p>");
    }
    security_headers_html(status, render_layout(state, sess, "Requests", &body).await)
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(inbox): Query<Inbox>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let reply = state
        .api
        .seerr(&Request::Pending { page: inbox.page })
        .await
        .unwrap_or(Reply::Unavailable);
    render(&state, &sess, reply, inbox.page).await
}

pub(super) async fn decide(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((id, decision)): Path<(u64, Decision)>,
    Query(inbox): Query<Inbox>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let destination = form_value(&fields, "library")
        .filter(|s| !s.is_empty() && matches!(decision, Decision::Approve));
    if let Some(slug) = &destination
        && !catalog::schemas(&state)
            .await
            .is_ok_and(|libs| libs.iter().any(|p| p.name == *slug))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let reply = state
        .api
        .seerr(&Request::Decide { id, decision })
        .await
        .unwrap_or(Reply::Unavailable);
    if matches!(reply, Reply::Updated) {
        if let Some(slug) = destination {
            let title = form_value(&fields, "title").unwrap_or_default();
            let title =
                percent_encoding::utf8_percent_encode(&title, percent_encoding::NON_ALPHANUMERIC);
            return Redirect::to(&format!("/library/{slug}/add?title={title}")).into_response();
        }
        return Redirect::to(&format!("/requests?page={}", inbox.page)).into_response();
    }
    render(&state, &sess, reply, inbox.page).await
}
