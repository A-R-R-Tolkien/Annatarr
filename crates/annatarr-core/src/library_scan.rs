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
    let media_type = runtime
        .get_loaded(plugin_name)
        .map(|(loaded, _)| loaded.schema.media_type.clone());
    let walk = tokio::task::spawn_blocking(move || {
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if is_hidden_or_system_name(&name.to_string_lossy()) {
                    continue;
                }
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
    let media_type_ref = media_type.as_deref();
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
                if !stem.is_empty() && !is_ignored_file(&path, Some(lib_root), media_type_ref) {
                    let parsed_release = runtime.parse_release(plugin_name, &stem).await.ok();
                    if let Some(ref rel) = parsed_release {
                        observation.quality = rel.quality.clone();
                    }
                    if let Some(schema) = schema {
                        parsed = file_properties_from_optional(
                            runtime,
                            schema,
                            plugin_name,
                            lib_root,
                            &path,
                            parsed_release,
                        )
                        .await;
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
    if is_hidden_or_system_path(file_path, Some(lib_root)) {
        return Ok(());
    }
    let owner = runtime
        .loaded_info(plugin_name)
        .context("unavailable library plugin")?;
    let media_type = runtime
        .get_loaded(plugin_name)
        .map(|(loaded, _)| loaded.schema.media_type);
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
    let quality = if !stem.is_empty()
        && !is_ignored_file(file_path, Some(lib_root), media_type.as_deref())
    {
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
        let Some((plugin_index, loaded)) = plugins
            .iter()
            .enumerate()
            .find(|(_, p)| p.name == row.plugin_name)
        else {
            continue;
        };
        if is_ignored_file(
            Path::new(&row.file_path),
            Some(Path::new(&row.library_path)),
            Some(loaded.schema.media_type.as_str()),
        ) {
            continue;
        }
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
            let lib_root = Path::new(&row.library_path);
            let parsed = parse_file_for_plugin(runtime, schema, &row.plugin_name, lib_root, path)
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

    let file_path = Path::new(&file_row.file_path);
    let lib_root = Path::new(&file_row.library_path);
    if is_ignored_file(
        file_path,
        Some(lib_root),
        Some(loaded.schema.media_type.as_str()),
    ) {
        bail!("ignored non-media file '{}'", file_row.file_path);
    }

    let (title, props_val, path) = parse_file_for_plugin(
        runtime,
        &loaded.schema,
        &file_row.plugin_name,
        lib_root,
        file_path,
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
        if is_ignored_file(p, Some(lib_path), Some(loaded.schema.media_type.as_str())) {
            continue;
        }
        // Older observations may not have been seen during this walk.
        let (title, props_val, path) = match cache.remove(&row.file_path) {
            Some(parsed) => parsed,
            None => match parse_file_for_plugin(
                runtime,
                &loaded.schema,
                &lib.plugin_name,
                lib_path,
                p,
            )
            .await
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
    lib_root: &Path,
    file_path: &Path,
) -> Result<ParsedFile> {
    let stem = fallback_stem(file_path);
    let parsed_file = runtime.parse_release(plugin_name, &stem).await;
    match parsed_file {
        Ok(rel) => Ok(
            file_properties(runtime, schema, plugin_name, lib_root, file_path, Some(rel)).await,
        ),
        Err(err) => {
            if let Some(parsed) = file_properties_from_optional(
                runtime,
                schema,
                plugin_name,
                lib_root,
                file_path,
                None,
            )
            .await
            {
                Ok(parsed)
            } else {
                Err(err)
            }
        }
    }
}

async fn file_properties_from_optional(
    runtime: &dyn PluginRuntime,
    schema: &MediaSchema,
    plugin_name: &str,
    lib_root: &Path,
    file_path: &Path,
    parsed_file: Option<crate::plugin::ParsedRelease>,
) -> Option<ParsedFile> {
    let is_show = schema.media_type == "show";
    let has_hierarchy = !schema.hierarchy.is_empty();
    if parsed_file.is_none() && !(is_show || has_hierarchy) {
        return None;
    }
    let parsed = file_properties(
        runtime,
        schema,
        plugin_name,
        lib_root,
        file_path,
        parsed_file,
    )
    .await;
    if parsed.0.trim().is_empty() {
        None
    } else {
        Some(parsed)
    }
}

async fn file_properties(
    runtime: &dyn PluginRuntime,
    schema: &MediaSchema,
    plugin_name: &str,
    lib_root: &Path,
    file_path: &Path,
    parsed_file: Option<crate::plugin::ParsedRelease>,
) -> ParsedFile {
    let is_show = schema.media_type == "show";
    let has_hierarchy = !schema.hierarchy.is_empty();

    let (mut title, raw_properties) = match parsed_file {
        Some(pf) => (
            pf.media_title.trim().to_owned(),
            properties_to_json_value(&pf.properties),
        ),
        None => (String::new(), serde_json::json!({})),
    };
    let mut path = schema.entity_path(&raw_properties);
    let mut props_map = keep_item_level_props(schema, raw_properties);

    // For hierarchical/show libraries, prefer the top-level show directory under
    // `lib_root` (`<root>/<Show Folder>/...`) so episode-only filenames like
    // `1 - The Rabbit Hole.mkv` never turn into separate TV shows.
    let parent_dirs = relative_parent_dirs(lib_root, file_path);
    let mut extracted_year: Option<i64> = None;

    if (is_show || has_hierarchy) && !parent_dirs.is_empty() {
        let top_dir = &parent_dirs[0];
        if parse_season_folder(top_dir).is_none() {
            let (cleaned, year) = clean_show_title(top_dir);
            if !cleaned.is_empty() {
                title = cleaned;
                extracted_year = year;
            }
        }

        // Fill missing season / episode entity path from subfolders and filename.
        if is_show && has_hierarchy {
            let mut season = path
                .iter()
                .find(|(k, _)| k == "season")
                .and_then(|(_, v)| v.parse::<u32>().ok());
            let mut episode = path
                .iter()
                .find(|(k, _)| k == "episode")
                .and_then(|(_, v)| v.parse::<u32>().ok());

            if season.is_none() {
                for dir in parent_dirs.iter().skip(1) {
                    if let Some(s) = parse_season_folder(dir) {
                        season = Some(s);
                        break;
                    }
                }
            }
            if season.is_none() || episode.is_none() {
                let stem = fallback_stem(file_path);
                let (stem_season, stem_episode) = parse_episode_from_stem(&stem);
                if season.is_none() {
                    season = stem_season;
                }
                if episode.is_none() {
                    episode = stem_episode;
                }
            }
            if season.is_none() && episode.is_some() {
                season = Some(1);
            }
            if let (Some(s), Some(e)) = (season, episode) {
                let mut rebuilt = Vec::new();
                for level in &schema.hierarchy {
                    match level.as_str() {
                        "season" => rebuilt.push(("season".to_owned(), s.to_string())),
                        "episode" => rebuilt.push(("episode".to_owned(), e.to_string())),
                        other => {
                            if let Some((_, existing_val)) = path.iter().find(|(k, _)| k == other) {
                                rebuilt.push((other.to_owned(), existing_val.clone()));
                            }
                        }
                    }
                }
                if !rebuilt.is_empty() {
                    path = rebuilt;
                }
            }
        }
    } else if is_show && !title.is_empty() {
        let (cleaned, year) = clean_show_title(&title);
        if !cleaned.is_empty() {
            title = cleaned;
            extracted_year = year;
        }
    }

    if let Some(year) = extracted_year
        && schema
            .fields
            .iter()
            .any(|f| f.name == "year" && (f.required || f.searchable))
    {
        props_map
            .entry("year".to_owned())
            .or_insert_with(|| serde_json::json!(year));
    }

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
            let candidate = parsed_parent.media_title.trim();
            title = if is_show {
                clean_show_title(candidate).0
            } else {
                candidate.to_owned()
            };
        }
        let parent_map =
            keep_item_level_props(schema, properties_to_json_value(&parsed_parent.properties));
        for (k, v) in parent_map {
            props_map.entry(k).or_insert(v);
        }
    }

    (title, serde_json::Value::Object(props_map), path)
}

fn relative_parent_dirs(lib_root: &Path, file_path: &Path) -> Vec<String> {
    let Ok(rel) = file_path.strip_prefix(lib_root) else {
        return Vec::new();
    };
    let Some(parent) = rel.parent() else {
        return Vec::new();
    };
    parent
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str().map(ToOwned::to_owned),
            _ => None,
        })
        .collect()
}

/// Normalizes a TV show title by stripping trailing metadata ID tags
/// (`{tvdb-...}`, `{tmdb-...}`, `{imdb-...}`, `[tvdb-...]`) and trailing years
/// (`(2001)`, `[2001]`, or bare `2001` when preceded by a non-empty title).
/// Numeric show titles like `24`, `1883`, `1923`, and `11.22.63` are preserved.
fn clean_show_title(raw: &str) -> (String, Option<i64>) {
    let mut s = raw.trim().to_owned();
    let mut year: Option<i64> = None;

    loop {
        let trimmed = s.trim_end();
        if let Some((prefix, tag)) = strip_trailing_bracketed(trimmed, '{', '}') {
            if is_metadata_id_tag(tag) || parse_year_token(tag).is_some() {
                if year.is_none() {
                    year = parse_year_token(tag);
                }
                s = prefix.trim_end().to_owned();
                continue;
            }
        }
        if let Some((prefix, tag)) = strip_trailing_bracketed(trimmed, '[', ']') {
            if is_metadata_id_tag(tag) || parse_year_token(tag).is_some() {
                if year.is_none() {
                    year = parse_year_token(tag);
                }
                s = prefix.trim_end().to_owned();
                continue;
            }
        }
        if let Some((prefix, tag)) = strip_trailing_bracketed(trimmed, '(', ')') {
            if let Some(y) = parse_year_token(tag)
                && !prefix.trim().is_empty()
            {
                if year.is_none() {
                    year = Some(y);
                }
                s = prefix.trim_end().to_owned();
                continue;
            }
        }
        // Strip a bare trailing 4-digit year (e.g. `24 2001` or `A Confession 2019`)
        // only when preceded by whitespace and a non-empty show title.
        if year.is_none()
            && let Some((prefix, last)) = trimmed.rsplit_once(char::is_whitespace)
            && !prefix.trim().is_empty()
            && let Some(y) = parse_year_token(last)
        {
            year = Some(y);
            s = prefix.trim_end().to_owned();
            continue;
        }
        break;
    }

    (s.trim().to_owned(), year)
}

fn strip_trailing_bracketed(s: &str, open: char, close: char) -> Option<(&str, &str)> {
    let inner_end = s.strip_suffix(close)?;
    let open_idx = inner_end.rfind(open)?;
    let prefix = &inner_end[..open_idx];
    let inner = &inner_end[open_idx + open.len_utf8()..];
    Some((prefix, inner.trim()))
}

fn is_metadata_id_tag(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    lower.starts_with("tvdb-")
        || lower.starts_with("tvdbid-")
        || lower.starts_with("tmdb-")
        || lower.starts_with("tmdbid-")
        || lower.starts_with("imdb-")
        || lower.starts_with("imdbid-")
        || lower.starts_with("tvdb:")
        || lower.starts_with("tmdb:")
        || lower.starts_with("imdb:")
}

fn parse_year_token(token: &str) -> Option<i64> {
    if token.len() == 4 && token.bytes().all(|b| b.is_ascii_digit()) {
        let y: i64 = token.parse().ok()?;
        if (1900..=2099).contains(&y) {
            return Some(y);
        }
    }
    None
}

/// Parses season number from folder names like `Season 01`, `Season 1`, `S01`, `S1`, `Specials`.
fn parse_season_folder(name: &str) -> Option<u32> {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower == "specials" || lower == "special" {
        return Some(0);
    }
    if let Some(rest) = lower.strip_prefix("season") {
        let num = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-');
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            return num.parse().ok();
        }
    }
    if let Some(rest) = lower.strip_prefix('s')
        && !rest.is_empty()
        && rest.len() <= 3
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return rest.parse().ok();
    }
    None
}

