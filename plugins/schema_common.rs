use annatarr_plugin_sdk::QualityDef;

pub fn qualities(levels: &[(&str, u32)]) -> Vec<QualityDef> {
    levels
        .iter()
        .map(|&(label, rank)| QualityDef {
            label: label.into(),
            rank,
        })
        .collect()
}

pub fn settings(providers: &[&str], levels: &[(&str, u32)]) -> String {
    let cutoffs: Vec<_> = std::iter::once("none")
        .chain(levels.iter().map(|&(label, _)| label))
        .collect();
    serde_json::json!([
        {
            "help": "Used for manual metadata refreshes.",
            "initial": "tmdb",
            "kind": "select",
            "label": "Metadata provider",
            "name": "metadata_provider",
            "options": providers
        },
        {
            "help": "Applies when the item has no cutoff of its own.",
            "initial": "none",
            "kind": "select",
            "label": "Default quality cutoff",
            "name": "quality_cutoff",
            "options": cutoffs
        },
        {
            "help": "Enable higher quality replacements for existing files.",
            "initial": "true",
            "kind": "toggle",
            "label": "Allow quality upgrades",
            "name": "allow_upgrades",
            "options": []
        },
        {
            "help": "Used on the next metadata lookup.",
            "initial": "provider",
            "kind": "select",
            "label": "TMDB language",
            "name": "language",
            "options": [
                "provider",
                "en-US",
                "en-AU",
                "fr-FR",
                "de-DE",
                "es-ES",
                "ja-JP"
            ]
        }
    ])
    .to_string()
}
