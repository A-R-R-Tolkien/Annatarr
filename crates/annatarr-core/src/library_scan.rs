//! Read-only library directory scanning, file discovery, and live watcher commands.
//!
//! Used both by the `fs-watch` subsystem on startup/events and by the local API
//! when a library directory is added, rescanned, or imported into `media_items`.

use futures_util::{StreamExt, stream};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::LibraryConfig;
use crate::db::{Database, FileObservation, LibraryFileRow, MediaItemRow};
use crate::plugin::{
    MediaSchema, PluginRuntime, properties_to_json_value, validate_item_properties_json,
};

/// Dynamic control message sent to a running filesystem watcher task.
#[derive(Debug, Clone)]
pub enum WatcherCommand {
    /// Start watching a newly added library directory.
    Watch(LibraryConfig),
    /// Stop watching a deleted library directory.
    Unwatch(PathBuf),
}

/// Discovered file on disk enriched with plugin-parsed title and properties.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredFileView {
    pub library_slug: String,
    /// Primary key in `library_files`.
    pub file_id: i64,
    /// Owning library root path.
    pub library_path: String,
    /// Bound plugin name.
    pub plugin_name: String,
    /// Full file path on disk.
    pub file_path: String,
    /// File size in bytes.
    pub size_bytes: i64,
    /// Plugin-parsed quality label, if recognized.
    pub quality: Option<String>,
    /// Plugin-parsed media title candidate.
    pub suggested_title: String,
    /// JSON object of plugin-parsed properties relevant to item creation.
    pub suggested_properties: serde_json::Value,
    /// Whether an existing item in `media_items` already matches this title/properties.
    pub already_tracked: bool,
    /// Explicit file associations take precedence over inferred matches.
    #[serde(default)]
    pub linked_media_ids: Vec<i64>,
    /// Exact entity associations, including every episode in a shared file.
    #[serde(default)]
    pub linked_entity_ids: Vec<i64>,
    /// Plugin match for an observation with no explicit associations.
    #[serde(default)]
    pub suggested_media_id: Option<i64>,
}

/// Recursively scans a single library folder read-only and records observed files
/// into `library_files`, delegating filename quality parsing to the bound plugin.
pub async fn scan_library_dir(
    db: &Database,
    runtime: &dyn PluginRuntime,
    lib_root: &Path,
    plugin_name: &str,
) -> Result<usize> {
    let owner = runtime
        .loaded_info(plugin_name)
        .context("unavailable library plugin")?;
    owner
        .generation
        .run(scan_files(db, runtime, lib_root, plugin_name, None))
        .await
}

type ParsedFile = (String, serde_json::Value, Vec<(String, String)>);
type ImportCache = HashMap<String, ParsedFile>;

async fn scan_files(
    db: &Database,
    runtime: &dyn PluginRuntime,
    lib_root: &Path,
    plugin_name: &str,
    mut import: Option<(&MediaSchema, &mut ImportCache)>,
) -> Result<usize> {
    // Backpressure keeps traversal bounded even on very large network mounts.
    tracing::debug!(
        library = %lib_root.display(),
        plugin = %plugin_name,
        "starting library directory scan"
    );
    const BATCH: usize = 64;
    let root = lib_root.to_owned();
    let (tx, mut rx) = tokio::sync::mpsc::channel(BATCH);
    let walk = tokio::task::spawn_blocking(move || {
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() && tx.blocking_send((path, meta.len() as i64)).is_err() {
                    return;
                }
            }
        }
    });
    let mut count = 0;
    let schema = import.as_ref().map(|(schema, _)| *schema);
    let mut paths = Vec::with_capacity(BATCH);
    while let Some(file) = rx.recv().await {
        paths.push(file);
        while paths.len() < BATCH {
            let Some(file) = rx.recv().await else { break };
            paths.push(file);
        }
        let mut pending = stream::iter(paths.drain(..))
            .map(|(path, size)| async move {
                let mut observation = FileObservation {
                    path: path.to_string_lossy().into_owned(),
                    size,
                    quality: None,
                };
                let mut parsed = None;
                let stem = fallback_stem(&path);
                if !stem.is_empty()
                    && !is_ignored_sidecar(&path)
                    && let Ok(mut release) = runtime.parse_release(plugin_name, &stem).await
                {
                    observation.quality = release.quality.take();
                    if let Some(schema) = schema {
                        parsed = Some(
                            file_properties(runtime, schema, plugin_name, &path, release).await,
                        );
                    }
                }
                (observation, parsed)
            })
            .buffered(runtime.concurrency());
        let mut rows = Vec::with_capacity(BATCH);
        while let Some((row, parsed)) = pending.next().await {
            if let (Some((_, cache)), Some(parsed)) = (&mut import, parsed) {
                cache.insert(row.path.clone(), parsed);
            }
            rows.push(row);
        }
        db.upsert_library_files(&lib_root.to_string_lossy(), plugin_name, &rows)
            .await?;
        count += rows.len();
    }
    walk.await?;
    tracing::info!(
        library = %lib_root.display(),
        plugin = %plugin_name,
        files = count,
        "completed library directory scan"
    );
    Ok(count)
}

