//! Sidecar/asset provider protocol, validation, host-computed file hashing,
//! safe sidecar writing, and bounded host-driven HTTP loop.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::lifecycle::Generation;
use super::*;
use crate::db::Database;
use crate::http::SafeHttpFetcher;

pub mod wire {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "sidecar-plugin",
        additional_derives: [serde::Serialize, serde::Deserialize],
    });
}

pub use wire::annatarr::plugin::types::{
    MediaItem as WitMediaItem, PropValue as WitPropValue, Property as WitProperty,
};
pub use wire::{
    AssetKind, ExistingSidecar, SidecarCapability, SidecarFile, SidecarHttpRequest,
    SidecarNeedMore, SidecarStep, SidecarTarget,
};

/// Maximum number of sidecar files returned in one call.
pub const MAX_SIDECAR_FILES: usize = 16;
/// Maximum byte size of a single returned sidecar file (4 MiB).
pub const MAX_SIDECAR_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Allowed subtitle file extensions in v1.
pub const ALLOWED_SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx"];
/// Allowed subtitle qualifier flags in v1.
pub const ALLOWED_SUBTITLE_FLAGS: &[&str] = &["forced", "hi", "sdh", "default"];

const HASH_CHUNK_BYTES: usize = 65_536;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Active sidecar provider registered on the runtime.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Provider {
    #[serde(skip)]
    pub(crate) generation: super::lifecycle::Generation,
    /// Declared types with at least one healthy media plugin in the registry.
    #[serde(default)]
    pub effective_media_types: Vec<String>,
    pub plugin: String,
    pub capability: SidecarCapability,
}

impl Provider {
    pub(crate) fn supports_subtitles(&self, media_type: &str) -> bool {
        self.effective_media_types.iter().any(|ty| ty == media_type)
            && self.capability.kinds.contains(&AssetKind::Subtitle)
    }
}

/// Outcome report for one library file sidecar fetch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SidecarFetchReport {
    pub file_id: i64,
    pub file_path: String,
    pub plugin: String,
    pub status: String,
    pub written_paths: Vec<String>,
    pub error: Option<String>,
}

/// Canonical string form for an [`AssetKind`].
pub fn asset_kind_str(kind: AssetKind) -> &'static str {
    match kind {
        AssetKind::Subtitle => "subtitle",
        AssetKind::Artwork => "artwork",
        AssetKind::Nfo => "nfo",
    }
}

/// Validates a plugin's exported [`SidecarCapability`].
pub fn validate_capability(cap: &SidecarCapability) -> Result<()> {
    ensure!(
        discovery::valid_key(&cap.id),
        "invalid sidecar capability id '{}'",
        cap.id
    );
    ensure!(
        !cap.title.trim().is_empty() && cap.title.len() <= 128,
        "invalid sidecar capability title"
    );
    ensure!(
        (1..=16).contains(&cap.media_types.len()),
        "sidecar capability must declare 1..=16 media types"
    );
    let mut seen_types = BTreeSet::new();
    for mt in &cap.media_types {
        ensure!(
            discovery::valid_key(mt) && seen_types.insert(mt.as_str()),
            "invalid or duplicate sidecar media type '{mt}'"
        );
    }
    ensure!(
        (1..=8).contains(&cap.kinds.len()),
        "sidecar capability must declare 1..=8 asset kinds"
    );
    Ok(())
}

