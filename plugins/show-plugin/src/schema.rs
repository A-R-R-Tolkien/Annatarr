use annatarr_plugin_sdk::{FieldDef, MediaSchema};
pub const QUALITIES: &[(&str, u32)] = &[
    ("480p-hdtv", 10),
    ("720p-hdtv", 20),
    ("720p-webdl", 30),
    ("1080p-hdtv", 40),
    ("1080p-webdl", 50),
    ("1080p-bluray", 60),
    ("2160p-webdl", 70),
    ("2160p-bluray", 80),
];
pub const PROVIDERS: &[&str] = &["tmdb", "sonarr", "tvmaze", "custom"];
pub const UI: &str = r#"{
  "icon": "tv",
  "library": {
    "badges": [
      "status",
      "quality_cutoff"
    ],
    "columns": [
      "status",
      "tvdb_id",
      "quality_cutoff"
    ],
    "layout": "poster_grid",
    "subtitle": "first_air_date"
  },
  "sections": [
    {
      "component": "metadata_panel",
      "fields": [
        "status",
        "first_air_date",
        "network",
        "genres",
        "overview",
        "tags",
        "notes"
      ]
    },
    {
      "component": "accordion",
      "entity": "season",
      "fields": []
    }
  ]
}"#;
pub fn describe() -> MediaSchema {
    MediaSchema {
        media_type: "show".into(),
        display_name: "TV Shows".into(),
        fields: vec![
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
                name: "tvmaze_id".into(),
                label: "TVMaze ID".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Identifiers".into()),
                widget: None,
            },
            FieldDef {
                name: "tmdb_id".into(),
                label: "TMDB ID".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Identifiers".into()),
                widget: None,
            },
            FieldDef {
                name: "overview".into(),
                label: "Overview".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("Metadata".into()),
                widget: Some("textarea".into()),
            },
            FieldDef {
                name: "first_air_date".into(),
                label: "First aired".into(),
                kind: "date".into(),
                required: false,
                searchable: false,
                group: Some("Metadata".into()),
                widget: Some("date".into()),
            },
            FieldDef {
                name: "genres".into(),
                label: "Genres".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Metadata".into()),
                widget: None,
            },
            FieldDef {
                name: "network".into(),
                label: "Network".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Metadata".into()),
                widget: None,
            },
            FieldDef {
                name: "entity_metadata".into(),
                label: "Entity metadata".into(),
                kind: "strings".into(),
                required: false,
                searchable: false,
                group: None,
                widget: None,
            },
            FieldDef {
                name: "season".into(),
                label: "Season".into(),
                kind: "int".into(),
                required: false,
                searchable: false,
                group: Some("Episode".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "episode".into(),
                label: "Episode".into(),
                kind: "int".into(),
                required: false,
                searchable: false,
                group: Some("Episode".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "air_date".into(),
                label: "Air Date".into(),
                kind: "date".into(),
                required: false,
                searchable: false,
                group: Some("Episode".into()),
                widget: Some("date".into()),
            },
            FieldDef {
                name: "tvdb_id".into(),
                label: "TVDB ID".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("Identifiers".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "status".into(),
                label: "Status".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("Tracking".into()),
                widget: Some("select".into()),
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
            FieldDef {
                name: "tags".into(),
                label: "Tags".into(),
                kind: "text".into(),
                required: false,
                searchable: true,
                group: Some("General".into()),
                widget: Some("text".into()),
            },
            FieldDef {
                name: "notes".into(),
                label: "Notes".into(),
                kind: "text".into(),
                required: false,
                searchable: false,
                group: Some("General".into()),
                widget: Some("textarea".into()),
            },
        ],
        qualities: super::schema_common::qualities(QUALITIES),
    }
}
