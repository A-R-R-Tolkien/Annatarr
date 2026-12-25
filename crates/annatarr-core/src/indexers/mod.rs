//! Runtime indexer definition loading, hashing, and database synchronization.
//!
//! Indexer definitions are pure data stored on disk (`definitions.dir`) and
//! loaded/reloaded at runtime without rebuilding `annatarr`.

mod catalog;
pub(crate) use catalog::resolve;
pub use catalog::{Preset, update};

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::db::{Database, DefinitionRow};

#[derive(Debug, Deserialize)]
struct DefinitionFileHeader {
    name: Option<String>,
    kind: Option<String>,
    version: Option<String>,
    source: Option<String>,
}

/// Scans `definitions.dir` and configured Torznab/Newznab indexers, updating
/// the `definitions` table in SQLite.
pub async fn reload_definitions(db: &Database, cfg: &Config) -> Result<Vec<DefinitionRow>> {
    let dir: &Path = &cfg.definitions.dir;
    let presets = catalog::load(&cfg.definitions)?;
    tracing::debug!(
        dir = %dir.display(),
        configured_indexers = cfg.indexers.len(),
        "reloading indexer definitions"
    );
    // Sync built-in configured Torznab/Newznab indexers (standard APIs need no external definition file).
    for idx in &cfg.indexers {
        let digest = sha256_hex(format!("{}:{}:{}", idx.name, idx.kind, idx.url).as_bytes());
        db.upsert_definition(&idx.name, &idx.kind, "builtin", &digest, Some(&idx.url))
            .await?;
    }

    // Load data-driven definition files from `definitions.dir` on disk.
    if dir.exists() {
        for entry in std::fs::read_dir(dir)
            .with_context(|| format!("failed to read definitions dir '{}'", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() || catalog::is_bundle(&path) {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "toml" | "json" | "yaml" | "yml" | "wasm") {
                continue;
            }
            let bytes = std::fs::read(&path)
                .with_context(|| format!("failed to read definition '{}'", path.display()))?;
            let sha256 = sha256_hex(&bytes);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed")
                .to_owned();

            let (name, kind, version, source) = match ext.as_str() {
                "toml" => {
                    let parsed = DefinitionFileHeader::parse_toml_bytes(&bytes);
                    (
                        parsed.name.unwrap_or(stem),
                        parsed.kind.unwrap_or_else(|| "declarative".to_owned()),
                        parsed.version.unwrap_or_else(|| "0.1.0".to_owned()),
                        parsed.source,
                    )
                }
                "json" => {
                    let parsed: DefinitionFileHeader =
                        serde_json::from_slice(&bytes).unwrap_or(DefinitionFileHeader {
                            name: None,
                            kind: None,
                            version: None,
                            source: None,
                        });
                    (
                        parsed.name.unwrap_or(stem),
                        parsed.kind.unwrap_or_else(|| "declarative".to_owned()),
                        parsed.version.unwrap_or_else(|| "0.1.0".to_owned()),
                        parsed.source,
                    )
                }
                "wasm" => (stem, "plugin".to_owned(), "0.1.0".to_owned(), None),
                _ => (stem, "declarative".to_owned(), "0.1.0".to_owned(), None),
            };

            db.upsert_definition(&name, &kind, &version, &sha256, source.as_deref())
                .await?;
        }
    }

    db.sync_presets(&presets).await?;
    let defs = db.list_definitions().await?;
    tracing::info!(total = defs.len(), "loaded indexer definitions");
    Ok(defs)
}

impl DefinitionFileHeader {
    fn parse_toml_bytes(bytes: &[u8]) -> Self {
        let Ok(s) = std::str::from_utf8(bytes) else {
            return Self {
                name: None,
                kind: None,
                version: None,
                source: None,
            };
        };
        toml::from_str(s).unwrap_or(Self {
            name: None,
            kind: None,
            version: None,
            source: None,
        })
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}