/// Validates outbound HTTP requests requested by a sidecar plugin.
pub fn validate_requests(plugin: &str, need: &SidecarNeedMore) -> Result<()> {
    ensure!(
        need.state.len() <= MAX_STATE_BYTES,
        "plugin '{plugin}' sidecar state exceeds {MAX_STATE_BYTES} bytes"
    );
    ensure!(
        !need.requests.is_empty(),
        "plugin '{plugin}' emitted empty sidecar HTTP request batch"
    );
    for req in &need.requests {
        ensure!(
            matches!(req.method.as_str(), "GET" | "POST"),
            "plugin '{plugin}' requested unsupported HTTP method '{}'",
            req.method
        );
        if req.method == "GET" {
            ensure!(
                req.body.is_none(),
                "plugin '{plugin}' attached a request body to GET"
            );
        } else if let Some(body) = &req.body {
            ensure!(
                body.len() <= MAX_POST_BODY_BYTES,
                "plugin '{plugin}' POST body exceeds {MAX_POST_BODY_BYTES} bytes"
            );
        }
        ensure!(
            req.url.starts_with("https://"),
            "plugin '{plugin}' sidecar request URL must use https://"
        );
        ensure!(
            req.url.len() <= MAX_STRING_BYTES,
            "plugin '{plugin}' sidecar request URL exceeds {MAX_STRING_BYTES} bytes"
        );
        ensure!(
            req.headers.len() <= MAX_HEADERS_PER_REQ,
            "plugin '{plugin}' sidecar request has too many headers"
        );
        for (k, v) in &req.headers {
            ensure!(
                k.len() <= 256 && v.len() <= 4096,
                "plugin '{plugin}' sidecar request header exceeds bounds"
            );
        }
        ensure!(
            req.credentials.len() <= 8,
            "plugin '{plugin}' sidecar request has too many credentials"
        );
        for cred in &req.credentials {
            ensure!(
                !cred.is_empty() && cred.len() <= 128,
                "plugin '{plugin}' sidecar request has invalid credential name"
            );
        }
        if let Some(tok) = &req.session_bearer {
            ensure!(
                !tok.is_empty()
                    && tok.len() <= 4096
                    && !tok.contains('\r')
                    && !tok.contains('\n'),
                "plugin '{plugin}' sidecar request has invalid session bearer token"
            );
        }
        ensure!(
            req.cookies.len() <= 32,
            "plugin '{plugin}' sidecar request has too many cookies"
        );
        for (k, v) in &req.cookies {
            ensure!(
                !k.is_empty()
                    && k.len() <= 256
                    && v.len() <= 4096
                    && !k.contains('\r')
                    && !k.contains('\n')
                    && !k.contains(';')
                    && !k.contains('=')
                    && !v.contains('\r')
                    && !v.contains('\n')
                    && !v.contains(';'),
                "plugin '{plugin}' sidecar request has invalid cookie"
            );
        }
    }
    Ok(())
}

fn valid_language_tag(lang: &str) -> bool {
    (2..=12).contains(&lang.len())
        && lang
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !lang.starts_with('-')
        && !lang.ends_with('-')
}

/// Validates returned sidecar files before touching disk.
pub fn validate_files(files: &[SidecarFile]) -> Result<()> {
    ensure!(
        files.len() <= MAX_SIDECAR_FILES,
        "sidecar plugin returned too many files ({} > {MAX_SIDECAR_FILES})",
        files.len()
    );
    for f in files {
        ensure!(
            f.kind == AssetKind::Subtitle,
            "unsupported sidecar asset kind '{}' in v1",
            asset_kind_str(f.kind)
        );
        let ext = f.extension.to_ascii_lowercase();
        ensure!(
            ALLOWED_SUBTITLE_EXTENSIONS.contains(&ext.as_str()),
            "disallowed subtitle extension '{}'",
            f.extension
        );
        if let Some(lang) = &f.language {
            ensure!(
                valid_language_tag(lang),
                "invalid sidecar language tag '{lang}'"
            );
        }
        ensure!(f.qualifiers.len() <= 4, "too many sidecar qualifiers");
        let mut seen_flags = BTreeSet::new();
        for flag in &f.qualifiers {
            let lower = flag.to_ascii_lowercase();
            ensure!(
                ALLOWED_SUBTITLE_FLAGS.contains(&lower.as_str()) && seen_flags.insert(lower),
                "invalid or duplicate sidecar qualifier '{flag}'"
            );
        }
        ensure!(
            !f.content.is_empty() && f.content.len() <= MAX_SIDECAR_FILE_BYTES,
            "sidecar file content size {} out of bounds (1..={MAX_SIDECAR_FILE_BYTES})",
            f.content.len()
        );
    }
    Ok(())
}

