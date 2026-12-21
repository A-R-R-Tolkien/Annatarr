//! Reference TV show plugin for `annatarr`.
//!
//! Pure WASM component with zero IO: declares the `show` schema, parses TV
//! episode release titles with shared release markers, matches against
//! monitored shows, and evaluates quality upgrades.

#[path = "../../provider.rs"]
mod provider;
mod providers;
mod tmdb;
use annatarr_plugin_sdk::release;

use annatarr_plugin_sdk::{
    Action, FileInfo, MatchDecision, MatchResult, MediaItem, MediaPlugin, MediaSchema,
    ParsedRelease, PropertyBuilder, ReleaseEntry, Verdict, best_existing_quality, compare_quality,
    export_plugin, get_int, get_text, log, meets_cutoff, normalize_title,
};

/// TV show plugin implementation.
pub struct ShowPlugin;

fn resolution(title: &str) -> Option<(usize, &'static str)> {
    release::token(title, &["2160p", "4k", "1080p", "720p", "480p"])
}

fn detect_quality(title: &str, res: &str) -> Option<String> {
    let is_bluray =
        release::token(title, &["bluray", "blu-ray", "bdrip", "brrip", "bdremux"]).is_some();
    let is_web = release::token(title, &["web", "webdl", "webrip"]).is_some();
    let is_hdtv = release::token(title, &["hdtv", "pdtv"]).is_some();
    let label = match res {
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
        let resolution = resolution(title);
        let cut_idx = if let Some((i, (season, episode))) = release::find(title, release::episodes)
            .or_else(|| release::find(title, release::cross_episode))
        {
            if let (Ok(season), Ok(episode)) = (season.parse(), episode.parse()) {
                props = props.int("season", season).int("episode", episode);
                Some(i)
            } else {
                None
            }
        } else if let Some((i, (y, m, d))) = release::find(title, release::date) {
            props = props.text("air_date", format!("{y}-{m}-{d}"));
            Some(i)
        } else {
            None
        }
        .or_else(|| resolution.map(|(offset, _)| offset));
        let media_title = match cut_idx {
            Some(idx) if idx > 0 => clean_extracted_title(&title[..idx]),
            _ => clean_extracted_title(title),
        };

        let quality = resolution.and_then(|(_, res)| detect_quality(title, res));
        let release_group = release::release_group(title);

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
    fn unicode_release_markers() {
        for (raw, title, season, episode, quality) in [
            (
                "進撃の巨人.S01E02.1080p.WEB-DL",
                "進撃の巨人",
                1,
                2,
                "1080p-webdl",
            ),
            (
                "L’été\u{a0}S02E03\u{a0}720p\u{a0}HDTV",
                "L’été",
                2,
                3,
                "720p-hdtv",
            ),
            ("서울　2x14　1080p　Blu-Ray", "서울", 2, 14, "1080p-bluray"),
            ("Straße.ſ01E04.720p", "Straße", 1, 4, "720p-webdl"),
            (
                "Cafe\u{301}.S01E02E03.2160p.BluRay-GRP",
                "Cafe\u{301}",
                1,
                2,
                "2160p-bluray",
            ),
            ("हिंदी.S01E02.720p.WEB-DL", "हिंदी", 1, 2, "720p-webdl"),
        ] {
            let p = ShowPlugin::parse_release(raw);
            assert_eq!(p.media_title, title);
            assert_eq!(get_int(&p.properties, "season"), Some(season));
            assert_eq!(get_int(&p.properties, "episode"), Some(episode));
            assert_eq!(p.quality.as_deref(), Some(quality));
        }
        let daily = ShowPlugin::parse_release("東京.2024.１２.０３.720p");
        assert_eq!(
            get_text(&daily.properties, "air_date"),
            Some("2024-１２-０３")
        );
        let full_width = ShowPlugin::parse_release("Café.S０１E０２.1080p");
        assert_eq!(full_width.media_title, "Café S０１E０２");
        assert!(full_width.properties.is_empty());
    }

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
    fn release_patterns_positive_and_negative_cases() {
        // SxxEyy positive & negative
        assert!(release::find("Andor.S01E05.1080p.WEB-DL", release::episodes).is_some());
        assert!(release::find("Movie.Title.2024.1080p.BluRay", release::episodes).is_none());

        // NxNN positive & negative
        assert!(release::find("Show Name 2x14 720p HDTV", release::cross_episode).is_some());
        assert!(release::find("Movie.1920x1080.BluRay", release::cross_episode).is_none());

        // Daily date positive & negative
        let daily = ShowPlugin::parse_release("Daily.Show.2026.11.25.720p.WEB-DL-GRP");
        assert_eq!(daily.media_title, "Daily Show");
        assert_eq!(get_text(&daily.properties, "air_date"), Some("2026-11-25"));
        assert_eq!(daily.release_group.as_deref(), Some("GRP"));
        assert!(release::find("Show.S01E02.1080p.WEB-DL", release::date).is_none());

        // Quality sources positive & negative
        assert_eq!(
            ShowPlugin::parse_release("Show.S01E01.480p.HDTV")
                .quality
                .as_deref(),
            Some("480p-hdtv")
        );
        assert_eq!(
            ShowPlugin::parse_release("Show.S01E01.1080p.BluRay")
                .quality
                .as_deref(),
            Some("1080p-bluray")
        );
        assert_eq!(
            ShowPlugin::parse_release("Show.S01E01.1080p.HDTV")
                .quality
                .as_deref(),
            Some("1080p-hdtv")
        );
        assert_eq!(
            ShowPlugin::parse_release("Show.S01E01.Unknown")
                .quality
                .as_deref(),
            None
        );

        // Release group positive & negative
        assert_eq!(
            release::release_group("Show.S01E01.1080p.WEB-DL-NTb").as_deref(),
            Some("NTb")
        );
        assert_eq!(
            release::release_group("Show.S01E01.1080p.WEB-DL").as_deref(),
            None
        );
        assert_eq!(
            release::release_group("Show.S01E01.1080p.WEB-DL.x264").as_deref(),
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
