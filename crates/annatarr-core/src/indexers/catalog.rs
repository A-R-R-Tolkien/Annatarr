//! Only evaluated data crosses the boundary between Pkl authors and the daemon.
use crate::config::DefinitionsConfig;
use crate::secrets::{SecretString, resolve_secret};
pub use annatarr_registry::indexers::Preset;
use annatarr_registry::indexers::{self, Bundle};
use anyhow::{Context, Result, bail, ensure};
use std::{collections::BTreeMap, io::Write, path::Path};

const EMBEDDED: &[u8] = include_bytes!("../../../../indexers/catalog.cbor.zst");
const INSTALLED: &str = "catalog.indexers.signed";

fn pinned(cfg: &DefinitionsConfig) -> Result<Option<SecretString>> {
    let key = resolve_secret(
        "definitions.pinned_key",
        cfg.pinned_key_env.as_deref(),
        cfg.pinned_key_file.as_deref(),
    )?;
    ensure!(
        cfg.source.is_none() || key.is_some(),
        "configure a pinned indexer verification key"
    );
    Ok(key)
}

pub(super) fn is_bundle(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.ends_with(".indexers.json") || s.ends_with(".indexers.signed"))
}

pub(super) fn load(cfg: &DefinitionsConfig) -> Result<Vec<Preset>> {
    let key = pinned(cfg)?;
    collect(cfg, key.as_ref().map(SecretString::expose), None)
}

// Signed providers may override the baked-in defaults. Two external catalogs
// may never claim the same ID, regardless of directory enumeration order.
fn collect(
    cfg: &DefinitionsConfig,
    key: Option<&str>,
    candidate: Option<Bundle>,
) -> Result<Vec<Preset>> {
    let mut presets: BTreeMap<_, _> = Bundle::embedded(EMBEDDED)?
        .indexers
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();
    let mut external = BTreeMap::new();
    let mut add = |bundle: Bundle, signed: bool| -> Result<()> {
        for p in bundle.indexers {
            ensure!(
                (signed || !presets.contains_key(&p.id)) && !external.contains_key(&p.id),
                "duplicate indexer definition '{}'",
                p.id
            );
            external.insert(p.id.clone(), p);
        }
        Ok(())
    };
    if cfg.dir.try_exists()? {
        for entry in std::fs::read_dir(&cfg.dir)? {
            let path = entry?.path();
            if !is_bundle(&path) || (candidate.is_some() && path == cfg.dir.join(INSTALLED)) {
                continue;
            }
            let data = indexers::read(&path)?;
            let signed = path.extension().is_some_and(|ext| ext == "signed");
            let bundle = if signed {
                let fallback_key = if key.is_none() {
                    indexers::official_public_key()
                } else {
                    None
                };
                let effective_key = key
                    .or(fallback_key.as_deref())
                    .context("signed indexer catalog requires a pinned key")?;
                Bundle::verify(&data, effective_key)
                    .with_context(|| format!("untrusted indexer catalog {}", path.display()))?
            } else {
                ensure!(
                    key.is_none(),
                    "unsigned catalog {} is disabled when a verification key is pinned",
                    path.display()
                );
                let bundle: Bundle = serde_json::from_slice(&data)
                    .with_context(|| format!("invalid indexer bundle {}", path.display()))?;
                bundle.validate()?;
                bundle
            };
            add(bundle, signed)?;
        }
    }
    if let Some(bundle) = candidate {
        add(bundle, true)?;
    }
    presets.extend(external);
    Ok(presets.into_values().collect())
}