/// Computes the standard 64-bit OpenSubtitles movie hash (16-char lowercase hex).
///
/// Returns `Ok(None)` when the file is smaller than 64 KiB.
pub fn compute_opensubtitles_hash(path: &Path) -> Result<Option<String>> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open '{}' for hashing", path.display()))?;
    let size = file.metadata()?.len();
    if size < HASH_CHUNK_BYTES as u64 {
        return Ok(None);
    }

    let mut head = vec![0u8; HASH_CHUNK_BYTES];
    file.read_exact(&mut head)?;

    file.seek(SeekFrom::End(-(HASH_CHUNK_BYTES as i64)))?;
    let mut tail = vec![0u8; HASH_CHUNK_BYTES];
    file.read_exact(&mut tail)?;

    let mut hash = size;
    for chunk in head.chunks_exact(8) {
        let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
        hash = hash.wrapping_add(word);
    }
    for chunk in tail.chunks_exact(8) {
        let word = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
        hash = hash.wrapping_add(word);
    }
    Ok(Some(format!("{hash:016x}")))
}

/// Scans sibling files next to `video_path` for existing subtitle sidecars.
pub fn scan_existing_sidecars(video_path: &Path) -> Result<Vec<ExistingSidecar>> {
    let Some(parent) = video_path.parent() else {
        return Ok(Vec::new());
    };
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let entries = match fs::read_dir(parent) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(stem) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('.') else {
            continue;
        };
        let parts: Vec<&str> = rest.split('.').collect();
        let Some((ext_raw, middle)) = parts.split_last() else {
            continue;
        };
        let ext = ext_raw.to_ascii_lowercase();
        if !ALLOWED_SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let mut language = None;
        let mut qualifiers = Vec::new();
        for tok in middle {
            let lower = tok.to_ascii_lowercase();
            if ALLOWED_SUBTITLE_FLAGS.contains(&lower.as_str()) {
                if !qualifiers.contains(&lower) {
                    qualifiers.push(lower);
                }
            } else if language.is_none() && valid_language_tag(&lower) {
                language = Some(lower);
            }
        }
        found.push(ExistingSidecar {
            kind: AssetKind::Subtitle,
            language,
            extension: ext,
            qualifiers,
        });
    }
    found.sort_by(|a, b| {
        a.language
            .cmp(&b.language)
            .then_with(|| a.extension.cmp(&b.extension))
            .then_with(|| a.qualifiers.cmp(&b.qualifiers))
    });
    Ok(found)
}

/// Formats `<video_stem>[.<lang>][.<flag>...].<ext>` for a validated sidecar file.
pub fn format_sidecar_filename(video_stem: &str, file: &SidecarFile) -> String {
    let mut name = String::from(video_stem);
    if let Some(lang) = &file.language {
        name.push('.');
        name.push_str(&lang.to_ascii_lowercase());
    }
    let mut flags: Vec<String> = file
        .qualifiers
        .iter()
        .map(|f| f.to_ascii_lowercase())
        .collect();
    flags.sort();
    flags.dedup();
    for flag in flags {
        name.push('.');
        name.push_str(&flag);
    }
    name.push('.');
    name.push_str(&file.extension.to_ascii_lowercase());
    name
}

/// Safely and atomically writes validated sidecar files alongside `video_path`
/// inside `library_root`, rejecting path traversal and symlinks.
pub fn write_sidecar_files(
    library_root: &Path,
    video_path: &Path,
    files: &[SidecarFile],
) -> Result<Vec<PathBuf>> {
    publish_files(library_root, video_path, files, &[])
}