/// Parses `(Option<season>, Option<episode>)` from common episode filename patterns
/// (`S01E02`, `1x02`, `1 - Title`, `01. Title`, `E01 - Title`, `Episode 1`).
fn parse_episode_from_stem(stem: &str) -> (Option<u32>, Option<u32>) {
    let bytes = stem.as_bytes();
    // 1. Scan for `SxxExx` (case-insensitive).
    for i in 0..bytes.len() {
        if matches!(bytes[i], b's' | b'S')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 1;
            let s_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > s_start && j - s_start <= 3 && j < bytes.len() && matches!(bytes[j], b'e' | b'E') {
                let e_start = j + 1;
                let mut k = e_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > e_start
                    && k - e_start <= 4
                    && (k == bytes.len() || !bytes[k].is_ascii_alphanumeric())
                {
                    if let (Ok(s), Ok(e)) = (
                        stem[s_start..j].parse::<u32>(),
                        stem[e_start..k].parse::<u32>(),
                    ) {
                        return (Some(s), Some(e));
                    }
                }
            }
        }
    }

    // 2. Scan for `1x02` / `01x02`.
    for i in 0..bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - i <= 2 && j < bytes.len() && matches!(bytes[j], b'x' | b'X') {
                let e_start = j + 1;
                let mut k = e_start;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > e_start
                    && k - e_start <= 3
                    && (k == bytes.len() || !bytes[k].is_ascii_alphanumeric())
                {
                    if let (Ok(s), Ok(e)) = (
                        stem[i..j].parse::<u32>(),
                        stem[e_start..k].parse::<u32>(),
                    ) {
                        return (Some(s), Some(e));
                    }
                }
            }
        }
    }

    // 3. Leading episode patterns: `1 - Title`, `01. Title`, `E01 - Title`, `Ep 01`, `Episode 1`.
    let trimmed = stem.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["episode", "ep", "e"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let after_sep = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-');
            let digits_len = after_sep.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_len > 0 && digits_len <= 4 {
                let tail = &after_sep[digits_len..];
                if tail.is_empty() || !tail.as_bytes()[0].is_ascii_alphanumeric() {
                    if let Ok(e) = after_sep[..digits_len].parse::<u32>() {
                        return (None, Some(e));
                    }
                }
            }
        }
    }

    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0 && digits_len <= 3 {
        let rest = &trimmed[digits_len..];
        let rest_trimmed = rest.trim_start();
        if rest_trimmed.starts_with('-')
            || rest_trimmed.starts_with('.')
            || rest_trimmed.starts_with('_')
            || (rest.len() > rest_trimmed.len() && !rest_trimmed.is_empty())
        {
            if let Ok(e) = trimmed[..digits_len].parse::<u32>() {
                return (None, Some(e));
            }
        }
    }

    (None, None)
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