/// Install a signed snapshot from an offline file, a registry source config,
/// or the configured HTTPS URL. All checks run before atomic replacement.
/// Readers always see a complete file.
pub async fn update(
    cfg: &DefinitionsConfig,
    file: Option<&Path>,
    source: Option<&Path>,
) -> Result<u64> {
    if file.is_some() && source.is_some() {
        bail!("--file and --source cannot be used together");
    }
    let (data, verify_key) = if let Some(path) = file {
        let key =
            pinned(cfg)?.context("set definitions.pinned_key_file or definitions.pinned_key_env")?;
        (indexers::read(path)?, key.expose().to_owned())
    } else if source.is_some() || cfg.source.is_none() {
        let registry = indexers::IndexerRegistry::open(source)?;
        let bytes = registry.fetch_signed().await?;
        (bytes, registry.public_key_hex())
    } else {
        let key =
            pinned(cfg)?.context("set definitions.pinned_key_file or definitions.pinned_key_env")?;
        let url = cfg
            .source
            .as_deref()
            .context("set definitions.source or use --file")?;
        (indexers::download(url).await?, key.expose().to_owned())
    };
    let bundle = Bundle::verify(&data, &verify_key)?;
    let revision = bundle.revision;
    std::fs::create_dir_all(&cfg.dir)?;
    let lock = std::fs::File::open(&cfg.dir)?;
    lock.try_lock()
        .context("another catalog update is running")?;
    let path = cfg.dir.join(INSTALLED);
    collect(cfg, Some(&verify_key), Some(bundle))?;
    if path.try_exists()? {
        let old = indexers::read(&path)?;
        if data == old {
            return Ok(revision);
        }
        let previous = Bundle::verify(&old, &verify_key)?;
        ensure!(
            revision > previous.revision,
            "indexer catalog revision must exceed {}",
            previous.revision
        );
    }
    let mut temp = tempfile::NamedTempFile::new_in(&cfg.dir)?;
    temp.write_all(&data)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(revision)
}