fn publish_files(
    library_root: &Path,
    video_path: &Path,
    files: &[SidecarFile],
    generations: &[Generation],
) -> Result<Vec<PathBuf>> {
    validate_files(files)?;
    if files.is_empty() {
        return Ok(Vec::new());
    }

    let canon_root = library_root
        .canonicalize()
        .with_context(|| format!("invalid library root '{}'", library_root.display()))?;
    let video_meta = video_path
        .symlink_metadata()
        .with_context(|| format!("video file '{}' not found", video_path.display()))?;
    ensure!(
        video_meta.is_file(),
        "video path '{}' is not a regular file",
        video_path.display()
    );
    let canon_video = video_path
        .canonicalize()
        .with_context(|| format!("failed to canonicalize '{}'", video_path.display()))?;
    ensure!(
        canon_video.starts_with(&canon_root),
        "video path '{}' escapes library root '{}'",
        canon_video.display(),
        canon_root.display()
    );
    let parent = canon_video
        .parent()
        .context("video path has no parent directory")?;
    ensure!(
        parent.starts_with(&canon_root),
        "sidecar parent directory escapes library root"
    );
    let stem = canon_video
        .file_stem()
        .and_then(|s| s.to_str())
        .context("video filename is not valid UTF-8")?;

    let mut written = Vec::with_capacity(files.len());
    for file in files {
        let filename = format_sidecar_filename(stem, file);
        ensure!(
            !filename.contains('/') && !filename.contains('\\') && !filename.contains('\0'),
            "invalid sidecar filename '{filename}'"
        );
        let dst = parent.join(&filename);
        if let Ok(existing_meta) = dst.symlink_metadata() {
            ensure!(
                existing_meta.is_file(),
                "refusing to overwrite non-regular file or symlink '{}'",
                dst.display()
            );
        }

        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{filename}.annatarr-tmp-{}-{seq}", std::process::id());
        let tmp_path = parent.join(tmp_name);

        let write_result = (|| -> Result<()> {
            let mut tmp = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| format!("failed to create temp file '{}'", tmp_path.display()))?;
            tmp.write_all(&file.content)?;
            tmp.sync_all()?;
            drop(tmp);
            Generation::publish(generations, || Ok(fs::rename(&tmp_path, &dst)?)).with_context(
                || {
                    format!(
                        "failed to move sidecar '{}' into place at '{}'",
                        tmp_path.display(),
                        dst.display()
                    )
                },
            )?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        written.push(dst);
    }
    Ok(written)
}

/// Converts a JSON property map from `media_items.properties_json` into WIT
/// properties without requiring the owning media plugin's schema.
pub fn json_value_to_wit_properties(value: &serde_json::Value) -> Vec<WitProperty> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(obj.len());
    for (key, val) in obj {
        let prop = match val {
            serde_json::Value::String(s) => Some(WitPropValue::Text(s.clone())),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(WitPropValue::Int(i))
                } else {
                    n.as_f64().map(WitPropValue::Real)
                }
            }
            serde_json::Value::Bool(b) => Some(WitPropValue::Flag(*b)),
            serde_json::Value::Array(items) => {
                let strings: Option<Vec<String>> =
                    items.iter().map(|i| i.as_str().map(str::to_owned)).collect();
                strings.map(WitPropValue::Strings)
            }
            _ => None,
        };
        if let Some(value) = prop {
            out.push(WitProperty {
                key: key.clone(),
                value,
            });
        }
    }
    out
}

/// Drives a sidecar plugin's bounded sans-IO HTTP loop to completion.
pub async fn fetch(
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    plugin: &str,
    target: &SidecarTarget,
) -> Result<Vec<SidecarFile>> {
    let policy = runtime
        .sidecar_policy(plugin)
        .with_context(|| format!("sidecar plugin '{plugin}' is unavailable"))?;
    let mut state = Vec::new();
    let mut responses = Vec::new();

    for round in 0..policy.max_rounds.max(1) {
        match runtime
            .fetch_sidecars(plugin, target, responses, state)
            .await?
        {
            SidecarStep::Done(files) => {
                validate_files(&files)?;
                return Ok(files);
            }
            SidecarStep::Failed(msg) => {
                bail!("sidecar plugin '{plugin}' failed: {msg}");
            }
            SidecarStep::Need(need) => {
                ensure!(
                    round + 1 < policy.max_rounds
                        && !need.requests.is_empty()
                        && need.requests.len() <= policy.max_requests_per_step,
                    "sidecar plugin '{plugin}' exceeded grant limits"
                );
                validate_requests(plugin, &need)?;
                let mut requests = Vec::with_capacity(need.requests.len());
                for r in need.requests {
                    let method = match r.method.as_str() {
                        "GET" => HttpMethod::Get,
                        "POST" => HttpMethod::Post,
                        other => bail!("unsupported HTTP method '{other}'"),
                    };
                    let mut creds_iter = r.credentials.into_iter();
                    let credential = creds_iter.next();
                    let extra_credentials = creds_iter.collect();
                    requests.push(HttpRequest {
                        id: r.id,
                        method,
                        url: r.url,
                        headers: r.headers,
                        body: r.body,
                        credential,
                        extra_credentials,
                        session_bearer: r.session_bearer,
                        cookies: r.cookies,
                    });
                }
                responses = fetcher.execute_all(&policy, requests).await;
                state = need.state;
            }
        }
    }
    bail!("sidecar plugin '{plugin}' exceeded maximum rounds")
}

