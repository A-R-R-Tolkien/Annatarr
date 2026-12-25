//! Signed static plugin and indexer catalogs. The verification key is always local.
pub mod indexers;
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

const CONTEXT: &[u8] = b"annatarr/plugin-catalog/v1\0";
const MAX_CATALOG: usize = 4 << 20;
const MAX_WASM: usize = 64 << 20;
const MAX_CHUNK: usize = 256 << 10;

#[derive(Deserialize)]
struct Manifest {
    plugin: Metadata,
}
#[derive(Deserialize)]
struct Metadata {
    name: String,
    version: String,
    api: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub wasm_hash: String,
    manifest: String,
    chunks: Vec<String>,
}

pub fn digest(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

fn validate(name: &str, manifest: &str) -> Result<Metadata> {
    ensure!(
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "Invalid name"
    );
    let meta = toml::from_str::<Manifest>(manifest)?.plugin;
    ensure!(
        meta.name == name && meta.api == "0.2",
        "Invalid plugin or API for {name}"
    );
    semver::Version::parse(&meta.version)?;
    Ok(meta)
}

fn decode_key(value: &str) -> Result<[u8; 32]> {
    let mut key = [0; 32];
    hex::decode_to_slice(value.trim(), &mut key).context("Expected a 32-byte hex key")?;
    Ok(key)
}
fn compress<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    ciborium::into_writer(value, &mut raw)?;
    ensure!(raw.len() <= MAX_CATALOG, "Oversized catalog");
    Ok(zstd::bulk::compress(&raw, 1)?)
}
fn decompress<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let raw = zstd::bulk::decompress(bytes, MAX_CATALOG)?;
    let mut input = raw.as_slice();
    let value = ciborium::from_reader(&mut input)?;
    ensure!(input.is_empty(), "Trailing catalog data");
    Ok(value)
}
fn sign<T: Serialize + ?Sized>(
    context: &[u8],
    value: &T,
    key: &ed25519_dalek::SigningKey,
) -> Result<Vec<u8>> {
    use ed25519_dalek::Signer;
    let mut signed = context.to_vec();
    signed.extend(compress(value)?);
    signed.extend(key.sign(&signed).to_bytes());
    ensure!(signed.len() <= MAX_CATALOG, "Oversized signed catalog");
    Ok(signed)
}
fn verify_signed<T: serde::de::DeserializeOwned>(
    context: &[u8],
    bytes: &[u8],
    key: &VerifyingKey,
) -> Result<T> {
    ensure!(
        bytes.len() <= MAX_CATALOG
            && bytes.len() > context.len() + 64
            && bytes.starts_with(context),
        "Invalid catalog format"
    );
    let (signed, sig) = bytes.split_at(bytes.len() - 64);
    key.verify_strict(signed, &Signature::from_slice(sig)?)
        .context("Untrusted catalog signature")?;
    decompress(&signed[context.len()..])
}
fn verify(bytes: &[u8], key: &VerifyingKey) -> Result<Vec<Package>> {
    let packages: Vec<Package> = verify_signed(CONTEXT, bytes, key)?;
    for p in &packages {
        let meta = validate(&p.name, &p.manifest)?;
        ensure!(
            meta.version == p.version && !p.chunks.is_empty() && p.chunks.len() <= 4096,
            "Invalid package"
        );
        for hash in p.chunks.iter().chain([&p.wasm_hash]) {
            ensure!(
                hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid hash"
            );
        }
    }
    Ok(packages)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    repository: String,
    branch: String,
    public_key: String,
    #[serde(default)]
    detect_repository: bool,
    directory: Option<PathBuf>,
}
fn origin(raw: &str) -> Option<&str> {
    let path = raw
        .trim()
        .strip_prefix("https://github.com/")
        .or_else(|| raw.trim().strip_prefix("git@github.com:"))?;
    Some(path.strip_suffix(".git").unwrap_or(path))
}
fn detected() -> Option<String> {
    if let Ok(repo) = env::var("GITHUB_REPOSITORY") {
        return Some(repo);
    }
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    origin(std::str::from_utf8(&output.stdout).ok()?).map(str::to_owned)
}
const OFFICIAL_SOURCE_TOML: &str = include_str!("../../../config/plugin-source.toml");