fn is_hidden_or_system_name(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "thumbs.db" | "desktop.ini" | "@eadir" | "ehthumbs.db" | "ehthumbs_vista.db" | "icon\r"
    )
}

fn is_hidden_or_system_path(path: &Path, lib_root: Option<&Path>) -> bool {
    if let Some(root) = lib_root
        && let Ok(rel) = path.strip_prefix(root)
    {
        return rel.components().any(|c| match c {
            std::path::Component::Normal(s) => is_hidden_or_system_name(&s.to_string_lossy()),
            _ => false,
        });
    }
    path.file_name()
        .map(|s| is_hidden_or_system_name(&s.to_string_lossy()))
        .unwrap_or(false)
}

fn is_video_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mkv"
            | "mp4"
            | "m4v"
            | "avi"
            | "mov"
            | "wmv"
            | "ts"
            | "m2ts"
            | "webm"
            | "flv"
            | "mpg"
            | "mpeg"
            | "ogm"
            | "vob"
            | "iso"
    )
}

fn is_ignored_file(path: &Path, lib_root: Option<&Path>, media_type: Option<&str>) -> bool {
    if is_hidden_or_system_path(path, lib_root) || is_ignored_sidecar(path) {
        return true;
    }
    if matches!(media_type, Some("show" | "movie")) && !is_video_extension(path) {
        return true;
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PluginConfig, PluginGrantsConfig};
    use crate::plugin::wasmtime_runtime::WasmtimeRuntime;
    use std::collections::BTreeMap;

    fn show_plugin_config() -> PluginConfig {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        PluginConfig {
            name: "saga".to_owned(),
            path: root.join("plugins/saga/saga.wasm"),
            enabled: true,
            settings: Default::default(),
            grants: PluginGrantsConfig::default(),
        }
    }

    #[test]
    fn hidden_system_and_non_video_files_are_ignored() {
        let root = Path::new("/media/tv");
        assert!(is_ignored_file(
            &root.join(".DS_Store"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("11.22.63/._1 - The Rabbit Hole.mkv"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join(".AppleDouble/show.mkv"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("@eaDir/show.mkv"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("24/Thumbs.db"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("24/desktop.ini"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("24/poster.jpg"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("24/S01E01.srt"),
            Some(root),
            Some("show")
        ));
        assert!(is_ignored_file(
            &root.join("24/tvshow.nfo"),
            Some(root),
            Some("show")
        ));
        // Real video inside a dot-prefixed temp root (like /tmp/.tmpXYZ) must NOT be ignored.
        let tmp_root = Path::new("/tmp/.tmpABC123");
        assert!(!is_ignored_file(
            &tmp_root.join("11.22.63/1 - The Rabbit Hole.mkv"),
            Some(tmp_root),
            Some("show")
        ));
    }

    #[test]
    fn normalizes_show_titles_with_years_and_id_tags() {
        assert_eq!(clean_show_title("24 (2001)"), ("24".to_owned(), Some(2001)));
        assert_eq!(clean_show_title("24 2001"), ("24".to_owned(), Some(2001)));
        assert_eq!(clean_show_title("24"), ("24".to_owned(), None));
        assert_eq!(
            clean_show_title("A Confession (2019)"),
            ("A Confession".to_owned(), Some(2019))
        );
        assert_eq!(
            clean_show_title("A Confession 2019"),
            ("A Confession".to_owned(), Some(2019))
        );
        assert_eq!(
            clean_show_title("24 (2001) {tvdb-76290}"),
            ("24".to_owned(), Some(2001))
        );
        assert_eq!(
            clean_show_title("Doctor Who [2005] [tmdb-57243]"),
            ("Doctor Who".to_owned(), Some(2005))
        );
        assert_eq!(
            clean_show_title("The Office (US) (2005)"),
            ("The Office (US)".to_owned(), Some(2005))
        );
        // Numeric show titles must NOT be stripped.
        assert_eq!(clean_show_title("1883"), ("1883".to_owned(), None));
        assert_eq!(clean_show_title("1923"), ("1923".to_owned(), None));
        assert_eq!(clean_show_title("11.22.63"), ("11.22.63".to_owned(), None));
    }

    #[test]
    fn parses_season_folders_and_episode_stems() {
        assert_eq!(parse_season_folder("Season 01"), Some(1));
        assert_eq!(parse_season_folder("Season 2"), Some(2));
        assert_eq!(parse_season_folder("S03"), Some(3));
        assert_eq!(parse_season_folder("Specials"), Some(0));
        assert_eq!(parse_season_folder("11.22.63"), None);

        assert_eq!(
            parse_episode_from_stem("1 - The Rabbit Hole"),
            (None, Some(1))
        );
        assert_eq!(
            parse_episode_from_stem("8 - The Day in Question"),
            (None, Some(8))
        );
        assert_eq!(parse_episode_from_stem("24.S01E05.1080p"), (Some(1), Some(5)));
        assert_eq!(parse_episode_from_stem("Show 2x09 Pilot"), (Some(2), Some(9)));
        assert_eq!(parse_episode_from_stem("Episode 4 - Finale"), (None, Some(4)));
    }

    #[tokio::test]
    async fn tv_scan_ignores_junk_groups_episodes_by_folder_and_dedupes_years() -> Result<()> {
        let db = Database::open_in_memory().await?;
        let runtime = WasmtimeRuntime::new()?;
        let cfg = show_plugin_config();
        runtime.load_plugin(&cfg, &BTreeMap::new()).await?;

        let dir = tempfile::tempdir()?;
        let root = dir.path();
        // Junk / hidden / sidecar files that must never become shows.
        std::fs::write(root.join(".DS_Store"), b"junk")?;
        std::fs::write(root.join("Thumbs.db"), b"junk")?;
        std::fs::create_dir_all(root.join(".AppleDouble"))?;
        std::fs::write(root.join(".AppleDouble/ghost.mkv"), b"junk")?;

        // 11.22.63 with episode-only filenames (`1 - ...` through `8 - ...`).
        let show1 = root.join("11.22.63/Season 01");
        std::fs::create_dir_all(&show1)?;
        std::fs::write(show1.join("1 - The Rabbit Hole.mkv"), b"ep1")?;
        std::fs::write(show1.join("2 - The Kill Floor.mkv"), b"ep2")?;
        std::fs::write(show1.join("8 - The Day in Question.mkv"), b"ep8")?;
        std::fs::write(show1.join("1 - The Rabbit Hole.srt"), b"subs")?;

        // 24 (2001) and 24 must unify into a single `24` show.
        let show2a = root.join("24 (2001)/Season 01");
        let show2b = root.join("24/Season 02");
        std::fs::create_dir_all(&show2a)?;
        std::fs::create_dir_all(&show2b)?;
        std::fs::write(show2a.join("24.S01E01.mkv"), b"s1e1")?;
        std::fs::write(show2b.join("24.S02E01.mkv"), b"s2e1")?;

        // A Confession (2019) must normalize to `A Confession`.
        let show3 = root.join("A Confession (2019)");
        std::fs::create_dir_all(&show3)?;
        std::fs::write(show3.join("1 - Episode One.mkv"), b"ep1")?;

        let lib = db.upsert_library(root.to_str().unwrap(), &cfg.name).await?;
        let (_observed, added) = import_discovered_for_library(&db, &runtime, lib.id).await?;
        assert_eq!(added, 3);

        let mut items = db.list_media_items(Some("saga")).await?;
        items.sort_by(|a, b| a.title.cmp(&b.title));
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, vec!["11.22.63", "24", "A Confession"]);

        // Verify `.DS_Store`, `Thumbs.db`, and `.AppleDouble` were not even recorded.
        let observed = db.list_library_files_for_plugin("saga").await?;
        assert!(observed.iter().all(|f| !f.file_path.contains(".DS_Store")));
        assert!(observed.iter().all(|f| !f.file_path.contains("Thumbs.db")));
        assert!(observed.iter().all(|f| !f.file_path.contains(".AppleDouble")));

        // Verify `11.22.63` linked all 3 episodes under Season 1.
        let show_112263 = items.iter().find(|i| i.title == "11.22.63").unwrap();
        let linked = db.list_library_file_ids_for_media(show_112263.id).await?;
        assert_eq!(linked.len(), 3);

        Ok(())
    }
}
