//! Reference movie plugin for `annatarr`.
//!
//! Pure WASM component with zero IO: declares the `movie` schema, parses movie
//! release names, matches monitored movies with year validation, evaluates
//! upgrades, and drives a multi-step sans-IO TMDB metadata enrichment state machine.

#[path = "../../provider.rs"]
mod provider;
mod radarr;
use std::sync::OnceLock;

use annatarr_plugin_sdk::{
    Action, EnrichStageOutcome, EnrichState, FileInfo, HttpRequest, HttpResponse, MatchDecision,
    MatchResult, MediaItem, MediaPlugin, MediaSchema, ParsedRelease, PropertyBuilder, ReleaseEntry,
    Step, Verdict, best_existing_quality, compare_quality, export_plugin, get_int, get_text, log,
    meets_cutoff, normalize_title,
};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Movie plugin implementation.
pub struct MoviePlugin;

fn re_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[.\s_(\[])(?P<year>(?:19|20)\d{2})(?:$|[.\s_)\]])")
            .expect("valid movie year regex")
    })
}

fn re_resolution() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?P<res>2160p|4k|1080p|720p)(?:$|[.\s_\-\]])")
            .expect("valid movie resolution regex")
    })
}

fn re_remux() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])remux(?:$|[.\s_\-\]])").expect("valid remux regex")
    })
}

fn re_bluray() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?:blu-?ray|bdrip|brrip)(?:$|[.\s_\-\]])")
            .expect("valid bluray regex")
    })
}

fn re_tv_marker() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-])(?:S\d{1,2}E\d{1,3}|\d{1,2}x\d{2,3})(?:$|[.\s_\-])")
            .expect("valid tv marker regex")
    })
}

fn re_release_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"-(?P<group>[A-Za-z0-9]{2,20})(?:\.[A-Za-z0-9]{2,4})?$")
            .expect("valid movie release group regex")
    })
}

fn detect_quality(title: &str) -> Option<String> {
    let res = re_resolution()
        .captures(title)
        .and_then(|c| c.name("res"))
        .map(|m| m.as_str().to_ascii_lowercase())?;

    let is_remux = re_remux().is_match(title);
    let is_bluray = re_bluray().is_match(title);

    let label = match res.as_str() {
        "2160p" | "4k" => {
            if is_remux {
                "2160p-remux"
            } else if is_bluray {
                "2160p-bluray"
            } else {
                "2160p-webdl"
            }
        }
        "1080p" => {
            if is_bluray || is_remux {
                "1080p-bluray"
            } else {
                "1080p-webdl"
            }
        }
        "720p" => {
            if is_bluray {
                "720p-bluray"
            } else {
                "720p-webdl"
            }
        }
        _ => return None,
    };

    Some(label.to_owned())
}

fn detect_release_group(title: &str) -> Option<String> {
    let caps = re_release_group().captures(title)?;
    let group = caps.name("group")?.as_str();
    let lower = group.to_ascii_lowercase();
    if matches!(lower.as_str(), "dl" | "x264" | "x265" | "h264" | "h265") {
        return None;
    }
    Some(group.to_owned())
}

fn clean_title(raw: &str) -> String {
    raw.replace(['.', '_'], " ")
        .trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '(' || c == '[')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// The library disambiguates remakes with a display suffix. Providers take the year separately.
fn movie_title(item: &MediaItem) -> &str {
    get_int(&item.properties, "year")
        .and_then(|year| item.title.strip_suffix(&format!(" ({year})")))
        .unwrap_or(&item.title)
}

fn url_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push_str("%20"),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Debug, Serialize, Deserialize)]
enum TmdbStage {
    Search,
    Details { movie_id: u64 },
}