pub(crate) struct Plan {
    pub ctx: crate::db::LibraryFileMediaContext,
    pub owner: Generation,
    pub providers: Vec<Provider>,
    pub embedded: bool,
}

fn remaining_languages(requested: &[String], existing: &[ExistingSidecar]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    requested
        .iter()
        .map(|lang| lang.trim().to_ascii_lowercase())
        .filter(|lang| !lang.is_empty() && seen.insert(lang.clone()))
        .filter(|lang| {
            !existing.iter().any(|asset| {
                asset.kind == AssetKind::Subtitle
                    && asset
                        .language
                        .as_ref()
                        .is_some_and(|found| found.eq_ignore_ascii_case(lang))
            })
        })
        .collect()
}

/// Runs matching sidecar plugin(s) for one tracked `library_files.id`.
pub async fn fetch_for_library_file(
    db: &Database,
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    file_id: i64,
    plugin_filter: Option<&str>,
    requested_languages: &[String],
) -> Result<Vec<SidecarFetchReport>> {
    use crate::intent::{Dispatcher, FetchSubtitles, Target};
    Dispatcher::new(db, runtime, fetcher, &[])
        .dispatch(FetchSubtitles {
            target: Target::File(file_id),
            plugin: plugin_filter,
            languages: requested_languages,
        })
        .await
}

