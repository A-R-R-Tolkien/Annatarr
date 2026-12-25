//! Movie lookups are read-only until the session's preview is confirmed.
use super::*;
use annatarr_core::movies::{Candidate, MovieRequest, evaluate_duration_match};
use anyhow::{Context, ensure};
use serde_json::Value;

#[derive(Clone)]
pub(crate) struct Pending {
    token: String,
    plugin: String,
    file: Option<i64>,
    target: Option<MediaItemRow>,
    hit: Option<Candidate>,
    properties: Value,
}

pub(super) async fn video_seconds(state: &WebState, file: i64) -> Option<i64> {
    state
        .api
        .movie_match(&MovieRequest::Duration { file })
        .await
        .ok()?
        .as_i64()
}

pub(super) fn length(seconds: i64) -> String {
    format!(
        "{}h {:02}m {:02}s",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

enum DurationView<'a> {
    Both {
        local: String,
        runtime: String,
        delta: String,
        confidence: &'a str,
        score: u8,
        reason: &'a str,
    },
    RuntimeOnly(String),
    LocalOnly(String),
    Unavailable,
}

#[derive(Template)]
#[template(path = "movie-duration.html")]
struct MovieDurationTemplate<'a> {
    kind: DurationView<'a>,
}

fn comparison(local: Option<i64>, runtime: Option<i64>) -> String {
    let local = local.filter(|v| *v > 0);
    let provider = runtime.filter(|v| (1..=100000).contains(v)).map(|v| v * 60);
    let kind = match (evaluate_duration_match(local, runtime), local, provider) {
        (Some(m), Some(a), Some(b)) => DurationView::Both {
            local: length(a),
            runtime: length(b),
            delta: length(m.delta_seconds.abs()),
            confidence: m.confidence.label(),
            score: m.score,
            reason: m.reason,
        },
        (None, None, Some(b)) => DurationView::RuntimeOnly(length(b)),
        (None, Some(a), None) => DurationView::LocalOnly(length(a)),
        _ => DurationView::Unavailable,
    };
    MovieDurationTemplate { kind }
        .render()
        .expect("render movie duration")
}

#[derive(Template)]
#[template(path = "movie-search-form.html")]
struct MovieSearchFormTemplate<'a> {
    csrf: &'a str,
    plugin: &'a str,
    file: Option<i64>,
    media: Option<i64>,
    title: &'a str,
}

pub(super) fn form(
    plugin: &str,
    csrf: &str,
    title: &str,
    file: Option<i64>,
    media: Option<i64>,
) -> String {
    let title = title
        .strip_suffix(')')
        .and_then(|t| t.rsplit_once(" ("))
        .filter(|(_, year)| year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit()))
        .map_or(title, |(base, _)| base);
    MovieSearchFormTemplate {
        csrf,
        plugin,
        file,
        media,
        title,
    }
    .render()
    .expect("render movie search form")
}

struct MatchOption {
    value: String,
    label: String,
}

struct MatchPreview<'a> {
    label: String,
    poster_html: Option<String>,
    existing_title: Option<String>,
    overview: Option<String>,
    runtime_only_minutes: Option<i64>,
    comparisons: Vec<String>,
    action_label: &'a str,
    token: String,
}

enum MatchMode<'a> {
    Preview(MatchPreview<'a>),
    Search {
        error: Option<String>,
        options: Vec<MatchOption>,
        query: &'a str,
    },
}

#[derive(Template)]
#[template(path = "movie-match.html")]
struct MovieMatchTemplate<'a> {
    updating_title: Option<&'a str>,
    files: Vec<(String, String)>,
    search_form: String,
    mode: MatchMode<'a>,
    csrf: &'a str,
    plugin: &'a str,
    file: Option<i64>,
    media: Option<i64>,
    cancel_href: String,
}

struct ConfirmOptions {
    library: Option<String>,
    monitored: Option<bool>,
    quality_cutoff: Option<String>,
    search_missing: bool,
}

struct ModalLibraryOption {
    slug: String,
    folder: String,
    option_label: String,
    selected: bool,
}

struct ModalQualityOption {
    label: String,
    selected: bool,
}

struct AddMovieOptions {
    libraries: Vec<ModalLibraryOption>,
    selected_folder: Option<String>,
    subfolder_name: String,
    monitored: bool,
    any_quality_selected: bool,
    qualities: Vec<ModalQualityOption>,
}