#[derive(Debug, Deserialize)]
struct TmdbSearchResponse {
    #[serde(default)]
    results: Vec<TmdbSearchResult>,
    total_pages: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TmdbSearchResult {
    id: u64,
    title: String,
    release_date: Option<String>,
}

impl TmdbSearchResult {
    fn year(&self) -> Option<i64> {
        self.release_date.as_ref()?.get(..4)?.parse().ok()
    }
}

// A transient item (id zero) asks for choices without persisting provider data.
fn candidates<'a, S>(
    hits: impl Iterator<Item = (u64, &'a str, Option<i64>)>,
) -> EnrichStageOutcome<S> {
    let values = hits
        .filter_map(|(id, title, year)| {
            let year = year?;
            if id == 0
                || title.trim().is_empty()
                || title.len() > 512
                || !(1000..=9999).contains(&year)
            {
                return None;
            }
            Some(serde_json::json!({"id":id, "title":title, "year":year}).to_string())
        })
        .take(30)
        .collect();
    EnrichStageOutcome::Done(
        PropertyBuilder::new()
            .strings("match_candidates", values)
            .build(),
    )
}

fn details(movie_id: u64, language: Option<&str>) -> EnrichStageOutcome<TmdbStage> {
    let mut url = format!("https://api.themoviedb.org/3/movie/{movie_id}");
    if let Some(lang) = language {
        url.push_str(&format!("?language={}", url_encode_query(lang)));
    }
    EnrichStageOutcome::Need {
        requests: vec![HttpRequest {
            id: 2,
            url,
            headers: vec![("Accept".into(), "application/json".into())],
            credential: Some("tmdb".into()),
        }],
        next_state: TmdbStage::Details { movie_id },
    }
}

#[derive(Debug, Deserialize)]
struct TmdbDetailsResponse {
    id: u64,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    runtime: Option<i64>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
}

mod schema;
#[path = "../../schema_common.rs"]
mod schema_common;

impl MediaPlugin for MoviePlugin {
    fn describe() -> MediaSchema {
        schema::describe()
    }
    fn describe_ui() -> String {
        schema::UI.into()
    }
    fn describe_settings() -> String {
        schema_common::settings(schema::PROVIDERS, schema::QUALITIES)
    }

    fn parse_release(title: &str) -> ParsedRelease {
        let mut props = PropertyBuilder::new();
        let mut year_match: Option<(usize, i64)> = None;

        // Pick the last valid year match (e.g. "2001 A Space Odyssey 1968 1080p" -> 1968).
        for caps in re_year().captures_iter(title) {
            if let (Some(full), Some(y)) = (caps.get(0), caps.name("year"))
                && let Ok(parsed_year) = y.as_str().parse::<i64>()
            {
                year_match = Some((full.start(), parsed_year));
            }
        }

        let res_start = re_resolution().find(title).map(|m| m.start());
        let cut_idx = match (year_match, res_start) {
            (Some((y_idx, y)), Some(r_idx)) => {
                props = props.int("year", y);
                Some(y_idx.min(r_idx))
            }
            (Some((y_idx, y)), None) => {
                props = props.int("year", y);
                Some(y_idx)
            }
            (None, Some(r_idx)) => Some(r_idx),
            (None, None) => None,
        };

        let media_title = match cut_idx {
            Some(idx) if idx > 0 => clean_title(&title[..idx]),
            _ => clean_title(title),
        };

        ParsedRelease {
            media_title,
            quality: detect_quality(title),
            release_group: detect_release_group(title),
            properties: props.build(),
            raw: title.to_owned(),
        }
    }

    fn match_release(release: &ReleaseEntry, library: &[MediaItem]) -> MatchResult {
        let parsed = Self::parse_release(&release.title);
        if re_tv_marker().is_match(&release.title) {
            return MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: "release contains TV episode marker".to_owned(),
                parsed,
            };
        }

        let target = normalize_title(&parsed.media_title);
        if target.is_empty() {
            return MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: "parsed movie title was empty".to_owned(),
                parsed,
            };
        }

        let parsed_year = get_int(&parsed.properties, "year");
        let mut matches: Vec<&MediaItem> = library
            .iter()
            .filter(|item| {
                if !item.monitored || normalize_title(movie_title(item)) != target {
                    return false;
                }
                match (parsed_year, get_int(&item.properties, "year")) {
                    (Some(py), Some(iy)) => (py - iy).abs() <= 1,
                    _ => true,
                }
            })
            .collect();

