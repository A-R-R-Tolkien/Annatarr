use super::*;
use chrono::{Datelike, Local, Months, NaiveDate};

#[derive(Deserialize)]
pub(super) struct CalendarQuery {
    month: Option<String>,
}

type Events = BTreeMap<NaiveDate, Vec<String>>;

fn parse_date(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.get(..10)?, "%Y-%m-%d").ok()
}

pub(super) async fn page(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<CalendarQuery>,
) -> Response {
    let Some((_, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    let today = Local::now().date_naive();
    let month = match query.month {
        None => today.with_day(1).unwrap(),
        Some(value) => match NaiveDate::parse_from_str(&format!("{value}-01"), "%Y-%m-%d") {
            Ok(date) if value.len() == 7 && date.year() > 0 => date,
            _ => {
                return security_headers_html(
                    StatusCode::BAD_REQUEST,
                    r#"<p>Use YYYY-MM. <a href="/calendar">Return to Calendar</a></p>"#.into(),
                );
            }
        },
    };
    let (Ok(items), Ok(mut plugins), summary) = tokio::join!(
        state.api.list_media(None),
        state.api.schemas(),
        state.api.summary()
    ) else {
        return security_headers_html(
            StatusCode::BAD_GATEWAY,
            render_layout(
                &state,
                &sess,
                "Calendar",
                "<h1>Calendar</h1><p>Library unavailable.</p>",
            )
            .await,
        );
    };
    plugins.sort_by_key(|p| p.schema.display_name.to_lowercase());
    let paths = detail_paths(&items);
    let mut events = Events::new();
    let mut incomplete = false;
    for item in items.iter().filter(|i| i.monitored != 0) {
        let Some(plugin) = plugins.iter().find(|p| p.name == item.plugin_name) else {
            continue;
        };
        let mut dates = BTreeMap::<NaiveDate, Vec<String>>::new();
        if !plugin.schema.hierarchy.is_empty() {
            match state.api.entities(item.id).await {
                Ok(nodes) => {
                    for node in nodes {
                        if let Some(date) = node.air_date.as_deref().and_then(parse_date) {
                            let entries = dates.entry(date).or_default();
                            if node.effective {
                                let mut label = format!("{} {}", node.kind, node.value);
                                if let Some(title) = node.title {
                                    let _ = write!(label, " · {title}");
                                }
                                entries.push(label);
                            }
                        }
                    }
                }
                Err(_) => incomplete = true,
            }
        }
        let props =
            serde_json::from_str::<serde_json::Value>(&item.properties_json).unwrap_or_default();
        for field in plugin.schema.fields.iter().filter(|f| f.kind == "date") {
            if let Some(date) = props[&field.name].as_str().and_then(parse_date) {
                // A dated episode already represents its series premiere.
                dates
                    .entry(date)
                    .or_insert_with(|| vec![field.label.clone()]);
            }
        }
        for (date, labels) in dates.range(month..month + Months::new(1)) {
            for label in labels {
                events.entry(*date).or_default().push(format!(
                    r#"<a href="{}"><strong>{}</strong><small>{}</small></a>"#,
                    escape_html(&paths[&item.id]),
                    escape_html(&item.title),
                    escape_html(label)
                ));
            }
        }
    }
    let body = render(month, today, &events, incomplete);
    security_headers_html(
        StatusCode::OK,
        dashboard::shell(&sess, "Calendar", &body, &plugins, summary.ok().as_ref()),
    )
}

fn render(month: NaiveDate, today: NaiveDate, events: &Events, incomplete: bool) -> String {
    let mut body = format!(
        r#"<h1>Calendar</h1><div class="section-head calendar-head"><h2>{}</h2><div class="actions">"#,
        month.format("%B %Y")
    );
    for (label, target) in [
        ("Previous", month - Months::new(1)),
        ("Today", today),
        ("Next", month + Months::new(1)),
    ] {
        if (1..=9999).contains(&target.year()) {
            let _ = write!(
                body,
                r#"<a class="add-link" href="/calendar?month={}">{label}</a>"#,
                target.format("%Y-%m")
            );
        }
    }
    body.push_str("</div></div>");
    if incomplete {
        body.push_str("<p>Some library dates could not be loaded.</p>");
    }
    if events.is_empty() {
        body.push_str("<p>No dates for monitored titles this month.</p>");
    }
    body.push_str(r#"<div class="calendar">"#);
    for day in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] {
        let _ = write!(body, "<strong>{day}</strong>");
    }
    for _ in 0..month.weekday().num_days_from_monday() {
        body.push_str("<i></i>");
    }
    for date in month.iter_days().take_while(|d| d.month() == month.month()) {
        let current = if date == today {
            r#" aria-current="date""#
        } else {
            ""
        };
        let _ = write!(
            body,
            r#"<div{current}><time datetime="{date}"><span>{} </span>{}</time>"#,
            date.format("%a"),
            date.day()
        );
        if let Some(entries) = events.get(&date) {
            for entry in entries {
                body.push_str(entry);
            }
        }
        body.push_str("</div>");
    }
    body.push_str("</div>");
    body
}

#[test]
fn leap_month() {
    let first = parse_date("2024-02-01").unwrap();
    let today = parse_date("2024-02-29T20:00:00Z").unwrap();
    let html = render(first, today, &Events::new(), false);
    assert_eq!(html.matches("<time ").count(), 29);
    assert!(html.contains(r#"aria-current="date"><time datetime="2024-02-29""#));
    assert!(html.contains("month=2024-01"));
    assert!(html.contains("month=2024-03"));
}
