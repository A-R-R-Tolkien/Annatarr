//! Reference TV show plugin for `annatarr`.
//!
//! Pure WASM component with zero IO: declares the `show` schema, parses TV
//! episode release titles with compiled regular expressions, matches against
//! monitored shows, and evaluates quality upgrades.

#[path = "../../provider.rs"]
mod provider;
mod providers;
mod tmdb;
use std::sync::OnceLock;

use annatarr_plugin_sdk::{
    Action, FileInfo, MatchDecision, MatchResult, MediaItem, MediaPlugin, MediaSchema,
    ParsedRelease, PropertyBuilder, ReleaseEntry, Verdict, best_existing_quality, compare_quality,
    export_plugin, get_int, get_text, log, meets_cutoff, normalize_title,
};
use regex::Regex;

/// TV show plugin implementation.
pub struct ShowPlugin;

fn re_sxxeyy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-])S(?P<season>\d{1,2})E(?P<episode>\d{1,3})(?:[-+]?E\d{1,3})*(?:$|[.\s_\-])")
            .expect("valid SxxEyy regex")
    })
}

fn re_nxnn() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-])(?P<season>\d{1,2})x(?P<episode>\d{2,3})(?:$|[.\s_\-])")
            .expect("valid NxNN regex")
    })
}

fn re_daily() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[.\s_\-])(?P<year>(?:19|20)\d{2})[.\-](?P<month>\d{2})[.\-](?P<day>\d{2})(?:$|[.\s_\-])")
            .expect("valid daily date regex")
    })
}

fn re_resolution() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?P<res>2160p|4k|1080p|720p|480p)(?:$|[.\s_\-\]])")
            .expect("valid resolution regex")
    })
}

fn re_source_bluray() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?:blu-?ray|bdrip|brrip|bdremux)(?:$|[.\s_\-\]])")
            .expect("valid bluray regex")
    })
}

fn re_source_web() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?:web-?dl|webrip|web)(?:$|[.\s_\-\]])")
            .expect("valid web source regex")
    })
}

fn re_source_hdtv() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])(?:hdtv|pdtv)(?:$|[.\s_\-\]])").expect("valid hdtv regex")
    })
}

fn re_release_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"-(?P<group>[A-Za-z0-9]{2,20})(?:\.[A-Za-z0-9]{2,4})?$")
            .expect("valid release group regex")
    })
}

