//! Import completed, tracked downloads into the owning plugin's library.
use crate::{
    clients::ClientItem, daemon::AppContext, db::GrabRow, plugin::properties_to_json_value,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    #[default]
    Auto,
    Hardlink,
    Move,
    Copy,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientOptions {
    pub method: Option<Method>,
    pub cleanup: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Imports {
    pub enabled: bool,
    pub download_root: Option<PathBuf>,
    pub method: Method,
    pub fallback_to_copy: bool,
    pub qbittorrent: ClientOptions,
    pub sabnzbd: ClientOptions,
}
impl Default for Imports {
    fn default() -> Self {
        Self {
            enabled: false,
            download_root: None,
            method: Method::Auto,
            fallback_to_copy: true,
            qbittorrent: Default::default(),
            sabnzbd: Default::default(),
        }
    }
}
impl Imports {
    fn policy(&self, client: &str) -> Result<(Method, bool)> {
        let (opts, default) = match client {
            "qbittorrent" => (&self.qbittorrent, Method::Hardlink),
            "sabnzbd" => (&self.sabnzbd, Method::Move),
            _ => anyhow::bail!("unsupported client"),
        };
        let method = match opts.method.unwrap_or(self.method) {
            Method::Auto => default,
            m => m,
        };
        Ok((method, opts.cleanup.unwrap_or(method == Method::Move)))
    }
}

fn year(s: &str) -> Option<u32> {
    s.get(..4)?
        .parse()
        .ok()
        .filter(|y| (1000..=9999).contains(y))
}
fn folder(
    title: &str,
    show: bool,
    props: &Value,
    first: Option<u32>,
    last: Option<u32>,
) -> Result<String> {
    let clean = title.replace(['/', '\\', '\0'], "_");
    let title = clean.trim();
    ensure!(!matches!(title, "" | "." | ".."), "invalid title");
    let y = props["year"]
        .as_u64()
        .filter(|n| (1000..=9999).contains(n))
        .map(|v| v as u32);
    let start = props["first_air_date"]
        .as_str()
        .and_then(year)
        .or(y)
        .or(first);
    let Some(start) = start else {
        return Ok(title.into());
    };
    let suffix = format!(" ({start})");
    let title = title.strip_suffix(&suffix).unwrap_or(title);
    if !show {
        return Ok(format!("{title}{suffix}"));
    }
    let ended = matches!(
        props["status"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "ended" | "canceled" | "cancelled"
    );
    let end = last
        .filter(|v| ended && *v >= start)
        .map(|v| v.to_string())
        .unwrap_or_else(|| "Present".into());
    Ok(format!("{title} ({start}-{end})"))
}

fn extension(p: &Path) -> String {
    p.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
fn video(p: &Path) -> bool {
    matches!(
        extension(p).as_str(),
        "mkv" | "mp4" | "m4v" | "avi" | "mov" | "ts" | "m2ts" | "webm" | "mpg" | "mpeg"
    )
}
fn discover(root: &Path, job: &Path) -> Result<Vec<PathBuf>> {
    ensure!(
        root.parent().is_some()
            && job != root
            && job.starts_with(root)
            && job.canonicalize()? == job,
        "invalid download path"
    );
    let mut stack = vec![job.to_owned()];
    let mut files = Vec::new();
    while let Some(p) = stack.pop() {
        let m = p.symlink_metadata()?;
        if m.is_dir() {
            for e in fs::read_dir(p)? {
                stack.push(e?.path());
            }
        } else {
            ensure!(m.is_file(), "unexpected link or special file");
            if video(&p)
                || matches!(
                    extension(&p).as_str(),
                    "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "sup"
                )
            {
                ensure!(m.len() > 0 && p.to_str().is_some(), "empty or invalid file");
                files.push(p);
            }
        }
    }
    ensure!(files.iter().any(|p| video(p)), "no video files");
    Ok(files)
}

type Identity = (u64, u64, u64, i64, i64);

#[derive(Debug)]
struct Entry {
    src: PathBuf,
    dst: PathBuf,
    entities: Vec<(String, String)>,
    quality: Option<String>,
    identity: Identity,
    published: Option<Identity>,
}
fn identity(p: &Path) -> Result<Identity> {
    let m = p.symlink_metadata()?;
    ensure!(m.is_file(), "expected regular file");
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}
fn verify(a: &Path, b: &Path) -> Result<()> {
    let x = identity(a)?;
    let y = identity(b)?;
    ensure!(x.2 == y.2, "destination conflict");
    if (x.0, x.1) == (y.0, y.1) {
        return Ok(());
    }
    let mut a = fs::File::open(a)?;
    let mut b = fs::File::open(b)?;
    let (mut left, mut right) = (vec![0; 131072], vec![0; 131072]);
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            break;
        }
        b.read_exact(&mut right[..n])?;
        ensure!(left[..n] == right[..n], "destination conflict");
    }
    Ok(())
}

fn publish(
    e: &mut Entry,
    method: Method,
    fallback: bool,
    generation: &crate::plugin::lifecycle::Generation,
) -> Result<()> {
    e.published = None;
    let parent = e.dst.parent().context("missing destination folder")?;
    fs::create_dir_all(parent)?;
    ensure!(
        parent.canonicalize()? == parent && identity(&e.src)? == e.identity,
        "path changed"
    );
    if !e.dst.try_exists()? {
        // A move publishes the link first and only unlinks after the database commit.
        let copy = if method == Method::Copy {
            true
        } else {
            match crate::plugin::lifecycle::Generation::publish(
                std::slice::from_ref(generation),
                || Ok(fs::hard_link(&e.src, &e.dst)),
            )? {
                Ok(()) => {
                    tracing::debug!(
                        src = %e.src.display(),
                        dst = %e.dst.display(),
                        method = "hardlink",
                        "published imported file"
                    );
                    false
                }
                Err(err)
                    if fallback
                        && matches!(
                            err.kind(),
                            io::ErrorKind::CrossesDevices
                                | io::ErrorKind::Unsupported
                                | io::ErrorKind::PermissionDenied
                        ) =>
                {
                    tracing::warn!(
                        src = %e.src.display(),
                        dst = %e.dst.display(),
                        error = %err,
                        "hardlink failed; falling back to copy"
                    );
                    true
                }
                Err(err) => return Err(err.into()),
            }
        };
        if copy {
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            fs::copy(&e.src, tmp.path())?;
            tmp.as_file_mut().sync_all()?;
            let copied = identity(tmp.path())?;
            verify(&e.src, tmp.path())?;
            crate::plugin::lifecycle::Generation::publish(
                std::slice::from_ref(generation),
                || {
                    tmp.persist_noclobber(&e.dst)?;
                    Ok(())
                },
            )?;
            e.published = Some(copied);
            tracing::debug!(
                src = %e.src.display(),
                dst = %e.dst.display(),
                method = "copy",
                "published imported file"
            );
        }
    } else {
        tracing::debug!(
            src = %e.src.display(),
            dst = %e.dst.display(),
            method = "existing",
            "verified existing destination file"
        );
    }
    if e.published.is_none() {
        let id = identity(&e.dst)?;
        verify(&e.src, &e.dst)?;
        e.published = Some(id);
    }
    ensure!(
        Some(identity(&e.dst)?) == e.published,
        "destination changed"
    );
    ensure!(identity(&e.src)? == e.identity, "source changed");
    Ok(())
}

#[tracing::instrument(skip_all, fields(grab_id = g.id, release_id = g.release_id, media_id = g.media_id, client = %g.client_type))]
pub(crate) async fn run(ctx: &AppContext, g: &GrabRow, item: &ClientItem) -> Result<()> {
    let db = &ctx.db;
    let mut cfg = ctx.config.imports.clone();
    let rt = ctx.api.runtime_settings();
    cfg.enabled = rt.imports_enabled;
    cfg.method = rt.imports_method;
    cfg.fallback_to_copy = rt.imports_fallback_to_copy;
    if let Some(spec) = ctx
        .api
        .managed_schedule()
        .into_iter()
        .find(|s| s.kind == g.client_type)
    {
        match g.client_type.as_str() {
            "sabnzbd" => {
                cfg.sabnzbd.method = spec.import_options.method.or(cfg.sabnzbd.method);
                cfg.sabnzbd.cleanup = spec.import_options.cleanup.or(cfg.sabnzbd.cleanup);
            }
            "qbittorrent" => {
                cfg.qbittorrent.method = spec.import_options.method.or(cfg.qbittorrent.method);
                cfg.qbittorrent.cleanup = spec.import_options.cleanup.or(cfg.qbittorrent.cleanup);
            }
            _ => {}
        }
    }
    let (method, cleanup) = cfg.policy(&g.client_type)?;
    let media = db
        .get_media_item(g.media_id.context("untracked download")?)
        .await?
        .context("missing media")?;
    let libraries = db.list_libraries().await?;
    let mut matches = libraries
        .iter()
        .filter(|l| l.catalog_id == media.catalog_id);
    let library = matches.next().context("no matching library")?;
    ensure!(matches.next().is_none(), "multiple matching libraries");
    let dest = Path::new(&library.path).canonicalize()?;
    let root = cfg
        .download_root
        .as_ref()
        .context("missing download root")?
        .canonicalize()?;
    for l in &libraries {
        let path = Path::new(&l.path);
        if !path.try_exists()? {
            continue;
        }
        let p = path.canonicalize()?;
        ensure!(
            !root.starts_with(&p) && !p.starts_with(&root),
            "downloads and libraries must be separate"
        );
    }
    let job = item
        .content_path
        .clone()
        .context("missing completed download path")?;
    tracing::debug!(
        method = ?method,
        cleanup,
        job = %job.display(),
        library = %dest.display(),
        "starting completed download import"
    );
    let source = job.clone();
    let files = tokio::task::spawn_blocking(move || discover(&root, &source)).await??;
    tracing::debug!(discovered_files = files.len(), "discovered files in download job");
    let (owner, _) = ctx.runtime.get_loaded(&media.plugin_name).context("inactive import owner")?;
    let schema = owner.schema;
    let show = media.media_type == "show";
    let props: Value = serde_json::from_str(&media.properties_json)?;
    let (first,last):(Option<String>,Option<String>)=sqlx::query_as(
        "SELECT min(air_date),max(air_date) FROM media_entities WHERE media_id=? AND kind='episode' AND air_date IS NOT NULL")
        .bind(media.id).fetch_one(db.pool()).await?;
    let dir = dest.join(folder(
        &media.title,
        show,
        &props,
        first.as_deref().and_then(year),
        last.as_deref().and_then(year),
    )?);
    let mut plan = Vec::new();
    let mut destinations = HashSet::new();
    let count = files.iter().filter(|p| video(p)).count();
    let release = db
        .get_release(g.release_id)
        .await?
        .context("missing release")?;
    for src in files.iter().filter(|p| video(p)) {
        let mut parsed = ctx
            .runtime
            .parse_release(
                &media.plugin_name,
                src.file_stem().unwrap().to_str().unwrap(),
            )
            .await?;
        let mut entities = schema.entity_path(&properties_to_json_value(&parsed.properties));
        if show && entities.len() < 2 && count == 1 {
            parsed = ctx
                .runtime
                .parse_release(&media.plugin_name, &release.title)
                .await?;
            entities = schema.entity_path(&properties_to_json_value(&parsed.properties));
        }
        let parent = if show {
            ensure!(
                entities.len() >= 2 && entities[0].0 == "season",
                "cannot identify season and episode for {}",
                src.display()
            );
            dir.join(format!("Season {:02}", entities[0].1.parse::<u32>()?))
        } else {
            dir.clone()
        };
        for p in files.iter().filter(|p| {
            *p == src
                || (!video(p)
                    && p.parent() == src.parent()
                    && p.file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .strip_prefix(src.file_stem().unwrap().to_str().unwrap())
                        .is_some_and(|s| s.starts_with('.')))
        }) {
            let dst = parent.join(p.file_name().unwrap());
            ensure!(destinations.insert(dst.clone()), "ambiguous filename");
            plan.push(Entry {
                src: p.clone(),
                dst,
                entities: entities.clone(),
                quality: parsed.quality.clone(),
                identity: identity(p)?,
                published: None,
            });
        }
    }
    let fallback = cfg.fallback_to_copy;
    tracing::debug!(planned_files = plan.len(), video_files = count, "publishing planned import files");
    let generation = owner.generation.clone();
    let plan = tokio::task::spawn_blocking(move || -> Result<_> {
        for e in &plan {
            for ancestor in e
                .dst
                .parent()
                .unwrap()
                .ancestors()
                .take_while(|p| *p != dest)
            {
                if ancestor.try_exists()? {
                    ensure!(
                        ancestor.canonicalize()? == ancestor,
                        "unsafe library folder"
                    );
                }
            }
            if e.dst.try_exists()? {
                verify(&e.src, &e.dst)?;
            }
        }
        for e in &mut plan {
            generation.check()?;
            publish(e, method, fallback, &generation)?;
        }
        Ok(plan)
    })
    .await??;
    let video_count = plan.iter().filter(|e| video(&e.src)).count();
    let mut imported_file_ids = Vec::with_capacity(video_count);
    for e in plan.iter().filter(|e| video(&e.src)) {
        owner.generation.check()?;
        let path = e.dst.to_str().context("invalid filename")?;
        db.upsert_library_file(
            &library.path,
            &media.plugin_name,
            path,
            e.identity.2 as i64,
            e.quality.as_deref(),
        )
        .await?;
        let id: i64 = sqlx::query_scalar("SELECT id FROM library_files WHERE file_path=?")
            .bind(path)
            .fetch_one(db.pool())
            .await?;
        db.link_entity_file(media.id, id, &e.entities).await?;
        imported_file_ids.push(id);
    }
    owner.generation.check()?;
    let reconciled = db.reconcile_grab(g, "completed").await?;
    tracing::info!(
        grab_id = g.id,
        media_id = media.id,
        title = %media.title,
        video_files = video_count,
        total_files = plan.len(),
        method = ?method,
        cleanup,
        "imported completed download"
    );
    use crate::intent::{FetchSubtitles, Target};
    for file_id in imported_file_ids {
        if !owner.generation.active() {
            break;
        }
        if let Err(error) = ctx
            .api
            .intents()
            .dispatch(FetchSubtitles {
                target: Target::Imported(file_id),
                plugin: None,
                languages: &[],
            })
            .await
        {
            tracing::warn!(
                grab = g.id,
                file_id,
                ?error,
                "Imported successfully but sidecar fetch failed"
            );
        }
    }
    if reconciled
        && cleanup
        && let Err(error) = clean(&plan, &job)
    {
        tracing::warn!(
            grab = g.id,
            ?error,
            "Imported successfully but could not finish cleanup"
        );
    }
    Ok(())
}

fn clean(plan: &[Entry], job: &Path) -> Result<()> {
    for e in plan {
        ensure!(
            e.src.canonicalize()? == e.src
                && e.dst.canonicalize()? == e.dst
                && identity(&e.src)? == e.identity
                && Some(identity(&e.dst)?) == e.published,
            "files changed before cleanup"
        );
    }
    for e in plan {
        fs::remove_file(&e.src)?;
        for dir in e.src.ancestors().skip(1).take_while(|p| p.starts_with(job)) {
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }
    tracing::debug!(
        files_removed = plan.len(),
        job = %job.display(),
        "cleaned up imported download files"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn folder_formats() -> Result<()> {
        assert_eq!(
            folder(
                "Show Title",
                true,
                &json!({"first_air_date":"2024-01-10"}),
                None,
                Some(2025)
            )?,
            "Show Title (2024-Present)"
        );
        assert_eq!(
            folder("Alien (1979)", false, &json!({"year":1979}), None, None)?,
            "Alien (1979)"
        );
        assert_eq!(folder("A/B", true, &json!({}), None, None)?, "A_B");
        assert!(folder("..", true, &json!({}), None, None).is_err());
        Ok(())
    }

    #[test]
    fn copy_retries_preserve_unrelated_files() -> Result<()> {
        let t = tempfile::tempdir()?;
        let job = t.path().join("job");
        fs::create_dir(&job)?;
        let src = job.join("movie.mkv");
        fs::write(&src, "hello")?;
        let other = job.join("notes.txt");
        fs::write(&other, "keep")?;
        let mut entry = Entry {
            identity: identity(&src)?,
            published: None,
            src,
            dst: t.path().join("library/movie.mkv"),
            entities: vec![],
            quality: None,
        };
        publish(
            &mut entry,
            Method::Copy,
            false,
            &crate::plugin::lifecycle::Generation::new(),
        )?;
        publish(
            &mut entry,
            Method::Copy,
            false,
            &crate::plugin::lifecycle::Generation::new(),
        )?;
        assert_ne!(identity(&entry.dst)?.1, entry.identity.1);
        clean(std::slice::from_ref(&entry), &job)?;
        assert!(other.exists());
        assert!(!job.join("movie.mkv").exists());
        Ok(())
    }

    #[test]
    fn reject_links_and_shared_root() -> Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path();
        let job = root.join("job");
        fs::create_dir(&job)?;
        fs::write(root.join("other.mkv"), "keep")?;
        std::os::unix::fs::symlink(root.join("other.mkv"), job.join("a.mkv"))?;
        assert!(discover(root, root).is_err());
        assert!(discover(root, &job).is_err());
        assert!(discover(root, &job.join("a.mkv")).is_err());
        Ok(())
    }
}
