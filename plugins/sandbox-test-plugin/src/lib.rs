//! Adversarial plugin used to test WASM sandbox resource and output caps.

use annatarr_plugin_sdk::{
    Action, FieldDef, FileInfo, MatchDecision, MatchResult, MediaItem, MediaPlugin, MediaSchema,
    ParsedRelease, PropertyBuilder, QualityDef, ReleaseEntry, Verdict, export_plugin,
};

/// Test plugin implementing adversarial triggers for sandbox verification.
pub struct SandboxTestPlugin;

impl MediaPlugin for SandboxTestPlugin {
    fn describe() -> MediaSchema {
        MediaSchema {
            media_type: "sandbox-test".to_owned(),
            display_name: "Sandbox Test".to_owned(),
            fields: vec![FieldDef {
                name: "note".to_owned(),
                label: "Note".to_owned(),
                kind: "text".to_owned(),
                required: false,
                searchable: false,
                group: None,
                widget: Some("text".to_owned()),
            }],
            qualities: vec![QualityDef {
                label: "ok".to_owned(),
                rank: 10,
            }],
        }
    }

    fn parse_release(title: &str) -> ParsedRelease {
        if title == "__INFINITE_LOOP__" {
            let mut acc: u64 = 0;
            loop {
                acc = acc.wrapping_add(1);
                std::hint::black_box(acc);
            }
        }

        if title == "__MEMORY_BOMB__" {
            let mut blocks: Vec<Vec<u8>> = Vec::new();
            loop {
                blocks.push(vec![0xAB_u8; 4 * 1024 * 1024]);
                std::hint::black_box(&blocks);
            }
        }

        if title == "__OVERSIZED_OUTPUT__" {
            let huge = "A".repeat(128 * 1024);
            return ParsedRelease {
                media_title: huge,
                quality: Some("ok".to_owned()),
                release_group: None,
                properties: PropertyBuilder::new().text("note", "oversized").build(),
                raw: title.to_owned(),
            };
        }

        if title == "__UNDECLARED_PROPERTY__" {
            return ParsedRelease {
                media_title: "Clean Title".to_owned(),
                quality: Some("ok".to_owned()),
                release_group: None,
                properties: PropertyBuilder::new()
                    .text("note", "valid")
                    .text("undeclared_secret_key", "should_be_dropped")
                    .build(),
                raw: title.to_owned(),
            };
        }

        if title == "__UNDECLARED_QUALITY__" {
            return ParsedRelease {
                media_title: "Clean Title".to_owned(),
                quality: Some("fake-quality".to_owned()),
                release_group: None,
                properties: Vec::new(),
                raw: title.to_owned(),
            };
        }

        ParsedRelease {
            media_title: title.to_owned(),
            quality: Some("ok".to_owned()),
            release_group: None,
            properties: Vec::new(),
            raw: title.to_owned(),
        }
    }

    fn match_release(release: &ReleaseEntry, library: &[MediaItem]) -> MatchResult {
        let parsed = Self::parse_release(&release.title);
        if release.title == "__BAD_MATCH_ID__" {
            return MatchResult {
                decision: MatchDecision::Matched,
                matched_item: Some(999_999),
                reason: "bogus id".to_owned(),
                parsed,
            };
        }
        let matched = library.first().map(|m| m.id);
        MatchResult {
            decision: if matched.is_some() {
                MatchDecision::Matched
            } else {
                MatchDecision::NoMatch
            },
            matched_item: matched,
            reason: "test".to_owned(),
            parsed,
        }
    }

    fn evaluate(
        _release: &ReleaseEntry,
        _parsed: &ParsedRelease,
        _item: &MediaItem,
        _existing: &[FileInfo],
    ) -> Verdict {
        Verdict {
            action: Action::Skip,
            reason: "sandbox test".to_owned(),
        }
    }
}

export_plugin!(SandboxTestPlugin);