        if let Some(year) = parsed_year
            && matches
                .iter()
                .any(|item| get_int(&item.properties, "year") == Some(year))
        {
            matches.retain(|item| get_int(&item.properties, "year") == Some(year));
        }
        match matches.len() {
            0 => MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: format!("no monitored movie matched '{}'", parsed.media_title),
                parsed,
            },
            1 => {
                let item = matches[0];
                log(
                    "debug",
                    &format!(
                        "matched movie release '{}' to '{}'",
                        release.title, item.title
                    ),
                );
                MatchResult {
                    decision: MatchDecision::Matched,
                    matched_item: Some(item.id),
                    reason: format!("matched monitored movie '{}'", item.title),
                    parsed,
                }
            }
            n => MatchResult {
                decision: MatchDecision::Ambiguous,
                matched_item: None,
                reason: format!("{n} monitored movies matched '{}'", parsed.media_title),
                parsed,
            },
        }
    }

    fn evaluate(
        _release: &ReleaseEntry,
        parsed: &ParsedRelease,
        item: &MediaItem,
        existing: &[FileInfo],
    ) -> Verdict {
        let schema = Self::describe();
        let Some(cand_quality) = parsed.quality.as_deref() else {
            return Verdict {
                action: Action::ManualReview,
                reason: "movie quality could not be determined".to_owned(),
            };
        };

        let default_cutoff = annatarr_plugin_sdk::setting("quality_cutoff").filter(|v| v != "none");
        let cutoff = get_text(&item.properties, "quality_cutoff")
            .filter(|v| !v.is_empty())
            .or(default_cutoff.as_deref());
        let existing_best = best_existing_quality(&schema, existing);

        match existing_best {
            None => Verdict {
                action: Action::Grab,
                reason: format!("no existing movie file; grabbing {cand_quality}"),
            },
            Some((best_label, _)) => {
                if annatarr_plugin_sdk::setting("allow_upgrades").as_deref() == Some("false") {
                    return Verdict {
                        action: Action::Skip,
                        reason: "Upgrades disabled in plugin settings".into(),
                    };
                }
                if meets_cutoff(&schema, Some(best_label), cutoff) {
                    return Verdict {
                        action: Action::Skip,
                        reason: format!(
                            "existing quality {best_label} already meets cutoff {}",
                            cutoff.unwrap_or_default()
                        ),
                    };
                }
                if compare_quality(&schema, Some(cand_quality), Some(best_label))
                    == std::cmp::Ordering::Greater
                {
                    Verdict {
                        action: Action::Upgrade,
                        reason: format!("upgrading movie from {best_label} to {cand_quality}"),
                    }
                } else {
                    Verdict {
                        action: Action::Skip,
                        reason: format!(
                            "candidate quality {cand_quality} is not an upgrade over {best_label}"
                        ),
                    }
                }
            }
        }
    }

    fn enrich_step(item: &MediaItem, state: Option<&[u8]>, responses: &[HttpResponse]) -> Step {
        if let Some(source @ ("radarr" | "custom")) =
            annatarr_plugin_sdk::setting("metadata_provider").as_deref()
        {
            return radarr::step(item, state, responses, source == "custom");
        }
        let language = annatarr_plugin_sdk::setting("language").filter(|v| v != "provider");
        EnrichState::run_stage(
            state,
            responses,
            |stage: Option<TmdbStage>, resps| match stage {
                None => {
                    match provider::saved_id(item, "tmdb_id") {
                        Ok(Some(id)) => return details(id, language.as_deref()),
                        Err(err) => return EnrichStageOutcome::Failed(err),
                        Ok(None) => {}
                    }
                    let mut url = format!(
                        "https://api.themoviedb.org/3/search/movie?query={}",
                        url_encode_query(movie_title(item))
                    );
                    if let Some(year) = get_int(&item.properties, "year") {
                        url.push_str(&format!("&year={year}"));
                    }
                    if let Some(lang) = &language {
                        url.push_str(&format!("&language={}", url_encode_query(lang)));
                    }
                    EnrichStageOutcome::Need {
                        requests: vec![HttpRequest {
                            id: 1,
                            url,
                            headers: vec![("Accept".to_owned(), "application/json".to_owned())],
                            credential: Some("tmdb".to_owned()),
                        }],
                        next_state: TmdbStage::Search,
                    }
                }
                Some(TmdbStage::Search) => {
                    let Some(resp) = resps.iter().find(|r| r.id == 1) else {
                        return EnrichStageOutcome::Failed(
                            "missing TMDB search response".to_owned(),
                        );
                    };
                    if resp.error.is_some() || resp.status >= 400 {
                        return EnrichStageOutcome::Failed(format!(
                            "TMDB search failed (status={})",
                            resp.status
                        ));
                    }
                    let parsed: TmdbSearchResponse = match serde_json::from_slice(&resp.body) {
                        Ok(v) => v,
                        Err(err) => {
                            return EnrichStageOutcome::Failed(format!(
                                "invalid TMDB search JSON: {err}"
                            ));
                        }
                    };
                    if item.id == 0 {
                        return candidates(
                            parsed
                                .results
                                .iter()
                                .map(|m| (m.id, m.title.as_str(), m.year())),
                        );
                    }
                    let title = normalize_title(movie_title(item));
                    let year = get_int(&item.properties, "year");
                    let ids = parsed
                        .results
                        .iter()
                        .filter(|m| {
                            normalize_title(&m.title) == title
                                && year.is_none_or(|y| m.year() == Some(y))
                        })
                        .map(|m| m.id);
                    match provider::unique(ids, "TMDB") {
                        Ok(id) if parsed.total_pages.unwrap_or(1) <= 1 => {
                            details(id, language.as_deref())
                        }
                        _ => EnrichStageOutcome::Failed(
                            "No unique movie match. Choose a match manually.".into(),
                        ),
                    }
                }
                Some(TmdbStage::Details { movie_id }) => {
                    let Some(resp) = resps.iter().find(|r| r.id == 2) else {
                        return EnrichStageOutcome::Failed(
                            "missing TMDB details response".to_owned(),
                        );
                    };
                    if resp.error.is_some() || resp.status >= 400 {
                        return EnrichStageOutcome::Failed(format!(
                            "TMDB details failed for {movie_id} (status={})",
                            resp.status
                        ));
                    }
                    let details: TmdbDetailsResponse = match serde_json::from_slice(&resp.body) {
                        Ok(v) => v,
                        Err(err) => {
                            return EnrichStageOutcome::Failed(format!(
                                "invalid TMDB details JSON: {err}"
                            ));
                        }
                    };

                    if details.id != movie_id {
                        return EnrichStageOutcome::Failed("Unexpected TMDB movie ID".into());
                    }
                    let mut builder =
                        PropertyBuilder::new().text("tmdb_id", details.id.to_string());
                    if let Some(imdb) = details.imdb_id.filter(|s| !s.is_empty()) {
                        builder = builder.text("imdb_id", imdb);
                    }
                    if let Some(path) = details.poster_path.filter(|s| !s.is_empty()) {
                        builder = builder.text("poster_path", path);
                    }
                    if let Some(runtime) = details.runtime {
                        builder = builder.int("runtime", runtime);
                    }
                    if let Some(overview) = details.overview.filter(|s| !s.is_empty()) {
                        builder = builder.text("overview", overview);
                    }
                    if let Some(date) = details.release_date.filter(|s| !s.is_empty()) {
                        builder = builder.text("release_date", date);
                    }
                    EnrichStageOutcome::Done(builder.build())
                }
            },
        )
    }
}