#[derive(Template)]
#[template(path = "movie-add-modal.html")]
struct MovieAddModalTemplate<'a> {
    title: String,
    year: Option<i64>,
    poster_html: Option<String>,
    overview: Option<String>,
    runtime_minutes: Option<i64>,
    release_date: Option<String>,
    tmdb_id: Option<u64>,
    existing_title: Option<String>,
    add_options: Option<AddMovieOptions>,
    action_label: &'a str,
    submit_label: &'a str,
    csrf: &'a str,
    token: String,
}

fn modal_error(message: &str) -> String {
    format!(
        r#"<div class="movie-add-modal-content"><div class="dialog-bar"><h2 id="movie-add-title">Could not load movie</h2><button type="button" class="dialog-close" aria-label="Close">×</button></div><div class="dialog-body"><p>{}</p></div><div class="dialog-buttons movie-add-footer"><button type="button" class="secondary dialog-close">Close</button></div></div>"#,
        escape_html(message)
    )
}

async fn build_add_options(
    state: &WebState,
    plugin: &str,
    hit: Option<&Candidate>,
) -> Result<AddMovieOptions> {
    let (schemas_res, summary_res, libs_res) = tokio::join!(
        state.api.schemas(),
        state.api.summary(),
        state.api.list_libraries()
    );
    let raw_schemas = schemas_res?;
    let summary = summary_res?;
    let libs = libs_res.unwrap_or_default();
    let catalogs = catalog::project(&raw_schemas, Some(&summary));

    let libraries: Vec<ModalLibraryOption> = catalogs
        .iter()
        .filter(|c| c.schema.media_type == "movie")
        .map(|c| {
            let folder = libs
                .iter()
                .find(|l| l.library_slug == c.name)
                .map(|l| l.path.clone())
                .unwrap_or_default();
            let option_label = if folder.is_empty() {
                c.schema.display_name.clone()
            } else {
                format!("{} — {}", c.schema.display_name, folder)
            };
            ModalLibraryOption {
                slug: c.name.clone(),
                folder,
                option_label,
                selected: c.name == plugin,
            }
        })
        .collect();
    let selected_folder = libraries
        .iter()
        .find(|l| l.selected)
        .filter(|l| !l.folder.is_empty())
        .map(|l| l.folder.clone());

    let catalog_entry = summary.catalogs.iter().find(|c| c.slug == plugin);
    let monitored = catalog_entry.map(|c| c.monitored).unwrap_or(true);
    let default_quality = catalog_entry
        .map(|c| c.quality.as_str())
        .unwrap_or_default();

    let mut ranked_qualities: Vec<QualityDef> = catalogs
        .iter()
        .find(|c| c.name == plugin)
        .map(|c| c.schema.qualities.clone())
        .unwrap_or_default();
    ranked_qualities.sort_by_key(|q| q.rank);
    let qualities = ranked_qualities
        .into_iter()
        .map(|q| ModalQualityOption {
            selected: q.label == default_quality,
            label: q.label,
        })
        .collect();

    let subfolder_name = hit
        .map(|h| format!("{} ({})", h.title, h.year))
        .unwrap_or_default();

    Ok(AddMovieOptions {
        libraries,
        selected_folder,
        subfolder_name,
        monitored,
        any_quality_selected: default_quality.is_empty(),
        qualities,
    })
}