fn detect_quality(title: &str) -> Option<String> {
    let res = re_resolution()
        .captures(title)
        .and_then(|c| c.name("res"))
        .map(|m| m.as_str().to_ascii_lowercase())?;

    let is_bluray = re_source_bluray().is_match(title);
    let is_web = re_source_web().is_match(title);
    let is_hdtv = re_source_hdtv().is_match(title);

    let label = match res.as_str() {
        "2160p" | "4k" => {
            if is_bluray {
                "2160p-bluray"
            } else {
                "2160p-webdl"
            }
        }
        "1080p" => {
            if is_bluray {
                "1080p-bluray"
            } else if is_hdtv && !is_web {
                "1080p-hdtv"
            } else {
                "1080p-webdl"
            }
        }
        "720p" => {
            if is_hdtv && !is_web {
                "720p-hdtv"
            } else {
                "720p-webdl"
            }
        }
        "480p" => "480p-hdtv",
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

fn clean_extracted_title(prefix: &str) -> String {
    prefix
        .replace(['.', '_'], " ")
        .trim_matches(|c: char| c.is_whitespace() || c == '-')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

mod schema;
#[path = "../../schema_common.rs"]
mod schema_common;

impl MediaPlugin for ShowPlugin {
    fn enrich_step(
        item: &MediaItem,
        state: Option<&[u8]>,
        responses: &[annatarr_plugin_sdk::HttpResponse],
    ) -> annatarr_plugin_sdk::Step {
        match annatarr_plugin_sdk::setting("metadata_provider").as_deref() {
            Some(source @ ("sonarr" | "custom" | "tvmaze")) => {
                providers::step(item, state, responses, source)
            }
            _ => tmdb::step(item, state, responses),
        }
    }

    fn describe() -> MediaSchema {
        schema::describe()
    }
    fn describe_ui() -> String {
        schema::UI.into()
    }
    fn describe_settings() -> String {
        schema_common::settings(schema::PROVIDERS, schema::QUALITIES)
    }
    fn describe_hierarchy() -> Vec<String> {
        vec!["season".into(), "episode".into()]
    }

    fn parse_release(title: &str) -> ParsedRelease {
        let mut props = PropertyBuilder::new();
        let mut cut_idx: Option<usize> = None;

        if let Some(caps) = re_sxxeyy().captures(title) {
            if let (Some(m), Some(s), Some(e)) =
                (caps.get(0), caps.name("season"), caps.name("episode"))
            {
                if let (Ok(season), Ok(episode)) =
                    (s.as_str().parse::<i64>(), e.as_str().parse::<i64>())
                {
                    props = props.int("season", season).int("episode", episode);
                    cut_idx = Some(m.start());
                }
            }
        } else if let Some(caps) = re_nxnn().captures(title) {
            if let (Some(m), Some(s), Some(e)) =
                (caps.get(0), caps.name("season"), caps.name("episode"))
            {
                if let (Ok(season), Ok(episode)) =
                    (s.as_str().parse::<i64>(), e.as_str().parse::<i64>())
                {
                    props = props.int("season", season).int("episode", episode);
                    cut_idx = Some(m.start());
                }
            }
        } else if let Some(caps) = re_daily().captures(title) {
            if let (Some(m), Some(y), Some(mo), Some(d)) = (
                caps.get(0),
                caps.name("year"),
                caps.name("month"),
                caps.name("day"),
            ) {
                let date = format!("{}-{}-{}", y.as_str(), mo.as_str(), d.as_str());
                props = props.text("air_date", date);
                cut_idx = Some(m.start());
            }
        }

        if cut_idx.is_none()
            && let Some(m) = re_resolution().find(title)
        {
            cut_idx = Some(m.start());
        }

        let media_title = match cut_idx {
            Some(idx) if idx > 0 => clean_extracted_title(&title[..idx]),
            _ => clean_extracted_title(title),
        };

        let quality = detect_quality(title);
        let release_group = detect_release_group(title);

        ParsedRelease {
            media_title,
            quality,
            release_group,
            properties: props.build(),
            raw: title.to_owned(),
        }
    }

    fn match_release(release: &ReleaseEntry, library: &[MediaItem]) -> MatchResult {
        let parsed = Self::parse_release(&release.title);
        let target = normalize_title(&parsed.media_title);

        if target.is_empty() {
            return MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: "parsed media title was empty".to_owned(),
                parsed,
            };
        }

        let has_episode_marker = get_int(&parsed.properties, "season").is_some()
            || get_text(&parsed.properties, "air_date").is_some();
        if !has_episode_marker {
            return MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: "release has no TV episode or daily air-date marker".to_owned(),
                parsed,
            };
        }

        let matches: Vec<&MediaItem> = library
            .iter()
            .filter(|item| item.monitored && normalize_title(&item.title) == target)
            .collect();

        match matches.len() {
            0 => MatchResult {
                decision: MatchDecision::NoMatch,
                matched_item: None,
                reason: format!("no monitored show matched '{}'", parsed.media_title),
                parsed,
            },
            1 => {
                let item = matches[0];
                log(
                    "debug",
                    &format!("matched release '{}' to '{}'", release.title, item.title),
                );
                MatchResult {
                    decision: MatchDecision::Matched,
                    matched_item: Some(item.id),
                    reason: format!("matched monitored show '{}'", item.title),
                    parsed,
                }
            }
            n => MatchResult {
                decision: MatchDecision::Ambiguous,
                matched_item: None,
                reason: format!("{n} monitored shows matched '{}'", parsed.media_title),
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

        if let (Some(wanted_season), Some(parsed_season)) = (
            get_int(&item.properties, "season"),
            get_int(&parsed.properties, "season"),
        ) && wanted_season != parsed_season
        {
            return Verdict {
                action: Action::Skip,
                reason: format!(
                    "release season {parsed_season} does not match monitored season {wanted_season}"
                ),
            };
        }

        let Some(cand_quality) = parsed.quality.as_deref() else {
            return Verdict {
                action: Action::ManualReview,
                reason: "release quality could not be determined".to_owned(),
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
                reason: format!("no existing file; grabbing {cand_quality}"),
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
                        reason: format!("upgrading from {best_label} to {cand_quality}"),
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
}

export_plugin!(ShowPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_section_15_parse_table() {
        let cases = [
            (
                "Show.Name.S01E02.1080p.WEB-DL.x264",
                "Show Name",
                Some(1),
                Some(2),
                Some("1080p-webdl"),
            ),
            (
                "Show Name 1x03 720p HDTV",
                "Show Name",
                Some(1),
                Some(3),
                Some("720p-hdtv"),
            ),
            (
                "Show.Name.S02E01E02.2160p.BluRay.HEVC",
                "Show Name",
                Some(2),
                Some(1),
                Some("2160p-bluray"),
            ),
        ];

        for (input, exp_title, exp_s, exp_e, exp_q) in cases {
            let parsed = ShowPlugin::parse_release(input);
            assert_eq!(parsed.media_title, exp_title, "title for {input}");
            assert_eq!(
                get_int(&parsed.properties, "season"),
                exp_s,
                "season for {input}"
            );
            assert_eq!(
                get_int(&parsed.properties, "episode"),
                exp_e,
                "episode for {input}"
            );
            assert_eq!(parsed.quality.as_deref(), exp_q, "quality for {input}");
        }
    }

    #[test]
    fn regex_patterns_positive_and_negative_cases() {
        // SxxEyy positive & negative
        assert!(re_sxxeyy().is_match("Andor.S01E05.1080p.WEB-DL"));
        assert!(!re_sxxeyy().is_match("Movie.Title.2024.1080p.BluRay"));

        // NxNN positive & negative
        assert!(re_nxnn().is_match("Show Name 2x14 720p HDTV"));
        assert!(!re_nxnn().is_match("Movie.1920x1080.BluRay"));

        // Daily date positive & negative
        let daily = ShowPlugin::parse_release("Daily.Show.2026.11.25.720p.WEB-DL-GRP");
        assert_eq!(daily.media_title, "Daily Show");
        assert_eq!(get_text(&daily.properties, "air_date"), Some("2026-11-25"));
        assert_eq!(daily.release_group.as_deref(), Some("GRP"));
        assert!(!re_daily().is_match("Show.S01E02.1080p.WEB-DL"));

        // Quality sources positive & negative
        assert_eq!(
            detect_quality("Show.S01E01.480p.HDTV").as_deref(),
            Some("480p-hdtv")
        );
        assert_eq!(
            detect_quality("Show.S01E01.1080p.BluRay").as_deref(),
            Some("1080p-bluray")
        );
        assert_eq!(
            detect_quality("Show.S01E01.1080p.HDTV").as_deref(),
            Some("1080p-hdtv")
        );
        assert_eq!(detect_quality("Show.S01E01.Unknown").as_deref(), None);

        // Release group positive & negative
        assert_eq!(
            detect_release_group("Show.S01E01.1080p.WEB-DL-NTb").as_deref(),
            Some("NTb")
        );
        assert_eq!(
            detect_release_group("Show.S01E01.1080p.WEB-DL").as_deref(),
            None
        );
        assert_eq!(
            detect_release_group("Show.S01E01.1080p.WEB-DL.x264").as_deref(),
            None
        );
    }

    #[test]
    fn match_and_evaluate_upgrades_and_cutoffs() {
        let library = vec![MediaItem {
            id: 7,
            title: "Severance".to_owned(),
            monitored: true,
            properties: PropertyBuilder::new()
                .text("quality_cutoff", "1080p-bluray")
                .build(),
        }];
        let rel = ReleaseEntry {
            id: 1,
            title: "Severance.S02E01.1080p.WEB-DL-NTb".to_owned(),
            link: "https://example.com/1.torrent".to_owned(),
            published: "2026-11-26T00:00:00Z".to_owned(),
            indexer: "test".to_owned(),
            size_bytes: None,
        };
        let m = ShowPlugin::match_release(&rel, &library);
        assert_eq!(m.decision, MatchDecision::Matched);
        assert_eq!(m.matched_item, Some(7));

        // No existing file -> Grab
        let v1 = ShowPlugin::evaluate(&rel, &m.parsed, &library[0], &[]);
        assert_eq!(v1.action, Action::Grab);

        // Existing 720p-hdtv -> Upgrade
        let existing_low = vec![FileInfo {
            path: "/media/shows/s02e01.mkv".to_owned(),
            size_bytes: 1_000_000,
            quality: Some("720p-hdtv".to_owned()),
        }];
        let v2 = ShowPlugin::evaluate(&rel, &m.parsed, &library[0], &existing_low);
        assert_eq!(v2.action, Action::Upgrade);

        // Existing 1080p-bluray meets cutoff -> Skip
        let existing_cutoff = vec![FileInfo {
            path: "/media/shows/s02e01.mkv".to_owned(),
            size_bytes: 2_000_000,
            quality: Some("1080p-bluray".to_owned()),
        }];
        let v3 = ShowPlugin::evaluate(&rel, &m.parsed, &library[0], &existing_cutoff);
        assert_eq!(v3.action, Action::Skip);
    }
}
