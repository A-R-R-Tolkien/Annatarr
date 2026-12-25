//! Distribution format for Pkl-authored indexer catalogs.
use super::{MAX_CATALOG, Source, decode_key, detected, read_file, read_response, repository_client};
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{SigningKey, VerifyingKey};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

const CONTEXT: &[u8] = b"annatarr/indexer-catalog/v1\0";
const OFFICIAL_SOURCE_TOML: &str = include_str!("../../../config/indexer-source.toml");
const INSTALLED_FILE: &str = "catalog.indexers.signed";

/// Returns the pinned public key from `ANNATARR_INDEXER_PUBLIC_KEY` or the
/// embedded `config/indexer-source.toml`, if non-empty.
pub fn official_public_key() -> Option<String> {
    if let Ok(val) = env::var("ANNATARR_INDEXER_PUBLIC_KEY") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let source: Source = toml::from_str(OFFICIAL_SOURCE_TOML).ok()?;
    let trimmed = source.public_key.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub struct IndexerRegistry {
    directory: Option<PathBuf>,
    repository: String,
    branch: String,
    token: Option<String>,
    client: reqwest::Client,
    key_hex: String,
    #[allow(dead_code)]
    key: VerifyingKey,
}

impl IndexerRegistry {
    pub fn open(config: Option<&Path>) -> Result<Self> {
        let source: Source = toml::from_str(&match config {
            Some(path) => fs::read_to_string(path)?,
            None => OFFICIAL_SOURCE_TOML.to_owned(),
        })?;
        let repo = if source.detect_repository {
            detected()
        } else {
            None
        }
        .unwrap_or(source.repository);
        let valid = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        ensure!(
            repo.split('/').count() == 2 && repo.split('/').all(valid) && valid(&source.branch),
            "Invalid repository"
        );
        let base = format!("https://raw.githubusercontent.com/{repo}/{}", source.branch);
        let value = env::var("ANNATARR_INDEXER_PUBLIC_KEY").unwrap_or(source.public_key);
        ensure!(
            !value.trim().is_empty(),
            "Pin ANNATARR_INDEXER_PUBLIC_KEY or set public_key in the trusted source file before checking {base}"
        );
        let key_hex = value.trim().to_owned();
        let key = VerifyingKey::from_bytes(&decode_key(&key_hex)?)?;
        let client = repository_client()?;
        Ok(Self {
            directory: source.directory,
            repository: repo,
            branch: source.branch,
            token: env::var("ANNATARR_INDEXER_READ_TOKEN")
                .ok()
                .filter(|s| !s.is_empty()),
            client,
            key_hex,
            key,
        })
    }

    fn request(&self, path: &str) -> reqwest::RequestBuilder {
        let repo = &self.repository;
        let branch = &self.branch;
        if let Some(token) = &self.token {
            self.client
                .get(format!(
                    "https://api.github.com/repos/{repo}/contents/{path}?ref={branch}"
                ))
                .header(reqwest::header::ACCEPT, "application/vnd.github.raw+json")
                .bearer_auth(token)
        } else {
            self.client.get(format!(
                "https://raw.githubusercontent.com/{repo}/{branch}/{path}"
            ))
        }
    }

    pub fn public_key_hex(&self) -> String {
        self.key_hex.clone()
    }

    pub async fn fetch_signed(&self) -> Result<Vec<u8>> {
        if let Some(dir) = &self.directory {
            let path = dir.join(INSTALLED_FILE);
            read(&path)
        } else {
            read_response(self.request(INSTALLED_FILE), MAX_CATALOG).await
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub endpoint: Option<String>,
    pub poll_interval_secs: u32,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    #[serde(default)]
    pub revision: u64,
    schema: u32,
    pub indexers: Vec<Preset>,
}

impl Preset {
    fn validate(&self) -> Result<()> {
        let id = &self.id;
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && !id.starts_with('-')
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !matches!(id.as_str(), "rss" | "sabnzbd" | "qbittorrent"),
            "invalid indexer definition ID"
        );
        ensure!(
            matches!(self.kind.as_str(), "newznab" | "torznab"),
            "unsupported adapter for {id}"
        );
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 100
                && !self.name.contains(char::is_control)
                && !matches!(self.name.as_str(), "SABnzbd" | "qBittorrent")
                && !self.version.trim().is_empty()
                && !self.version.contains(char::is_control)
                && (1..=86400).contains(&self.poll_interval_secs),
            "invalid metadata for {id}"
        );
        if let Some(raw) = &self.endpoint {
            let url = Url::parse(raw).with_context(|| format!("invalid endpoint for {id}"))?;
            ensure!(
                raw.len() <= 2048
                    && url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "expected an HTTPS endpoint without credentials, query or fragment for {id}"
            );
        }
        Ok(())
    }
}

impl Bundle {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == 1,
            "unsupported indexer bundle schema {}",
            self.schema
        );
        let mut ids = BTreeSet::new();
        for preset in &self.indexers {
            preset.validate()?;
            ensure!(
                ids.insert(&preset.id),
                "duplicate indexer definition '{}'",
                preset.id
            );
        }
        Ok(())
    }

    pub fn embedded(bytes: &[u8]) -> Result<Self> {
        let bundle: Self = super::decompress(bytes)?;
        bundle.validate()?;
        Ok(bundle)
    }

    pub fn pack(&self) -> Result<Vec<u8>> {
        self.validate()?;
        super::compress(self)
    }

    pub fn sign(&self, seed: &str) -> Result<(Vec<u8>, String)> {
        self.validate()?;
        ensure!(
            self.revision > 0,
            "signed catalogs require a positive revision"
        );
        let key = SigningKey::from_bytes(&decode_key(seed)?);
        Ok((
            super::sign(CONTEXT, self, &key)?,
            hex::encode(key.verifying_key().as_bytes()),
        ))
    }

    pub fn verify(bytes: &[u8], public_key: &str) -> Result<Self> {
        let key = VerifyingKey::from_bytes(&decode_key(public_key)?)?;
        let bundle: Self = super::verify_signed(CONTEXT, bytes, &key)?;
        ensure!(bundle.revision > 0, "missing catalog revision");
        bundle.validate()?;
        Ok(bundle)
    }
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
    read_file(path, MAX_CATALOG).with_context(|| format!("reading {}", path.display()))
}
pub async fn download(source: &str) -> Result<Vec<u8>> {
    let url = Url::parse(source)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "expected HTTPS catalog URL without credentials or fragment"
    );
    read_response(repository_client()?.get(url), MAX_CATALOG).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_catalog_is_typed_and_authenticated() -> Result<()> {
        let bundle = Bundle {
            revision: 1,
            schema: 1,
            indexers: vec![],
        };
        let (mut signed, key) = bundle.sign(&"01".repeat(32))?;
        assert_eq!(Bundle::verify(&signed, &key)?.revision, 1);
        let (_, wrong) = bundle.sign(&"02".repeat(32))?;
        assert!(Bundle::verify(&signed, &wrong).is_err());
        assert!(Bundle::verify(&signed[..32], &key).is_err());
        let signer = SigningKey::from_bytes(&[1; 32]);
        let plugin = super::super::sign(super::super::CONTEXT, &bundle, &signer)?;
        assert!(Bundle::verify(&plugin, &key).is_err());
        assert!(super::super::verify(&signed, &signer.verifying_key()).is_err());
        signed[CONTEXT.len()] ^= 1;
        assert!(Bundle::verify(&signed, &key).is_err());
        assert!(Bundle::verify(&bundle.pack()?, &key).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn refuses_http_before_request() {
        assert!(download("http://example.org/catalog").await.is_err());
    }

    #[test]
    fn default_indexer_source_is_independent_of_app_checkout() {
        let source: Source = toml::from_str(OFFICIAL_SOURCE_TOML).unwrap();
        assert!(!source.detect_repository);
        assert_eq!(source.repository, "A-R-R-Tolkien/annatarr-indexers");
        assert_eq!(source.branch, "indexer-updates");
        assert!(source.directory.is_none());
    }

    #[test]
    fn github_requests_use_the_indexer_repository() {
        let key = SigningKey::from_bytes(&[1; 32]).verifying_key();
        let mut registry = IndexerRegistry {
            directory: None,
            repository: "A-R-R-Tolkien/annatarr-indexers".into(),
            branch: "indexer-updates".into(),
            token: None,
            client: reqwest::Client::new(),
            key_hex: hex::encode(key.as_bytes()),
            key,
        };
        let request = registry.request(INSTALLED_FILE).build().unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://raw.githubusercontent.com/A-R-R-Tolkien/annatarr-indexers/indexer-updates/catalog.indexers.signed"
        );
        assert!(!request.headers().contains_key("authorization"));
        registry.token = Some("test-only".into());
        let request = registry.request(INSTALLED_FILE).build().unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://api.github.com/repos/A-R-R-Tolkien/annatarr-indexers/contents/catalog.indexers.signed?ref=indexer-updates"
        );
        assert_eq!(request.headers()["authorization"], "Bearer test-only");
    }

    #[tokio::test]
    async fn local_directory_source_fetches_and_verifies_signed_catalog() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dist = tmp.path().join("dist");
        fs::create_dir_all(&dist)?;
        let bundle = Bundle {
            revision: 3,
            schema: 1,
            indexers: vec![Preset {
                id: "nzbgeek".into(),
                name: "NZBGeek".into(),
                kind: "newznab".into(),
                endpoint: Some("https://api.nzbgeek.info/api".into()),
                poll_interval_secs: 900,
                version: "1.0.0".into(),
            }],
        };
        let (signed, pubkey) = bundle.sign(&"07".repeat(32))?;
        fs::write(dist.join(INSTALLED_FILE), &signed)?;
        let source_path = tmp.path().join("indexer-source.toml");
        fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-indexers\"\nbranch = \"indexer-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                dist.display()
            ),
        )?;
        let registry = IndexerRegistry::open(Some(&source_path))?;
        let fetched = registry.fetch_signed().await?;
        let verified = Bundle::verify(&fetched, &registry.public_key_hex())?;
        assert_eq!(verified.revision, 3);
        assert_eq!(verified.indexers.len(), 1);
        assert_eq!(verified.indexers[0].id, "nzbgeek");
        Ok(())
    }
}