/// Records a single observed file in `library_files` and optionally in `file_events`.
pub async fn observe_library_file(
    db: &Database,
    runtime: &dyn PluginRuntime,
    lib_root: &Path,
    plugin_name: &str,
    file_path: &Path,
    event_type: Option<&str>,
) -> Result<()> {
    let owner = runtime
        .loaded_info(plugin_name)
        .context("unavailable library plugin")?;
    let size_bytes = std::fs::metadata(file_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let path_str = file_path.to_string_lossy().into_owned();
    let lib_str = lib_root.to_string_lossy().into_owned();

    // Ask the owning plugin to extract any quality label from the filename; host never parses media names.
    let stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let quality = if !stem.is_empty() && !is_ignored_sidecar(file_path) {
        runtime
            .parse_release(plugin_name, stem)
            .await
            .ok()
            .and_then(|p| p.quality)
    } else {
        None
    };

    owner.generation.check()?;
    db.upsert_library_file(
        &lib_str,
        plugin_name,
        &path_str,
        size_bytes,
        quality.as_deref(),
    )
    .await?;

    if let Some(ev) = event_type {
        db.record_file_event(&path_str, ev, Some(size_bytes))
            .await?;
    }
    tracing::trace!(
        path = %path_str,
        plugin = %plugin_name,
        size_bytes,
        quality = ?quality,
        event_type = ?event_type,
        "observed library file"
    );
    Ok(())
}

/// Lists observed non-sidecar files for `plugin_name` (or all plugins) along
/// with plugin-parsed titles/properties and whether each is already tracked.
pub async fn list_discovered_files(
    db: &Database,
    runtime: &dyn PluginRuntime,
    plugin_filter: Option<&str>,
) -> Result<Vec<DiscoveredFileView>> {
    let plugins = runtime.list_loaded();
    let catalogs = db.catalogs(&plugins).await?;
    let roots = db.list_libraries().await?;
    let rows = db.list_library_files(None).await?;
    let mut links = std::collections::HashMap::<i64, Vec<i64>>::new();
    let mut entities = std::collections::HashMap::<i64, Vec<i64>>::new();
    for (file, media, entity) in sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT x.file_id,e.media_id,e.id FROM media_file_entities x
         JOIN media_entities e ON e.id=x.entity_id
         JOIN library_files f ON f.id=x.file_id
         ",
    )
    .fetch_all(db.pool())
    .await?
    {
        let ids = links.entry(file).or_default();
        if !ids.contains(&media) {
            ids.push(media);
        }
        entities.entry(file).or_default().push(entity);
    }
    let mut views = Vec::new();
    let mut cached_media = HashMap::new();
    let mut selected = Vec::new();
    for row in rows {
        if is_ignored_sidecar(Path::new(&row.file_path)) {
            continue;
        }
        let Some((plugin_index, loaded)) = plugins
            .iter()
            .enumerate()
            .find(|(_, p)| p.name == row.plugin_name)
        else {
            continue;
        };
        let root = roots
            .iter()
            .find(|l| l.path == row.library_path && l.plugin_name == row.plugin_name);
        let Some(catalog) = catalogs.iter().find(|c| {
            c.plugin_name == row.plugin_name && root.map_or(c.is_default, |r| r.catalog_id == c.id)
        }) else {
            continue;
        };
        if plugin_filter.is_some_and(|filter| filter != row.plugin_name && filter != catalog.slug) {
            continue;
        }
        if !cached_media.contains_key(&catalog.slug) {
            let items = db.list_media_items(Some(&catalog.slug)).await?;
            cached_media.insert(catalog.slug.clone(), MediaIndex::new(items, &loaded.schema));
        }
        selected.push((row, plugin_index, catalog.slug.clone()));
    }
    let plugins = &plugins;
    let mut pending = stream::iter(selected)
        .map(|(row, plugin_index, slug)| async move {
            let schema = &plugins[plugin_index].schema;
            let path = Path::new(&row.file_path);
            let parsed = parse_file_for_plugin(runtime, schema, &row.plugin_name, path)
                .await
                .unwrap_or_else(|_| (fallback_stem(path), serde_json::json!({}), Vec::new()));
            (row, schema, slug, parsed)
        })
        .buffered(runtime.concurrency());
    while let Some((row, schema, slug, (title, suggested_properties, _))) = pending.next().await {
        let index = &cached_media[&slug];
        let suggested_title =
            resolve_title(schema, &title, &suggested_properties, |t| index.exact(t));
        let linked_media_ids = links.remove(&row.id).unwrap_or_default();
        let suggested_media_id = if linked_media_ids.is_empty() {
            index
                .find(schema, &suggested_title, &suggested_properties)
                .map(|item| item.id)
        } else {
            None
        };

        views.push(DiscoveredFileView {
            library_slug: slug,
            file_id: row.id,
            library_path: row.library_path,
            plugin_name: row.plugin_name,
            file_path: row.file_path,
            size_bytes: row.size_bytes,
            quality: row.quality,
            suggested_title,
            suggested_properties,
            already_tracked: !linked_media_ids.is_empty() || suggested_media_id.is_some(),
            linked_entity_ids: entities.remove(&row.id).unwrap_or_default(),
            linked_media_ids,
            suggested_media_id,
        });
    }

    Ok(views)
}