fn official_verifying_key() -> Option<VerifyingKey> {
    let source: Source = toml::from_str(OFFICIAL_SOURCE_TOML).ok()?;
    let bytes = decode_key(&source.public_key).ok()?;
    VerifyingKey::from_bytes(&bytes).ok()
}

fn repository_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("annatarr-registry")
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?)
}

async fn read_response(request: reqwest::RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let mut response = request.send().await?.error_for_status()?;
    ensure!(
        response.status().is_success(),
        "Unexpected repository HTTP status {}",
        response.status()
    );
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= limit,
            "Oversized repository object"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= limit, "Oversized repository object");
    Ok(data)
}
pub struct Registry {
    directory: Option<PathBuf>,
    repository: String,
    branch: String,
    token: Option<String>,
    client: reqwest::Client,
    key: VerifyingKey,
}
impl Registry {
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
        let value = env::var("ANNATARR_PLUGIN_PUBLIC_KEY").unwrap_or(source.public_key);
        ensure!(
            !value.trim().is_empty(),
            "Pin ANNATARR_PLUGIN_PUBLIC_KEY or set public_key in the trusted source file before checking {base}"
        );
        let key = VerifyingKey::from_bytes(&decode_key(&value)?)?;
        let client = repository_client()?;
        Ok(Self {
            directory: source.directory,
            repository: repo,
            branch: source.branch,
            token: env::var("ANNATARR_PLUGIN_READ_TOKEN")
                .ok()
                .filter(|s| !s.is_empty()),
            client,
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
    async fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        if let Some(dir) = &self.directory {
            read_file(&dir.join(path), limit)
        } else {
            read_response(self.request(path), limit).await
        }
    }
    /// Returns `true` if this registry verifies catalogs against the built-in official key.
    pub fn is_official(&self) -> bool {
        official_verifying_key().is_some_and(|official| official == self.key)
    }

    pub async fn catalog(&self) -> Result<Vec<Package>> {
        verify(&self.read("catalog.signed", MAX_CATALOG).await?, &self.key)
    }

    /// Only manage our own symlink. Leave source trees and user-owned folders intact.
    pub async fn install(&self, name: &str, root: &Path) -> Result<PathBuf> {
        self.install_with_force(name, root, false).await
    }

    /// Same as [`install`], optionally allowing same-version/downgrade reinstalls in dev builds only.
    pub async fn install_with_force(
        &self,
        name: &str,
        root: &Path,
        force: bool,
    ) -> Result<PathBuf> {
        if force && !cfg!(debug_assertions) {
            bail!("Force plugin install is only allowed in dev builds");
        }
        let catalog = self.catalog().await?;
        let package = catalog
            .iter()
            .find(|p| p.name == name)
            .context("Plugin not listed")?;
        let active = root.join(name);
        if let Ok(metadata) = active.symlink_metadata() {
            ensure!(
                metadata.is_symlink(),
                "Refusing to replace {}",
                active.display()
            );
            let target = fs::read_link(&active)?;
            ensure!(
                target.parent() == Some(Path::new(".versions")),
                "Unmanaged symlink"
            );
            let current = if force {
                package.status(&active.join(filename(name))).ok() == Some("current")
            } else {
                package.status(&active.join(filename(name)))? == "current"
            };
            if current {
                return Ok(active.join(filename(name)));
            }
        }
        let cache = root.join(".chunks");
        let versions = root.join(".versions");
        fs::create_dir_all(&cache)?;
        fs::create_dir_all(&versions)?;
        let mut wasm = Vec::new();
        for hash in &package.chunks {
            let file = cache.join(hash);
            let bytes = if let Some(bytes) = fs::read(&file)
                .ok()
                .filter(|b| b.len() <= MAX_CHUNK && digest(b) == *hash)
            {
                bytes
            } else {
                let packed = self
                    .read(&format!("chunks/{hash}.zst"), MAX_CHUNK + 4096)
                    .await?;
                let bytes = zstd::bulk::decompress(&packed, MAX_CHUNK)?;
                ensure!(digest(&bytes) == *hash, "Invalid chunk");
                let tmp = tempfile::NamedTempFile::new_in(&cache)?;
                fs::write(tmp.path(), &bytes)?;
                tmp.persist(file)?;
                bytes
            };
            ensure!(wasm.len() + bytes.len() <= MAX_WASM, "Plugin too large");
            wasm.extend(bytes);
        }
        ensure!(
            digest(&wasm) == package.wasm_hash,
            "Plugin checksum mismatch"
        );
        let stage = tempfile::Builder::new()
            .prefix(&format!("{name}-{}-", package.version))
            .tempdir_in(&versions)?;
        fs::write(stage.path().join(filename(name)), wasm)?;
        fs::write(stage.path().join("plugin.toml"), &package.manifest)?;
        let linkdir = tempfile::tempdir_in(root)?;
        let link = linkdir.path().join("current");
        std::os::unix::fs::symlink(
            Path::new(".versions").join(stage.path().file_name().unwrap()),
            &link,
        )?;
        fs::rename(link, &active)?;
        let _ = stage.keep();
        let live: HashSet<&str> = catalog
            .iter()
            .flat_map(|p| p.chunks.iter().map(String::as_str))
            .collect();
        let _ = gc_cache_chunks(&cache, &live);
        Ok(active.join(filename(name)))
    }
}

fn gc_cache_chunks(cache: &Path, live: &HashSet<&str>) -> Result<usize> {
    let mut removed = 0usize;
    for entry in fs::read_dir(cache)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(hash) = name.to_str() else {
            continue;
        };
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !live.contains(hash) {
            fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn filename(name: &str) -> String {
    format!("{}.wasm", name.replace('-', "_"))
}

impl Package {
    /// Returns the signed `plugin.toml` manifest text bundled with this package.
    pub fn manifest(&self) -> &str {
        &self.manifest
    }

    pub fn status(&self, path: &Path) -> Result<&'static str> {
        if !path.try_exists()? {
            return Ok("missing");
        }
        let manifest = fs::read_to_string(path.with_file_name("plugin.toml"))?;
        let meta = validate(&self.name, &manifest)?;
        let installed = semver::Version::parse(&meta.version)?;
        let available = semver::Version::parse(&self.version)?;
        if installed > available {
            bail!("Refusing downgrade of {}", self.name);
        }
        if installed < available {
            return Ok("update available");
        }
        if manifest == self.manifest && digest(&fs::read(path)?) == self.wasm_hash {
            return Ok("current");
        }
        bail!(
            "{} differs at the same version. Bump the publisher version before updating",
            self.name
        )
    }
}

#[doc(hidden)]
pub fn write_signed_test_catalog(
    out_dir: &Path,
    packages: &[(&str, &str, &[u8])],
) -> Result<String> {
    use ed25519_dalek::SigningKey;

    let seed: [u8; 32] = *blake3::hash(b"annatarr-test-signing-key").as_bytes();
    let key = SigningKey::from_bytes(&seed);
    fs::create_dir_all(out_dir.join("chunks"))?;
    let mut entries = Vec::with_capacity(packages.len());
    for &(name, manifest, wasm) in packages {
        let meta = validate(name, manifest)?;
        ensure!(
            wasm.starts_with(b"\0asm\x0d\0\x01\0") && wasm.len() <= MAX_WASM,
            "Expected WASM component for {name}"
        );
        let mut chunks = Vec::new();
        for part in wasm.chunks(MAX_CHUNK) {
            let hash = digest(part);
            fs::write(
                out_dir.join(format!("chunks/{hash}.zst")),
                zstd::bulk::compress(part, 1)?,
            )?;
            chunks.push(hash);
        }
        entries.push(Package {
            name: name.to_owned(),
            version: meta.version,
            manifest: manifest.to_owned(),
            wasm_hash: digest(wasm),
            chunks,
        });
    }
    let signed = sign(CONTEXT, &entries, &key)?;
    fs::write(out_dir.join("catalog.signed"), signed)?;
    Ok(hex::encode(key.verifying_key().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_source_is_independent_of_app_checkout() {
        let source: Source =
            toml::from_str(include_str!("../../../config/plugin-source.toml")).unwrap();
        assert!(!source.detect_repository);
        assert_eq!(source.repository, "A-R-R-Tolkien/annatarr-plugins");
        assert_eq!(source.branch, "plugin-updates");
        assert!(source.directory.is_none());
    }

    #[test]
    fn github_requests_use_the_plugin_repository() {
        let mut registry = Registry {
            directory: None,
            repository: "A-R-R-Tolkien/annatarr-plugins".into(),
            branch: "plugin-updates".into(),
            token: None,
            client: reqwest::Client::new(),
            key: ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key(),
        };
        let request = registry.request("catalog.signed").build().unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://raw.githubusercontent.com/A-R-R-Tolkien/annatarr-plugins/plugin-updates/catalog.signed"
        );
        assert!(!request.headers().contains_key("authorization"));
        registry.token = Some("test-only".into());
        let request = registry.request("catalog.signed").build().unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://api.github.com/repos/A-R-R-Tolkien/annatarr-plugins/contents/catalog.signed?ref=plugin-updates"
        );
        assert_eq!(request.headers()["authorization"], "Bearer test-only");
    }

    #[tokio::test]
    async fn install_garbage_collects_orphaned_cache_chunks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dist = tmp.path().join("dist");
        let installed = tmp.path().join("installed");
        let wasm_v1 = [b"\0asm\x0d\0\x01\0".as_slice(), b"one"].concat();
        let wasm_v2 = [b"\0asm\x0d\0\x01\0".as_slice(), b"two"].concat();
        let v1_hash = digest(&wasm_v1);
        let v2_hash = digest(&wasm_v2);

        let pubkey = write_signed_test_catalog(
            &dist,
            &[(
                "test",
                "[plugin]\nname='test'\napi='0.2'\nversion='0.1.0'\n",
                &wasm_v1,
            )],
        )?;
        let source_path = tmp.path().join("source.toml");
        fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-plugins\"\nbranch = \"plugin-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                dist.display()
            ),
        )?;
        let registry = Registry::open(Some(&source_path))?;