pub(crate) async fn execute(
    db: &Database,
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    plan: Plan,
    requested_languages: &[String],
) -> Result<Vec<SidecarFetchReport>> {
    let Plan {
        ctx,
        owner,
        providers,
        embedded: want_embedded,
    } = plan;
    let file_id = ctx.file.id;
    let video_path = PathBuf::from(&ctx.file.file_path);
    let library_root = PathBuf::from(&ctx.file.library_path);
    let scan_path = video_path.clone();
    let req_langs_for_mkv = requested_languages.to_vec();
    let inspection = tokio::task::spawn_blocking(move || -> Result<_> {
        let hashes = super::file_hashes::compute_file_hashes(&scan_path)?;
        let existing = scan_existing_sidecars(&scan_path)?;
        let embedded = if want_embedded {
            super::mkv_subtitles::extract_embedded_subtitles(
                &scan_path,
                &req_langs_for_mkv,
                &existing,
            )?
        } else {
            Vec::new()
        };
        Ok((hashes, existing, embedded))
    });
    let (hashes, mut existing, embedded_files) = owner
        .run(async {
            inspection
                .await
                .context("sidecar local file inspection panicked")?
        })
        .await?;

    let mut reports = Vec::with_capacity(providers.len() + usize::from(!embedded_files.is_empty()));
    if !embedded_files.is_empty() {
        let root = library_root.clone();
        let vpath = video_path.clone();
        let files_for_write = embedded_files.clone();
        let generations = [owner.clone()];
        let written = tokio::task::spawn_blocking(move || {
            publish_files(&root, &vpath, &files_for_write, &generations)
        })
        .await
        .context("embedded sidecar write task panicked")??;
        let mut written_paths = Vec::with_capacity(written.len());
        for (sf, path) in embedded_files.iter().zip(written.iter()) {
            let path_str = path.to_string_lossy().into_owned();
            owner.check()?;
            let _ = db
                .record_sidecar_fetch(
                    std::slice::from_ref(&owner),
                    file_id,
                    "embedded",
                    asset_kind_str(sf.kind),
                    sf.language.as_deref().unwrap_or(""),
                    Some(&path_str),
                    "downloaded",
                    None,
                )
                .await;
            existing.push(ExistingSidecar {
                kind: sf.kind,
                language: sf.language.clone(),
                extension: sf.extension.clone(),
                qualifiers: sf.qualifiers.clone(),
            });
            written_paths.push(path_str);
        }
        reports.push(SidecarFetchReport {
            file_id,
            file_path: ctx.file.file_path.clone(),
            plugin: "embedded".into(),
            status: "downloaded".into(),
            written_paths,
            error: None,
        });
    }
    if providers.is_empty() {
        return Ok(reports);
    }

    let file_name = video_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("video filename is not valid UTF-8")?
        .to_owned();
    let props_val: serde_json::Value =
        serde_json::from_str(&ctx.media.properties_json).unwrap_or_else(|_| serde_json::json!({}));

    let mut base_target = SidecarTarget {
        media_type: ctx.media.media_type.clone(),
        item: WitMediaItem {
            id: ctx.media.id as u64,
            title: ctx.media.title.clone(),
            monitored: ctx.media.monitored != 0,
            properties: json_value_to_wit_properties(&props_val),
        },
        entity_path: ctx.entity_path,
        file_name,
        size_bytes: ctx.file.size_bytes.max(0) as u64,
        opensubtitles_hash: hashes.opensubtitles,
        napiprojekt_hash: hashes.napiprojekt,
        shooter_hash: hashes.shooter,
        ed2k_hash: hashes.ed2k,
        allowed_hosts: Vec::new(),
        available_credentials: Vec::new(),
        existing,
        requested_languages: requested_languages.to_vec(),
        requested_kinds: vec![AssetKind::Subtitle],
    };

    for provider in providers {
        if !requested_languages.is_empty() {
            base_target.requested_languages =
                remaining_languages(requested_languages, &base_target.existing);
            if base_target.requested_languages.is_empty() {
                break;
            }
        }
        let mut target = base_target.clone();
        if let Some(policy) = runtime.sidecar_policy(&provider.plugin) {
            target.allowed_hosts = policy.allow_hosts.into_iter().collect();
            target.available_credentials = policy.credentials.into_keys().collect();
        }
        // A retired provider skips only its own work. Losing the owner ends
        // this file's operation, including any pending network round.
        let generation = &provider.generation;
        let result = owner
            .run(generation.run(fetch(runtime, fetcher, &provider.plugin, &target)))
            .await
            .map(|mut files| {
                // A fallback cannot replace a language already fulfilled by a
                // higher priority provider, even if it returns extra assets.
                if !requested_languages.is_empty() {
                    files.retain(|file| {
                        file.language
                            .as_ref()
                            .is_some_and(|lang| target.requested_languages.contains(lang))
                    });
                }
                files
            });
        owner.check()?;
        if !generation.active() {
            continue;
        }
        match result {
            Ok(files) if files.is_empty() => {
                let lang_key = target
                    .requested_languages
                    .first()
                    .map(String::as_str)
                    .unwrap_or("");
                owner.check()?;
                generation.check()?;
                let _ = db
                    .record_sidecar_fetch(
                        &[owner.clone(), generation.clone()],
                        file_id,
                        &provider.plugin,
                        "subtitle",
                        lang_key,
                        None,
                        "missing",
                        None,
                    )
                    .await;
                reports.push(SidecarFetchReport {
                    file_id,
                    file_path: ctx.file.file_path.clone(),
                    plugin: provider.plugin,
                    status: "missing".into(),
                    written_paths: Vec::new(),
                    error: None,
                });
            }
            Ok(files) => {
                let root = library_root.clone();
                let vpath = video_path.clone();
                let files_for_write = files.clone();
                let generations = [owner.clone(), generation.clone()];
                let written = tokio::task::spawn_blocking(move || {
                    publish_files(&root, &vpath, &files_for_write, &generations)
                })
                .await
                .context("sidecar write task panicked")??;
                let mut written_paths = Vec::with_capacity(written.len());
                for (sf, path) in files.iter().zip(written.iter()) {
                    let path_str = path.to_string_lossy().into_owned();
                    owner.check()?;
                    generation.check()?;
                    let _ = db
                        .record_sidecar_fetch(
                            &[owner.clone(), generation.clone()],
                            file_id,
                            &provider.plugin,
                            asset_kind_str(sf.kind),
                            sf.language.as_deref().unwrap_or(""),
                            Some(&path_str),
                            "downloaded",
                            None,
                        )
                        .await;
                    base_target.existing.push(ExistingSidecar {
                        kind: sf.kind,
                        language: sf.language.clone(),
                        extension: sf.extension.clone(),
                        qualifiers: sf.qualifiers.clone(),
                    });
                    written_paths.push(path_str);
                }
                reports.push(SidecarFetchReport {
                    file_id,
                    file_path: ctx.file.file_path.clone(),
                    plugin: provider.plugin,
                    status: "downloaded".into(),
                    written_paths,
                    error: None,
                });
                // With plugin-defined defaults there is no language list to narrow.
                if requested_languages.is_empty() {
                    break;
                }
            }
            Err(err) => {
                let msg = err.to_string();
                let lang_key = target
                    .requested_languages
                    .first()
                    .map(String::as_str)
                    .unwrap_or("");
                owner.check()?;
                generation.check()?;
                let _ = db
                    .record_sidecar_fetch(
                        &[owner.clone(), generation.clone()],
                        file_id,
                        &provider.plugin,
                        "subtitle",
                        lang_key,
                        None,
                        "failed",
                        Some(&msg),
                    )
                    .await;
                reports.push(SidecarFetchReport {
                    file_id,
                    file_path: ctx.file.file_path.clone(),
                    plugin: provider.plugin,
                    status: "failed".into(),
                    written_paths: Vec::new(),
                    error: Some(msg),
                });
            }
        }
    }
    Ok(reports)
}