/// Creates a monitored `media_items` entry from an observed `library_files` row,
/// returning the existing row if a matching item is already tracked.
pub async fn add_discovered_file_to_media(
    db: &Database,
    runtime: &dyn PluginRuntime,
    file_id: i64,
) -> Result<MediaItemRow> {
    let file_row = db
        .get_library_file(file_id)
        .await?
        .with_context(|| format!("observed library file {file_id} not found"))?;
    let (loaded, _) = runtime
        .get_loaded(&file_row.plugin_name)
        .with_context(|| format!("plugin '{}' is not loaded", file_row.plugin_name))?;

    let (title, props_val, path) = parse_file_for_plugin(
        runtime,
        &loaded.schema,
        &file_row.plugin_name,
        Path::new(&file_row.file_path),
    )
    .await?;

    if title.trim().is_empty() {
        bail!(
            "plugin '{}' could not parse a title from '{}'",
            file_row.plugin_name,
            file_row.file_path
        );
    }

    let catalog = db.file_catalog(&file_row).await?;
    let existing = MediaIndex::new(
        db.list_media_items(Some(&catalog.slug)).await?,
        &loaded.schema,
    );
    loaded.generation.check()?;
    let title = resolve_title(&loaded.schema, &title, &props_val, |t| existing.exact(t));
    if let Some(found) = existing.find(&loaded.schema, &title, &props_val) {
        db.link_entity_file(found.id, file_id, &path).await?;
        return Ok(found.clone());
    }

    let validated = validate_item_properties_json(&loaded.schema, &props_val, true)?;
    let props_json = serde_json::to_string(&validated)?;
    let item = db
        .insert_in_catalog(
            &catalog,
            &loaded.schema.media_type,
            title.trim(),
            catalog.monitored,
            &props_json,
        )
        .await?;
    db.link_entity_file(item.id, file_id, &path).await?;
    Ok(item)
}

