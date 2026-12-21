use annatarr_plugin_sdk::{FieldDef, MediaSchema};
pub const QUALITIES: &[(&str, u32)] = &[
    ("720p-webdl", 10),
    ("720p-bluray", 20),
    ("1080p-webdl", 30),
    ("1080p-bluray", 40),
    ("2160p-webdl", 50),
    ("2160p-bluray", 60),
    ("2160p-remux", 70),
];
pub const PROVIDERS: &[&str] = &["tmdb", "radarr", "custom"];
pub const UI: &str = r#"{
  "icon": "film",
  "library": {
    "badges": [
      "runtime",
      "quality_cutoff"
    ],
    "columns": [
      "year",
      "runtime",
      "release_date",
      "quality_cutoff"
    ],
    "layout": "poster_grid",
    "subtitle": "year"
  },
  "sections": [
    {
      "component": "metadata_panel",
      "fields": [
        "year",
        "runtime",
        "overview"
      ]
    }
  ]
}"#;
pub fn describe() -> MediaSchema {
    MediaSchema {
        media_type: "movie".into(),
        display_name: "Movies".into(),
        fields: vec![
            FieldDef {
                name: "match_candidates".into(),
                label: "Search results".into(),
                kind: "strings".into(),
                required: false,
                searchable: false,
                group: None,
                widget: None,
            },
            FieldDef {
                name: "poster_path".into(),
                label: "TMDB poster path".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("Artwork".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "year".into(),
                label: "Year".into(),
                kind: "int".into(),
                required: true,
                searchable: true,
                group: Some("Details".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "tmdb_id".into(),
                label: "TMDB ID".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Identifiers".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "imdb_id".into(),
                label: "IMDb ID".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Identifiers".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "runtime".into(),
                label: "Runtime (min)".into(),
                kind: "int".into(),
                required: false,
                searchable: false,
                group: Some("Details".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "release_date".into(),
                label: "Release Date".into(),
                kind: "date".into(),
                required: false,
                searchable: false,
                group: Some("Details".into()),
                widget: Some("date".into()),
            },
            FieldDef {
                name: "overview".into(),
                label: "Overview".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("Details".into()),
                widget: Some("textarea".into()),
            },
            FieldDef {
                name: "quality_cutoff".into(),
                label: "Quality Cutoff".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("Quality".into()),
                widget: Some("select".into()),
            },
        ],
        qualities: super::schema_common::qualities(QUALITIES),
    }
}