export_plugin!(MoviePlugin);

#[cfg(test)]
mod tests {
    use annatarr_plugin_sdk::EnrichReplayHarness;

    use super::*;

    #[test]
    fn movie_regex_patterns_positive_and_negative() {
        let cases = [
            (
                "Dune.2021.2160p.UHD.BluRay.REMUX.HEVC-FraMeSToR",
                "Dune",
                Some(2021),
                Some("2160p-remux"),
                Some("FraMeSToR"),
            ),
            (
                "2001.A.Space.Odyssey.1968.1080p.BluRay.x264-GROUP",
                "2001 A Space Odyssey",
                Some(1968),
                Some("1080p-bluray"),
                Some("GROUP"),
            ),
            (
                "Arrival (2016) 1080p WEB-DL",
                "Arrival",
                Some(2016),
                Some("1080p-webdl"),
                None,
            ),
        ];

        for (input, exp_title, exp_year, exp_q, exp_grp) in cases {
            let parsed = MoviePlugin::parse_release(input);
            assert_eq!(parsed.media_title, exp_title, "title for {input}");
            assert_eq!(
                get_int(&parsed.properties, "year"),
                exp_year,
                "year for {input}"
            );
            assert_eq!(parsed.quality.as_deref(), exp_q, "quality for {input}");
            assert_eq!(
                parsed.release_group.as_deref(),
                exp_grp,
                "group for {input}"
            );
        }

        // Negative cases: TV marker rejected by match_release; non-year numbers ignored
        assert!(!re_year().is_match("Movie.1080p.WEB-DL"));
        assert!(re_tv_marker().is_match("Dune.Prophecy.S01E01.2024.1080p.WEB-DL"));
    }