/// Scans a registered library directory and imports all untracked valid media items
/// into `media_items`. Movie copies share an item within each release year.
///
/// Returns `(files_observed, items_added)`.
pub async fn import_discovered_for_library(
    db: &Database,
    runtime: &dyn PluginRuntime,
    library_id: i64,
) -> Result<(usize, usize)> {
    let lib = db
        .get_library(library_id)
        .await?
        .with_context(|| format!("library {library_id} not found"))?;
    let lib_path = Path::new(&lib.path);
    if !lib_path.exists() || !lib_path.is_dir() {
        bail!(
            "library path '{}' does not exist or is not a directory",
            lib_path.display()
        );
    }

    let (loaded, _) = runtime
        .get_loaded(&lib.plugin_name)
        .with_context(|| format!("plugin '{}' is not loaded", lib.plugin_name))?;

    let mut cache = ImportCache::new();
    let import = (loaded.schema.media_type != "movie").then_some((&loaded.schema, &mut cache));
    let files_observed = loaded
        .generation
        .run(scan_files(db, runtime, lib_path, &lib.plugin_name, import))
        .await?;
    // Movie matches require individual confirmation, even when the guess is unique.
    if loaded.schema.media_type == "movie" {
        return Ok((files_observed, 0));
    }
    let files: Vec<LibraryFileRow> = db.list_library_files_for_library_path(&lib.path).await?;
    let catalog = db
        .catalog(&lib.library_slug)
        .await?
        .context("Missing library")?;
    let mut existing = MediaIndex::new(
        db.list_media_items(Some(&catalog.slug)).await?,
        &loaded.schema,
    );
    let mut items_added = 0usize;

    for row in files {
        let p = Path::new(&row.file_path);
        if is_ignored_sidecar(p) {
            continue;
        }
        // Older observations may not have been seen during this walk.
        let (title, props_val, path) = match cache.remove(&row.file_path) {
            Some(parsed) => parsed,
            None => match parse_file_for_plugin(runtime, &loaded.schema, &lib.plugin_name, p).await
            {
                Ok(parsed) => parsed,
                Err(_) => continue,
            },
        };
        if title.trim().is_empty() {
            continue;
        }
        loaded.generation.check()?;
        if let Some(item) = existing.find(&loaded.schema, &title, &props_val) {
            db.link_entity_file(item.id, row.id, &path).await?;
            continue;
        }
        // A title with conflicting required properties cannot be linked safely.
        // Leave the file unlinked and continue importing the rest of the library.
        if existing.exact(&title).is_some() {
            continue;
        }
        let Ok(validated) = validate_item_properties_json(&loaded.schema, &props_val, true) else {
            continue;
        };
        let props_json = serde_json::to_string(&validated)?;
        let inserted = db
            .insert_in_catalog(
                &catalog,
                &loaded.schema.media_type,
                title.trim(),
                catalog.monitored,
                &props_json,
            )
            .await?;
        db.link_entity_file(inserted.id, row.id, &path).await?;
        existing.push(inserted, &loaded.schema);
        items_added += 1;
    }

    Ok((files_observed, items_added))
}

async fn parse_file_for_plugin(
    runtime: &dyn PluginRuntime,
    schema: &MediaSchema,
    plugin_name: &str,
    file_path: &Path,
) -> Result<ParsedFile> {
    let stem = fallback_stem(file_path);
    let parsed_file = runtime.parse_release(plugin_name, &stem).await?;
    Ok(file_properties(runtime, schema, plugin_name, file_path, parsed_file).await)
}

async fn file_properties(
    runtime: &dyn PluginRuntime,
    schema: &MediaSchema,
    plugin_name: &str,
    file_path: &Path,
    parsed_file: crate::plugin::ParsedRelease,
) -> ParsedFile {
    let mut title = parsed_file.media_title.trim().to_owned();
    let properties = properties_to_json_value(&parsed_file.properties);
    let path = schema.entity_path(&properties);
    let mut props_map = keep_item_level_props(schema, properties);

    let missing_required = schema
        .fields
        .iter()
        .any(|f| f.required && !props_map.contains_key(&f.name));

    if (title.is_empty() || missing_required)
        && let Some(parent_name) = file_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        && let Ok(parsed_parent) = runtime.parse_release(plugin_name, parent_name).await
    {
        if title.is_empty() && !parsed_parent.media_title.trim().is_empty() {
            title = parsed_parent.media_title.trim().to_owned();
        }
        let parent_map =
            keep_item_level_props(schema, properties_to_json_value(&parsed_parent.properties));
        for (k, v) in parent_map {
            props_map.entry(k).or_insert(v);
        }
    }

    (title, serde_json::Value::Object(props_map), path)
}

/// Retains only schema fields marked `required` or `searchable` when creating
/// library items from a filename so per-release fields (like episode/season)
/// do not constrain future releases unnecessarily.
fn keep_item_level_props(
    schema: &MediaSchema,
    value: serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let keep_keys: HashSet<&str> = schema
        .fields
        .iter()
        .filter(|f| f.required || f.searchable)
        .map(|f| f.name.as_str())
        .collect();
    let mut out = serde_json::Map::new();
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            if keep_keys.contains(k.as_str()) {
                out.insert(k, v);
            }
        }
    }
    out
}