/// Expand references before normal config deserialization so omitted fields
/// inherit defaults while explicit instance names and polling settings survive.
pub(crate) fn resolve(config: &mut toml::Table) -> Result<()> {
    let definitions: DefinitionsConfig = config
        .get("definitions")
        .cloned()
        .map(toml::Value::try_into)
        .transpose()?
        .unwrap_or_default();
    let Some(entries) = config
        .get_mut("indexers")
        .and_then(toml::Value::as_array_mut)
    else {
        return Ok(());
    };
    if !entries
        .iter()
        .any(|entry| entry.get("definition").is_some())
    {
        return Ok(());
    }
    let presets = load(&definitions)?;
    for entry in entries.iter_mut().filter_map(toml::Value::as_table_mut) {
        let Some(reference) = entry.remove("definition") else {
            continue;
        };
        let id = reference
            .as_str()
            .context("indexer definition must be a string")?;
        let preset = presets
            .iter()
            .find(|p| p.id == id)
            .with_context(|| format!("unknown indexer definition '{id}'"))?;
        if let Some(kind) = entry.get("kind") {
            ensure!(
                kind.as_str() == Some(&preset.kind),
                "kind conflicts with indexer definition '{id}'"
            );
        }
        entry.insert("kind".into(), preset.kind.clone().into());
        entry
            .entry("name")
            .or_insert_with(|| preset.name.clone().into());
        entry
            .entry("poll_interval_secs")
            .or_insert_with(|| i64::from(preset.poll_interval_secs).into());
        if let Some(endpoint) = &preset.endpoint {
            entry
                .entry("url")
                .or_insert_with(|| endpoint.clone().into());
        }
        ensure!(
            entry.contains_key("url"),
            "indexer definition '{id}' requires a url"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db::Database, indexers::reload_definitions};

    #[test]
    fn resolve_toml() -> Result<()> {
        let config = Config::from_toml_str(
            r#"
        [[indexers]]
        definition = "nzbgeek"
        api_key_env = "GEEK_KEY"
        poll_interval_secs = 1800
        [[indexers]]
        definition = "torznab"
        name = "Tracker"
        url = "https://example.org/api"
        [[indexers]]
        name = "Manual"
        kind = "newznab"
        url = "https://example.net/api"
        "#,
        )?;
        let geek = &config.indexers[0];
        assert_eq!(geek.name, "NZBGeek");
        assert_eq!(geek.url, "https://api.nzbgeek.info/api");
        assert_eq!(geek.kind, "newznab");
        assert_eq!(geek.poll_interval_secs, 1800);
        assert_eq!(geek.api_key_env.as_deref(), Some("GEEK_KEY"));
        assert_eq!(config.indexers[1].kind, "torznab");
        assert_eq!(config.indexers[1].name, "Tracker");
        assert_eq!(config.indexers[2].url, "https://example.net/api");
        for entry in [
            r#"definition="unknown""#,
            r#"definition="torznab""#,
            "definition='nzbgeek'\nkind='torznab'",
            "definition='nzbgeek'\napi_key='secret'",
        ] {
            assert!(Config::from_toml_str(&format!("[[indexers]]\n{entry}")).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn reload_is_validated_and_removes_disappearing_presets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("custom.indexers.json");
        let mut bundle = serde_json::json!({"schema":1,"indexers":[{
           "id":"custom","name":"My Provider","kind":"newznab","endpoint":"https://example.org/api",
           "poll_interval_secs":1234,"version":"1"
        }]});
        let save = |data: &serde_json::Value| std::fs::write(&file, data.to_string());
        save(&bundle)?;
        let cfg = Config::from_toml_str(&format!(
            "[definitions]\ndir='{}'\n[[indexers]]\ndefinition='custom'",
            dir.path().display()
        ))?;
        assert_eq!(cfg.indexers[0].poll_interval_secs, 1234);
        let db = Database::open_in_memory().await?;
        reload_definitions(&db, &cfg).await?;
        let count = db.indexer_presets().await?.len();
        assert_eq!(count, 4);
        for (key, value) in [
            ("id", "nzbgeek"),
            ("kind", "other"),
            ("api_key", "forbidden"),
            ("endpoint", "http://example.org"),
            ("endpoint", "https://user:pass@example.org"),
            ("endpoint", "https://example.org/?apikey=secret"),
        ] {
            let mut bad = bundle.clone();
            bad["indexers"][0][key] = value.into();
            save(&bad)?;
            assert!(reload_definitions(&db, &cfg).await.is_err());
            assert_eq!(db.indexer_presets().await?.len(), count);
        }
        bundle["indexers"][0]["version"] = "2".into();
        save(&bundle)?;
        let rows = reload_definitions(&db, &cfg).await?;
        let row = rows.iter().find(|r| r.name == "preset:custom").unwrap();
        assert_eq!(row.previous_version.as_deref(), Some("1"));
        assert_eq!(row.version, "2");
        std::fs::remove_file(&file)?;
        reload_definitions(&db, &cfg).await?;
        assert_eq!(db.indexer_presets().await?.len(), count - 1);
        Ok(())
    }
    #[tokio::test]
    async fn signed_updates_are_atomic_and_revision_checked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("incoming");
        let pin = dir.path().join("public.hex");
        let mut cfg = DefinitionsConfig {
            dir: dir.path().join("installed"),
            ..Default::default()
        };
        let mut bundle = Bundle::embedded(EMBEDDED)?;
        bundle.indexers[0].poll_interval_secs = 777;
        let sign = |b: &Bundle| b.sign(&"03".repeat(32));
        let (first, key) = sign(&bundle)?;
        std::fs::write(&path, &first)?;
        assert!(update(&cfg, Some(&path), None).await.is_err());
        std::fs::write(&pin, key)?;
        cfg.pinned_key_file = Some(pin.clone());
        assert_eq!(update(&cfg, Some(&path), None).await?, 1);
        assert_eq!(update(&cfg, Some(&path), None).await?, 1);
        assert!(load(&cfg)?.iter().any(|p| p.poll_interval_secs == 777));
        bundle.indexers[0].poll_interval_secs = 888;
        std::fs::write(&path, sign(&bundle)?.0)?;
        assert!(update(&cfg, Some(&path), None).await.is_err());
        bundle.revision = 2;
        let (second, _) = sign(&bundle)?;
        std::fs::write(&path, &second)?;
        assert_eq!(update(&cfg, Some(&path), None).await?, 2);
        std::fs::write(&path, &first)?;
        assert!(update(&cfg, Some(&path), None).await.is_err());
        std::fs::write(&path, b"corrupted")?;
        assert!(update(&cfg, Some(&path), None).await.is_err());
        assert_eq!(std::fs::read(cfg.dir.join(INSTALLED))?, second);
        let raw = format!(
            "[definitions]\ndir='{}'\npinned_key_file='{}'\n[[indexers]]\ndefinition='{}'",
            cfg.dir.display(),
            pin.display(),
            bundle.indexers[0].id
        );
        assert_eq!(
            Config::from_toml_str(&raw)?.indexers[0].poll_interval_secs,
            888
        );
        std::fs::write(
            cfg.dir.join("extra.indexers.json"),
            r#"{"schema":1,"indexers":[]}"#,
        )?;
        assert!(load(&cfg).is_err());
        Ok(())
    }
}