    #[test]
    fn movie_match_distinguishes_years() {
        let library = vec![MediaItem {
            id: 10,
            title: "Dune (2021)".to_owned(),
            monitored: true,
            properties: PropertyBuilder::new().int("year", 2021).build(),
        }];

        let old = ReleaseEntry {
            id: 1,
            title: "Dune.1984.1080p.BluRay".to_owned(),
            link: "https://example.com/1".to_owned(),
            published: "2026-11-26T00:00:00Z".to_owned(),
            indexer: "test".to_owned(),
            size_bytes: None,
        };
        assert_eq!(
            MoviePlugin::match_release(&old, &library).decision,
            MatchDecision::NoMatch
        );

        let new = ReleaseEntry {
            id: 2,
            title: "Dune.2021.2160p.BluRay.REMUX-FraMeSToR".to_owned(),
            link: "https://example.com/2".to_owned(),
            published: "2026-11-26T00:00:00Z".to_owned(),
            indexer: "test".to_owned(),
            size_bytes: None,
        };
        let matched = MoviePlugin::match_release(&new, &library);
        assert_eq!(matched.decision, MatchDecision::Matched);
        assert_eq!(matched.matched_item, Some(10));
    }

    #[test]
    fn lookup_previews_candidates_then_uses_selected_id() {
        let mut item = MediaItem {
            id: 0,
            title: "Dune".into(),
            monitored: false,
            properties: vec![],
        };
        let (props,requests)=EnrichReplayHarness::run::<MoviePlugin,_>(&item,3,|req|HttpResponse{
            id:req.id,status:200,error:None,
            body:br#"{"results":[{"id":841,"title":"Dune","release_date":"1984-12-14"},{"id":438631,"title":"Dune","release_date":"2021-10-22"}]}"#.to_vec()
        }).unwrap();
        assert_eq!(requests.len(), 1);
        let results = annatarr_plugin_sdk::get_strings(&props, "match_candidates").unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].contains("1984") && results[1].contains("2021"));
        item.properties = PropertyBuilder::new().text("tmdb_id", "438631").build();
        let (preview, requests) = EnrichReplayHarness::run::<MoviePlugin, _>(&item, 3, |req| {
            assert!(req.url.ends_with("/movie/438631"));
            HttpResponse {
                id: req.id,
                status: 200,
                error: None,
                body: br#"{"id":438631,"runtime":155}"#.to_vec(),
            }
        })
        .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(get_int(&preview, "runtime"), Some(155));
    }

    #[test]
    fn tmdb_enrichment_replay_harness_succeeds() {
        let item = MediaItem {
            id: 1,
            title: "Dune (2021)".to_owned(),
            monitored: true,
            properties: PropertyBuilder::new().int("year", 2021).build(),
        };

        let (props, requests) = EnrichReplayHarness::run::<MoviePlugin, _>(&item, 4, |req| {
            if req.url.contains("/search/movie") {
                assert!(req.url.contains("query=Dune&year=2021"));
                HttpResponse {
                    id: req.id,
                    status: 200,
                    body: br#"{"results":[{"id":438631,"title":"Dune","release_date":"2021-10-22"}]}"#.to_vec(),
                    error: None,
                }
            } else if req.url.contains("/movie/438631") {
                HttpResponse {
                    id: req.id,
                    status: 200,
                    body: br#"{"id":438631,"imdb_id":"tt1160419","poster_path":"/movie.jpg","runtime":155,"overview":"Paul Atreides arrives on Arrakis.","release_date":"2021-10-22"}"#.to_vec(),
                    error: None,
                }
            } else {
                HttpResponse {
                    id: req.id,
                    status: 404,
                    body: Vec::new(),
                    error: None,
                }
            }
        })
        .expect("enrichment replay should succeed");

        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].round, 0);
        assert_eq!(requests[0].request.credential.as_deref(), Some("tmdb"));
        assert!(requests[0].request.url.contains("query=Dune&year=2021"));
        assert_eq!(requests[1].round, 1);
        assert_eq!(
            requests[1].request.url,
            "https://api.themoviedb.org/3/movie/438631"
        );

        assert_eq!(get_text(&props, "tmdb_id"), Some("438631"));
        assert_eq!(get_text(&props, "imdb_id"), Some("tt1160419"));
        assert_eq!(get_text(&props, "poster_path"), Some("/movie.jpg"));
        assert_eq!(get_int(&props, "runtime"), Some(155));
        assert_eq!(
            get_text(&props, "overview"),
            Some("Paul Atreides arrives on Arrakis.")
        );
    }
}