/// Runs matching sidecar plugin(s) for all tracked video files linked to `media_id`.
pub async fn fetch_for_media_item(
    db: &Database,
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    media_id: i64,
    plugin_filter: Option<&str>,
    requested_languages: &[String],
) -> Result<Vec<SidecarFetchReport>> {
    use crate::intent::{Dispatcher, FetchSubtitles, Target};
    Dispatcher::new(db, runtime, fetcher, &[])
        .dispatch(FetchSubtitles {
            target: Target::Media(media_id),
            plugin: plugin_filter,
            languages: requested_languages,
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sub(lang: Option<&str>, ext: &str, flags: &[&str], bytes: &[u8]) -> SidecarFile {
        SidecarFile {
            kind: AssetKind::Subtitle,
            language: lang.map(str::to_owned),
            extension: ext.to_owned(),
            qualifiers: flags.iter().map(|s| (*s).to_owned()).collect(),
            content: bytes.to_vec(),
        }
    }

    #[test]
    fn fallback_only_requests_outstanding_languages() {
        let english = ExistingSidecar {
            kind: AssetKind::Subtitle,
            language: Some("en".into()),
            extension: "srt".into(),
            qualifiers: vec![],
        };
        let requested = ["EN", " fr ", "fr", "de"].map(String::from);
        assert_eq!(remaining_languages(&requested, &[english]), ["fr", "de"]);
    }

    #[test]
    fn validates_capability() {
        let cap = SidecarCapability {
            id: "opensubtitles".into(),
            title: "OpenSubtitles".into(),
            media_types: vec!["movie".into(), "show".into()],
            kinds: vec![AssetKind::Subtitle],
        };
        validate_capability(&cap).unwrap();

        let bad_id = SidecarCapability {
            id: "bad/id".into(),
            ..cap.clone()
        };
        assert!(validate_capability(&bad_id).is_err());

        let empty_types = SidecarCapability {
            media_types: vec![],
            ..cap
        };
        assert!(validate_capability(&empty_types).is_err());
    }

    #[test]
    fn validates_files_and_rejects_bad_extensions_or_kinds() {
        validate_files(&[sample_sub(Some("en"), "srt", &["hi"], b"1\n00:00:01,000 --> 00:00:02,000\nHi\n")]).unwrap();
        assert!(validate_files(&[sample_sub(Some("en"), "exe", &[], b"nope")]).is_err());
        assert!(validate_files(&[sample_sub(Some("../en"), "srt", &[], b"nope")]).is_err());
        assert!(validate_files(&[sample_sub(Some("en"), "srt", &["unknown"], b"nope")]).is_err());
        assert!(validate_files(&[sample_sub(Some("en"), "srt", &[], b"")]).is_err());
        assert!(
            validate_files(&[SidecarFile {
                kind: AssetKind::Nfo,
                language: None,
                extension: "nfo".into(),
                qualifiers: vec![],
                content: b"<movie/>".to_vec(),
            }])
            .is_err()
        );
    }

    #[test]
    fn computes_opensubtitles_hash() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("annatarr-hash-test-{}", std::process::id()));
        fs::create_dir_all(&dir)?;

        let small = dir.join("small.mkv");
        fs::write(&small, vec![0u8; 1024])?;
        assert_eq!(compute_opensubtitles_hash(&small)?, None);

        let full = dir.join("full.mkv");
        let mut buf = vec![0u8; 131_072];
        buf[0] = 1;
        buf[65_536] = 2;
        fs::write(&full, &buf)?;
        // size (131072 = 0x20000) + head word (1) + tail word (2) = 0x20003
        assert_eq!(
            compute_opensubtitles_hash(&full)?,
            Some("0000000000020003".to_owned())
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn scans_formats_and_writes_sidecars_safely() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("annatarr-sidecar-write-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("movies");
        let movie_dir = root.join("Dune (2021)");
        fs::create_dir_all(&movie_dir)?;
        let video = movie_dir.join("Dune.2021.1080p.mkv");
        fs::write(&video, b"video-data")?;
        fs::write(movie_dir.join("Dune.2021.1080p.es.forced.srt"), b"es-sub")?;
        fs::write(movie_dir.join("Other.Movie.en.srt"), b"other")?;

        let existing = scan_existing_sidecars(&video)?;
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].language.as_deref(), Some("es"));
        assert_eq!(existing[0].extension, "srt");
        assert_eq!(existing[0].qualifiers, vec!["forced"]);

        let written = write_sidecar_files(
            &root,
            &video,
            &[sample_sub(
                Some("en"),
                "srt",
                &["hi"],
                b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
            )],
        )?;
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0].file_name().and_then(|n| n.to_str()),
            Some("Dune.2021.1080p.en.hi.srt")
        );

        let retired = Generation::new();
        retired.retire();
        assert!(
            publish_files(
                &root,
                &video,
                &[sample_sub(Some("en"), "srt", &["hi"], b"stale")],
                &[Generation::new(), retired]
            )
            .is_err()
        );
        assert!(fs::read_to_string(&written[0])?.contains("Hello"));
        assert!(
            fs::read_dir(&movie_dir)?
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains("annatarr-tmp"))
        );

        // Reject overwriting a symlink at the destination path.
        let outside = dir.join("outside.srt");
        fs::write(&outside, b"secret")?;
        let link_dst = movie_dir.join("Dune.2021.1080p.fr.srt");
        std::os::unix::fs::symlink(&outside, &link_dst)?;
        assert!(
            write_sidecar_files(
                &root,
                &video,
                &[sample_sub(Some("fr"), "srt", &[], b"new-content")],
            )
            .is_err()
        );

        // Reject a video path outside library_root.
        let escaped_video = dir.join("outside.mkv");
        fs::write(&escaped_video, b"video")?;
        assert!(
            write_sidecar_files(
                &root,
                &escaped_video,
                &[sample_sub(Some("en"), "srt", &[], b"sub")],
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
