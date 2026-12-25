use super::*;
use chrono::{Datelike, Local, Months, NaiveDate};

#[derive(Deserialize)]
pub(super) struct CalendarQuery {
    month: Option<String>,
}

struct CalendarEvent {
    href: String,
    title: String,
    label: String,
    kind_class: &'static str,
}

fn kind_class(media_type: &str) -> &'static str {
    match media_type.to_ascii_lowercase().as_str() {
        "show" | "series" | "tv" => "cal-show",
        "movie" => "cal-movie",
        "music" | "album" | "artist" => "cal-music",
        _ => "",
    }
}

type Events = BTreeMap<NaiveDate, Vec<CalendarEvent>>;

struct CalendarNavLink {
    label: &'static str,
    class: &'static str,
    month: String,
}

struct CalendarDay<'a> {
    datetime: String,
    weekday: String,
    day: u32,
    is_today: bool,
    events: &'a [CalendarEvent],
}

#[derive(Template)]
#[template(path = "calendar.html")]
struct CalendarTemplate<'a> {
    month_label: String,
    nav_links: Vec<CalendarNavLink>,
    incomplete: bool,
    empty: bool,
    leading_blanks: u32,
    days: Vec<CalendarDay<'a>>,
}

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
                    error_page("Calendar", Some("Use YYYY-MM."), Some(("/calendar", "Return to Calendar"))),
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
                &error_page("Calendar", Some("Library unavailable."), None),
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
        let event_kind = kind_class(&item.media_type);
        for (date, labels) in dates.range(month..month + Months::new(1)) {
            for label in labels {
                events.entry(*date).or_default().push(CalendarEvent {
                    href: paths[&item.id].clone(),
                    title: item.title.clone(),
                    label: label.clone(),
                    kind_class: event_kind,
                });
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
    let nav_links = [
        ("Previous", "cal-prev", month - Months::new(1)),
        ("Today", "cal-today", today),
        ("Next", "cal-next", month + Months::new(1)),
    ]
    .into_iter()
    .filter(|(_, _, target)| (1..=9999).contains(&target.year()))
    .map(|(label, class, target)| CalendarNavLink {
        label,
        class,
        month: target.format("%Y-%m").to_string(),
    })
    .collect();
    let days = month
        .iter_days()
        .take_while(|d| d.month() == month.month())
        .map(|date| CalendarDay {
            datetime: date.to_string(),
            weekday: date.format("%a").to_string(),
            day: date.day(),
            is_today: date == today,
            events: events.get(&date).map(Vec::as_slice).unwrap_or_default(),
        })
        .collect();
    CalendarTemplate {
        month_label: month.format("%B %Y").to_string(),
        nav_links,
        incomplete,
        empty: events.is_empty(),
        leading_blanks: month.weekday().num_days_from_monday(),
        days,
    }
    .render()
    .expect("render calendar")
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

#[test]
fn media_type_event_classes() {
    let first = parse_date("2024-02-01").unwrap();
    let day = parse_date("2024-02-14").unwrap();
    let mut events = Events::new();
    events.insert(
        day,
        vec![
            CalendarEvent {
                href: "/library/shows/title/severance".into(),
                title: "Severance".into(),
                label: "Episode 1".into(),
                kind_class: kind_class("Show"),
            },
            CalendarEvent {
                href: "/library/movies/title/dune".into(),
                title: "Dune".into(),
                label: "Release Date".into(),
                kind_class: kind_class("movie"),
            },
            CalendarEvent {
                href: "/library/music/title/blue".into(),
                title: "Blue".into(),
                label: "Album".into(),
                kind_class: kind_class("ALBUM"),
            },
            CalendarEvent {
                href: "/library/books/title/other".into(),
                title: "Other".into(),
                label: "Release".into(),
                kind_class: kind_class("book"),
            },
        ],
    );
    let html = render(first, first, &events, false);
    assert!(html.contains(r#"<a class="cal-show" href="/library/shows/title/severance">"#));
    assert!(html.contains(r#"<a class="cal-movie" href="/library/movies/title/dune">"#));
    assert!(html.contains(r#"<a class="cal-music" href="/library/music/title/blue">"#));
    assert!(html.contains(r#"<a href="/library/books/title/other">"#));
}