        registry.install("test", &installed).await?;
        let cache = installed.join(".chunks");
        assert!(cache.join(&v1_hash).exists());

        write_signed_test_catalog(
            &dist,
            &[(
                "test",
                "[plugin]\nname='test'\napi='0.2'\nversion='0.2.0'\n",
                &wasm_v2,
            )],
        )?;
        registry.install("test", &installed).await?;
        assert!(!cache.join(&v1_hash).exists());
        assert!(cache.join(&v2_hash).exists());
        Ok(())
    }

    #[tokio::test]
    async fn force_reinstall_same_version_allowed_only_in_dev_builds() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dist = tmp.path().join("dist");
        let installed = tmp.path().join("installed");
        let wasm_a = [b"\0asm\x0d\0\x01\0".as_slice(), b"alpha"].concat();
        let wasm_b = [b"\0asm\x0d\0\x01\0".as_slice(), b"beta"].concat();
        let manifest = "[plugin]\nname='test'\napi='0.2'\nversion='0.1.0'\n";

        let pubkey = write_signed_test_catalog(&dist, &[("test", manifest, &wasm_a)])?;
        let source_path = tmp.path().join("source.toml");
        fs::write(
            &source_path,
            format!(
                "repository = \"A-R-R-Tolkien/annatarr-plugins\"\nbranch = \"plugin-updates\"\npublic_key = \"{pubkey}\"\ndirectory = \"{}\"\n",
                dist.display()
            ),
        )?;
        let registry = Registry::open(Some(&source_path))?;

        let path = registry.install("test", &installed).await?;
        assert_eq!(fs::read(&path)?, wasm_a);

        write_signed_test_catalog(&dist, &[("test", manifest, &wasm_b)])?;
        let err = registry.install("test", &installed).await.unwrap_err();
        assert!(err.to_string().contains("differs at the same version"));

        if cfg!(debug_assertions) {
            let forced_path = registry
                .install_with_force("test", &installed, true)
                .await?;
            assert_eq!(fs::read(&forced_path)?, wasm_b);
        } else {
            assert!(
                registry
                    .install_with_force("test", &installed, true)
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn is_official_matches_builtin_verifying_key() -> Result<()> {
        if env::var("ANNATARR_PLUGIN_PUBLIC_KEY").is_err() {
            let official = Registry::open(None)?;
            assert!(official.is_official());
        }

        let tmp = tempfile::tempdir()?;
        let source_path = tmp.path().join("custom.toml");
        let custom_key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        fs::write(
            &source_path,
            format!(
                "repository = \"example/plugins\"\nbranch = \"main\"\npublic_key = \"{}\"\n",
                hex::encode(custom_key.to_bytes())
            ),
        )?;
        let custom = Registry::open(Some(&source_path))?;
        assert!(!custom.is_official());
        Ok(())
    }
}