pub(super) async fn action(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Response {
    let is_modal = headers.get("x-movie-modal").and_then(|v| v.to_str().ok()) == Some("1");
    let Some((sid, sess)) = state.validate_session(&headers) else {
        return Redirect::to("/login").into_response();
    };
    if !verify_csrf(&fields, &sess.csrf_token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match review(&state, &sid, &sess, &fields, is_modal).await {
        Ok(response) => response,
        Err(err) => {
            let msg = err.to_string();
            if is_modal {
                return security_headers_html(StatusCode::BAD_REQUEST, modal_error(&msg));
            }
            let html = card_error(
                "section",
                "Could not match movie",
                Some(&msg),
                false,
                Some(("/libraries", "Libraries")),
            );
            security_headers_html(
                StatusCode::BAD_REQUEST,
                render_layout(&state, &sess, "Movie match", &html).await,
            )
        }
    }
}

async fn review(
    state: &WebState,
    sid: &str,
    sess: &SessionEntry,
    fields: &[(String, String)],
    is_modal: bool,
) -> Result<Response> {
    let get = |key| form_value(fields, key);
    if let Some(token) = get("confirm") {
        let pending = state
            .sessions
            .write()
            .ok()
            .and_then(|mut sessions| {
                let session = sessions.get_mut(sid)?;
                let index = session.pending.iter().position(|p| p.token == token)?;
                Some(session.pending.remove(index))
            })
            .context("Preview expired. Search again.")?;
        let opts = ConfirmOptions {
            library: get("library").filter(|s| !s.is_empty()),
            monitored: get("monitored").and_then(|v| match v.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            }),
            quality_cutoff: get("quality_cutoff"),
            search_missing: get("search_missing").as_deref() == Some("true"),
        };
        return apply(state, pending, opts).await;
    }
    let plugin = get("plugin").context("Missing plugin")?;
    let file = get("file").map(|v| v.parse::<i64>()).transpose()?;
    let media = get("media").map(|v| v.parse::<i64>()).transpose()?;
    ensure!(
        catalog::schemas(state)
            .await?
            .iter()
            .any(|p| p.name == plugin && p.schema.media_type == "movie"),
        "Unknown movie plugin"
    );
    let mut items = state.api.list_media(Some(&plugin)).await?;
    items.retain(|m| m.library_slug == plugin && m.media_type == "movie");
    let item = media
        .map(|id| {
            items
                .iter()
                .find(|m| m.id == id)
                .cloned()
                .context("Unknown movie")
        })
        .transpose()?;
    let mut durations = Vec::new();
    let mut files = Vec::new();
    let updating_title = item.as_ref().map(|m| m.title.clone());
    if file.is_some() || media.is_some() {
        for f in state.api.list_discovered_files(Some(&plugin)).await? {
            if f.library_slug != plugin
                || !match file {
                    Some(id) => f.file_id == id && f.linked_media_ids.is_empty() && media.is_none(),
                    None => media.is_some_and(|id| f.linked_media_ids.contains(&id)),
                }
            {
                continue;
            }
            let seconds = video_seconds(state, f.file_id).await;
            files.push((
                f.file_path,
                seconds
                    .map(length)
                    .unwrap_or_else(|| "Length unavailable".into()),
            ));
            durations.push(seconds);
        }
        ensure!(
            file.is_none() || !durations.is_empty(),
            "This file is no longer available for matching"
        );
    }
    let query = get("query").unwrap_or_default();
    let csrf = &sess.csrf_token;
    let search_form = form(&plugin, csrf, &query, file, media);
    let mode = if let Some(choice) = get("choice") {
        let mut pending = Pending {
            token: random_hex(24),
            plugin: plugin.clone(),
            file,
            target: item,
            hit: None,
            properties: Value::Null,
        };
        let label;
        if let Some(id) = choice.strip_prefix("local-") {
            ensure!(file.is_some(), "Choose a file first");
            let id = id.parse::<i64>()?;
            let local = items
                .into_iter()
                .find(|m| m.id == id)
                .context("Movie unavailable")?;
            pending.properties = serde_json::from_str(&local.properties_json)?;
            label = format!("{} · Library #{}", local.title, id);
            pending.target = Some(local);
        } else {
            let hit: Candidate = serde_json::from_str(&choice)?;
            ensure!(
                hit.id > 0
                    && (1000..=9999).contains(&hit.year)
                    && !hit.title.trim().is_empty()
                    && hit.title.len() <= 512,
                "Invalid movie"
            );
            pending.properties = state
                .api
                .movie_match(&MovieRequest::Preview {
                    plugin: plugin.clone(),
                    id: hit.id,
                })
                .await?;
            label = format!("{} ({}) · TMDB #{}", hit.title, hit.year, hit.id);
            if media.is_none() {
                let same = items.iter().find(|m| {
                    let p: Value = serde_json::from_str(&m.properties_json).unwrap_or_default();
                    p["tmdb_id"] == hit.id.to_string()
                        || (p["year"] == hit.year
                            && (m.title.eq_ignore_ascii_case(&hit.title)
                                || m.title.eq_ignore_ascii_case(&format!(
                                    "{} ({})",
                                    hit.title, hit.year
                                ))))
                });
                if let Some(existing) = same {
                    let p: Value = serde_json::from_str(&existing.properties_json)?;
                    ensure!(
                        p["tmdb_id"]
                            .as_str()
                            .is_none_or(|v| v.is_empty() || v == hit.id.to_string()),
                        "This title and year already have a different TMDB match. Review the existing movie first."
                    );
                    pending.target = Some(existing.clone());
                }
            }
            pending.hit = Some(hit);
        }
        let poster_html = dashboard::poster_image(&pending.properties.to_string());
        let existing_title = pending.target.as_ref().map(|t| t.title.clone());
        let overview = pending.properties["overview"].as_str().map(str::to_owned);
        let runtime = pending.properties["runtime"].as_i64();
        let runtime_only_minutes = if durations.is_empty() { runtime } else { None };
        let comparisons = durations
            .into_iter()
            .map(|seconds| comparison(seconds, runtime))
            .collect();
        let action_label = match (
            pending.hit.is_some(),
            pending.target.is_some(),
            file.is_some(),
        ) {
            (false, _, _) => "Link file to this library movie",
            (true, true, true) => "Update metadata and link file",
            (true, true, false) => "Update movie metadata",
            (true, false, true) => "Add movie and link file",
            _ => "Add movie to library",
        };
        let token = pending.token.clone();
        let is_new_movie = pending.target.is_none();
        let modal_data = if is_modal {
            let (title, year, tmdb_id) = if let Some(ref h) = pending.hit {
                (h.title.clone(), Some(h.year), Some(h.id))
            } else if let Some(ref t) = pending.target {
                let y = pending.properties["year"].as_i64();
                let tid = pending.properties["tmdb_id"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .or_else(|| pending.properties["tmdb_id"].as_u64());
                (t.title.clone(), y, tid)
            } else {
                (label.clone(), None, None)
            };
            let release_date = pending.properties["release_date"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let runtime_minutes = runtime.filter(|r| *r > 0);
            let add_options = if is_new_movie {
                Some(build_add_options(state, &plugin, pending.hit.as_ref()).await?)
            } else {
                None
            };
            Some((title, year, tmdb_id, release_date, runtime_minutes, add_options))
        } else {
            None
        };
        let mut sessions = state
            .sessions
            .write()
            .map_err(|_| anyhow::anyhow!("Session unavailable"))?;
        let session = sessions.get_mut(sid).context("Session expired")?;
        if session.pending.len() >= 8 {
            session.pending.remove(0);
        }
        session.pending.push(pending);
        if let Some((title, year, tmdb_id, release_date, runtime_minutes, add_options)) =
            modal_data
        {
            let submit_label = if is_new_movie {
                "Add Movie"
            } else {
                "Confirm match"
            };
            let html = MovieAddModalTemplate {
                title,
                year,
                poster_html,
                overview,
                runtime_minutes,
                release_date,
                tmdb_id,
                existing_title,
                add_options,
                action_label,
                submit_label,
                csrf,
                token,
            }
            .render()
            .expect("render movie add modal");
            return Ok(security_headers_html(StatusCode::OK, html));
        }
        MatchMode::Preview(MatchPreview {
            label,
            poster_html,
            existing_title,
            overview,
            runtime_only_minutes,
            comparisons,
            action_label,
            token,
        })
    } else {
        let mut options = Vec::new();
        let needle = query.trim().to_lowercase();
        if file.is_some() {
            for m in items
                .iter()
                .filter(|m| m.title.to_lowercase().contains(&needle))
            {
                let props: Value = serde_json::from_str(&m.properties_json)?;
                options.push(MatchOption {
                    value: format!("local-{}", m.id),
                    label: format!(
                        "Library · {} · {}",
                        m.title,
                        props["year"].as_i64().unwrap_or_default()
                    ),
                });
            }
        }
        let error = match state
            .api
            .movie_match(&MovieRequest::Search {
                plugin: plugin.clone(),
                title: query.clone(),
            })
            .await
        {
            Ok(value) => {
                for hit in serde_json::from_value::<Vec<Candidate>>(value)? {
                    options.push(MatchOption {
                        value: serde_json::to_string(&hit)?,
                        label: format!("{} ({}) · TMDB #{}", hit.title, hit.year, hit.id),
                    });
                }
                None
            }
            Err(e) => Some(e.to_string()),
        };
        MatchMode::Search {
            error,
            options,
            query: &query,
        }
    };
    let cancel_href = if file.is_some() {
        format!("/library/{plugin}/add?mode=import")
    } else {
        format!("/library/{plugin}")
    };
    let html = MovieMatchTemplate {
        updating_title: updating_title.as_deref(),
        files,
        search_form,
        mode,
        csrf,
        plugin: &plugin,
        file,
        media,
        cancel_href,
    }
    .render()
    .expect("render movie match");
    Ok(security_headers_html(
        StatusCode::OK,
        render_layout(state, sess, "Movie match", &html).await,
    ))
}

async fn apply(state: &WebState, p: Pending, opts: ConfirmOptions) -> Result<Response> {
    if let Some(file) = p.file {
        ensure!(
            state
                .api
                .list_discovered_files(Some(&p.plugin))
                .await?
                .iter()
                .any(|f| f.file_id == file && f.linked_media_ids.is_empty()),
            "File already linked or unavailable. Review again."
        );
    }
    let row = if let Some(hit) = p.hit {
        let mut properties = p.properties;
        properties["year"] = hit.year.into();
        if let Some(old) = p.target {
            let current = state.api.get_media(old.id).await?;
            ensure!(
                current.title == old.title && current.properties_json == old.properties_json,
                "Movie changed. Preview again."
            );
            let previous: Value = serde_json::from_str(&old.properties_json)?;
            if let Some(cutoff) = previous.get("quality_cutoff") {
                properties["quality_cutoff"] = cutoff.clone();
            }
            let title = if previous["year"] == hit.year {
                old.title
            } else {
                format!("{} ({})", hit.title, hit.year)
            };
            state
                .api
                .update_media(
                    old.id,
                    &UpdateMediaRequest {
                        title,
                        monitored: current.monitored != 0,
                        properties,
                    },
                )
                .await?
        } else {
            let target_plugin = if let Some(ref lib) = opts.library {
                ensure!(
                    catalog::schemas(state)
                        .await?
                        .iter()
                        .any(|c| c.name == *lib && c.schema.media_type == "movie"),
                    "Unknown movie library"
                );
                lib.clone()
            } else {
                p.plugin.clone()
            };
            let monitored = match opts.monitored {
                Some(m) => m,
                None => state
                    .api
                    .summary()
                    .await?
                    .catalogs
                    .into_iter()
                    .find(|c| c.slug == target_plugin)
                    .context("Library unavailable")?
                    .monitored,
            };
            if let Some(q) = opts.quality_cutoff {
                if q.is_empty() {
                    properties["quality_cutoff"] = Value::String(String::new());
                } else {
                    let valid = catalog::schemas(state)
                        .await?
                        .into_iter()
                        .find(|c| c.name == target_plugin && c.schema.media_type == "movie")
                        .context("Library unavailable")?
                        .schema
                        .qualities
                        .iter()
                        .any(|qd| qd.label == q);
                    ensure!(valid, "Invalid quality cutoff");
                    properties["quality_cutoff"] = Value::String(q);
                }
            }
            let created = state
                .api
                .create_media(&CreateMediaRequest {
                    plugin_name: target_plugin,
                    title: hit.title,
                    monitored,
                    properties,
                    enrich: false,
                })
                .await?;
            if opts.search_missing {
                let api = state.api.clone();
                tokio::spawn(async move {
                    let _ = api.poll_feeds().await;
                });
            }
            created
        }
    } else {
        p.target.context("Missing movie")?
    };
    if let Some(file) = p.file {
        state
            .api
            .movie_match(&MovieRequest::Link {
                file,
                media: row.id,
            })
            .await?;
    }
    Ok(Redirect::to(&redirect_path(state, &row).await).into_response())
}

#[test]
fn compares_video_seconds_and_movie_minutes() {
    let html = comparison(Some(5782), Some(96));
    assert!(html.contains("1h 36m 22s"));
    assert!(html.contains("Difference 0h 00m 22s"));
    assert!(html.contains("High confidence (100%)"));

    let missing_local = comparison(None, Some(96));
    assert!(missing_local.contains("1h 36m 00s"));
    assert!(!missing_local.contains("Difference"));
    assert!(!missing_local.contains("confidence"));

    let pal = comparison(Some(6912), Some(120));
    assert!(pal.contains("Good confidence"));
    assert!(pal.contains("Matches 25 fps PAL speedup"));

    let mismatch = comparison(Some(60), Some(110));
    assert!(mismatch.contains("Low confidence (mismatch)"));
    assert!(mismatch.contains("Looks like a sample or clip"));
}