pub(crate) fn library_title(
    existing: &[MediaItemRow],
    schema: &MediaSchema,
    title: &str,
    props: &serde_json::Value,
) -> String {
    resolve_title(schema, title, props, |t| {
        existing
            .iter()
            .find(|item| item.title.trim().eq_ignore_ascii_case(t))
    })
}

fn resolve_title<'a>(
    schema: &MediaSchema,
    title: &str,
    props: &serde_json::Value,
    lookup: impl Fn(&str) -> Option<&'a MediaItemRow>,
) -> String {
    let title = title.trim();
    let Some(year) = props["year"]
        .as_i64()
        .filter(|_| schema.media_type == "movie")
    else {
        return title.to_owned();
    };
    let suffix = format!(" ({year})");
    let base = title.strip_suffix(&suffix).unwrap_or(title);
    let qualified = format!("{base}{suffix}");
    if let Some(item) = lookup(&qualified) {
        return item.title.clone();
    }
    if let Some(item) = lookup(base) {
        let stored: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        if stored["year"].as_i64().is_some_and(|old| old != year) {
            return format!("{}{suffix}", item.title.trim());
        }
        return item.title.clone();
    }
    title.to_owned()
}

// Preserve row order for ties. Exact display titles and normalized release
// names have different matching rules, particularly for movie remakes.
#[derive(Default)]
struct MediaIndex {
    rows: Vec<MediaItemRow>,
    exact: HashMap<String, usize>,
    normalized: HashMap<String, Vec<usize>>,
    movie_bases: HashMap<String, Option<usize>>,
}

impl MediaIndex {
    fn new(rows: Vec<MediaItemRow>, schema: &MediaSchema) -> Self {
        let mut index = Self::default();
        for row in rows {
            index.push(row, schema);
        }
        index
    }

    fn push(&mut self, row: MediaItemRow, schema: &MediaSchema) {
        let i = self.rows.len();
        self.exact
            .entry(row.title.trim().to_ascii_lowercase())
            .or_insert(i);
        self.normalized
            .entry(normalize_key(&row.title))
            .or_default()
            .push(i);
        if schema.media_type == "movie" {
            let props: serde_json::Value =
                serde_json::from_str(&row.properties_json).unwrap_or_default();
            let base = props["year"]
                .as_i64()
                .and_then(|year| row.title.strip_suffix(&format!(" ({year})")))
                .unwrap_or(&row.title);
            // More than one candidate makes a yearless filename ambiguous.
            self.movie_bases
                .entry(normalize_key(base))
                .and_modify(|id| *id = None)
                .or_insert(Some(i));
        }
        self.rows.push(row);
    }

    fn exact(&self, title: &str) -> Option<&MediaItemRow> {
        self.exact
            .get(&title.trim().to_ascii_lowercase())
            .map(|&i| &self.rows[i])
    }

    fn find(
        &self,
        schema: &MediaSchema,
        title: &str,
        props: &serde_json::Value,
    ) -> Option<&MediaItemRow> {
        let key = normalize_key(title);
        if key.is_empty() {
            return None;
        }
        if schema.media_type == "movie" && props["year"].is_null() {
            return self.movie_bases.get(&key)?.map(|i| &self.rows[i]);
        }
        self.normalized
            .get(&key)?
            .iter()
            .map(|&i| &self.rows[i])
            .find(|row| {
                if !schema.fields.iter().any(|f| f.required) {
                    return true;
                }
                let stored: serde_json::Value =
                    serde_json::from_str(&row.properties_json).unwrap_or_default();
                schema.fields.iter().filter(|f| f.required).all(|f| {
                    let a = stored.get(&f.name);
                    let b = props.get(&f.name);
                    a == b || a.is_none() || b.is_none()
                })
            })
    }
}

fn normalize_key(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn fallback_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned()
}

fn is_ignored_sidecar(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "nfo"
            | "txt"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "srt"
            | "sub"
            | "idx"
            | "vtt"
            | "ass"
            | "json"
            | "toml"
            | "xml"
            | "nzb"
            | "torrent"
            | "ds_store"
    )
}
