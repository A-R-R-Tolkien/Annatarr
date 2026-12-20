//! Closed set of host-rendered components and non-secret plugin preferences.
use super::MediaSchema;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type Preferences = BTreeMap<String, String>;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    pub icon: String,
    pub library: Library,
    pub sections: Vec<Section>,
}
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Library {
    pub layout: String,
    pub columns: Vec<String>,
    pub badges: Vec<String>,
    pub subtitle: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub component: String,
    #[serde(default)]
    pub fields: Vec<String>,
    pub entity: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setting {
    pub name: String,
    pub label: String,
    #[serde(default)]
    pub help: String,
    pub kind: String,
    pub initial: String,
    #[serde(default)]
    pub options: Vec<String>,
}
impl Setting {
    pub fn accepts(&self, value: &str) -> bool {
        match self.kind.as_str() {
            "toggle" => matches!(value, "true" | "false"),
            "select" => self.options.iter().any(|v| v == value),
            _ => false,
        }
    }
}

impl MediaSchema {
    pub fn validate_presentation(&self) -> Result<()> {
        let ui = &self.ui;
        let library = &ui.library;
        ensure!(
            matches!(
                ui.icon.as_str(),
                "" | "tv" | "film" | "music" | "book" | "library"
            ),
            "unknown navigation icon"
        );
        ensure!(
            matches!(
                library.layout.as_str(),
                "" | "data_table" | "poster_grid" | "cover_grid"
            ),
            "unknown library layout"
        );
        ensure!(
            ui.sections.len() <= 16 && library.columns.len() <= 32 && library.badges.len() <= 8,
            "too many layout elements"
        );
        let validate_fields = |fields: &[String]| -> Result<()> {
            let mut seen = BTreeSet::new();
            for key in fields {
                ensure!(
                    seen.insert(key) && self.fields.iter().any(|f| &f.name == key),
                    "invalid or repeated layout field {key}"
                );
            }
            Ok(())
        };
        validate_fields(&library.columns)?;
        validate_fields(&library.badges)?;
        if let Some(key) = &library.subtitle {
            validate_fields(std::slice::from_ref(key))?;
        }
        let mut hierarchy_section = false;
        for section in &ui.sections {
            match section.component.as_str() {
                "metadata_panel" => {
                    ensure!(
                        section.fields.len() <= 32 && section.entity.is_none(),
                        "invalid metadata panel"
                    );
                    validate_fields(&section.fields)?;
                }
                "accordion" | "data_table" => {
                    ensure!(
                        !hierarchy_section
                            && !self.hierarchy.is_empty()
                            && section.fields.is_empty(),
                        "invalid hierarchy section"
                    );
                    ensure!(
                        section
                            .entity
                            .as_ref()
                            .is_none_or(|k| self.hierarchy.contains(k)),
                        "unknown section entity"
                    );
                    hierarchy_section = true;
                }
                _ => anyhow::bail!("unsupported component"),
            }
        }
        ensure!(self.settings.len() <= 32, "too many settings");
        let mut names = BTreeSet::new();
        for s in &self.settings {
            ensure!(
                names.insert(&s.name)
                    && !s.name.is_empty()
                    && s.name.len() <= 64
                    && s.name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && !s.name.starts_with('_'),
                "invalid or repeated setting name"
            );
            ensure!(
                !s.label.trim().is_empty()
                    && s.label.len() <= 128
                    && s.help.len() <= 512
                    && s.options.len() <= 128
                    && s.options.iter().all(|x| !x.is_empty() && x.len() <= 128)
                    && s.accepts(&s.initial),
                "invalid setting {}",
                s.name
            );
        }
        Ok(())
    }

    pub fn preferences(&self, overrides: &Preferences) -> Result<Preferences> {
        let mut values: Preferences = self
            .settings
            .iter()
            .map(|s| (s.name.clone(), s.initial.clone()))
            .collect();
        for (key, value) in overrides {
            let setting = self
                .settings
                .iter()
                .find(|s| &s.name == key)
                .context("unknown plugin setting")?;
            ensure!(
                setting.accepts(value),
                "invalid value for plugin setting {key}"
            );
            values.insert(key.clone(), value.clone());
        }
        Ok(values)
    }
}
