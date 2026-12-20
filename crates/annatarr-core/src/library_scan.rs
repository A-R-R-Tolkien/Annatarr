//! Read-only library directory scanning, file discovery, and live watcher commands.
//!
//! Used both by the `fs-watch` subsystem on startup/events and by the local API
//! when a library directory is added, rescanned, or imported into `media_items`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::LibraryConfig;
use crate::db::{Database, LibraryFileRow, MediaItemRow};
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
    if !lib_root.exists() {
        tracing::debug!(path = %lib_root.display(), "library folder does not exist yet; skipping scan");
        return Ok(0);
    }

    let mut count = 0usize;
    let mut stack = vec![lib_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                observe_library_file(db, runtime, lib_root, plugin_name, &path, None).await?;
                count += 1;
            }
        }
    }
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
    Ok(())
}

/// Lists observed non-sidecar files for `plugin_name` (or all plugins) along
/// with plugin-parsed titles/properties and whether each is already tracked.
pub async fn list_discovered_files(
    db: &Database,
    runtime: &dyn PluginRuntime,
    plugin_filter: Option<&str>,
) -> Result<Vec<DiscoveredFileView>> {
    let rows = db.list_library_files(plugin_filter).await?;
    let mut links = std::collections::HashMap::<i64, Vec<i64>>::new();
    let mut entities = std::collections::HashMap::<i64, Vec<i64>>::new();
    for (file, media, entity) in sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT x.file_id,e.media_id,e.id FROM media_file_entities x
         JOIN media_entities e ON e.id=x.entity_id
         JOIN library_files f ON f.id=x.file_id
         WHERE ?1 IS NULL OR f.plugin_name=?1",
    )
    .bind(plugin_filter)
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
    let mut cached_media: std::collections::HashMap<String, Vec<MediaItemRow>> =
        std::collections::HashMap::new();

    for row in rows {
        let file_path = Path::new(&row.file_path);
        if is_ignored_sidecar(file_path) {
            continue;
        }
        let Some((loaded, _)) = runtime.get_loaded(&row.plugin_name) else {
            continue;
        };

        let existing_items = if let Some(items) = cached_media.get(&row.plugin_name) {
            items
        } else {
            let loaded_items = db.list_media_items(Some(&row.plugin_name)).await?;
            cached_media.insert(row.plugin_name.clone(), loaded_items);
            cached_media
                .get(&row.plugin_name)
                .expect("just inserted plugin media items")
        };

        let (suggested_title, suggested_properties, _) =
            parse_file_for_plugin(runtime, &loaded.schema, &row.plugin_name, file_path)
                .await
                .unwrap_or_else(|_| (fallback_stem(file_path), serde_json::json!({}), Vec::new()));

        let suggested_title = library_title(
            existing_items,
            &loaded.schema,
            &suggested_title,
            &suggested_properties,
        );
        let linked_media_ids = links.remove(&row.id).unwrap_or_default();
        let suggested_media_id = if linked_media_ids.is_empty() {
            find_tracked_item(
                existing_items,
                &loaded.schema,
                &suggested_title,
                &suggested_properties,
            )
            .map(|item| item.id)
        } else {
            None
        };

        views.push(DiscoveredFileView {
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

    let existing = db.list_media_items(Some(&file_row.plugin_name)).await?;
    let title = library_title(&existing, &loaded.schema, &title, &props_val);
    if let Some(found) = find_tracked_item(&existing, &loaded.schema, &title, &props_val) {
        db.link_entity_file(found.id, file_id, &path).await?;
        return Ok(found.clone());
    }

    let validated = validate_item_properties_json(&loaded.schema, &props_val, true)?;
    let props_json = serde_json::to_string(&validated)?;
    let item = db
        .insert_media_item(
            &loaded.name,
            &loaded.schema.media_type,
            title.trim(),
            true,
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

    let files_observed = scan_library_dir(db, runtime, lib_path, &lib.plugin_name).await?;
    // Movie matches require individual confirmation, even when the guess is unique.
    if loaded.schema.media_type == "movie" {
        return Ok((files_observed, 0));
    }
    let files: Vec<LibraryFileRow> = db.list_library_files_for_library_path(&lib.path).await?;
    let mut existing = db.list_media_items(Some(&lib.plugin_name)).await?;
    let mut items_added = 0usize;

    for row in files {
        let p = Path::new(&row.file_path);
        if is_ignored_sidecar(p) {
            continue;
        }
        let Ok((title, props_val, path)) =
            parse_file_for_plugin(runtime, &loaded.schema, &lib.plugin_name, p).await
        else {
            continue;
        };
        if title.trim().is_empty() {
            continue;
        }
        if let Some(item) = find_tracked_item(&existing, &loaded.schema, &title, &props_val) {
            db.link_entity_file(item.id, row.id, &path).await?;
            continue;
        }
        // A title with conflicting required properties cannot be linked safely.
        // Leave the file unlinked and continue importing the rest of the library.
        if existing
            .iter()
            .any(|item| item.title.trim().eq_ignore_ascii_case(title.trim()))
        {
            continue;
        }
        let Ok(validated) = validate_item_properties_json(&loaded.schema, &props_val, true) else {
            continue;
        };
        let props_json = serde_json::to_string(&validated)?;
        let inserted = db
            .insert_media_item(
                &loaded.name,
                &loaded.schema.media_type,
                title.trim(),
                true,
                &props_json,
            )
            .await?;
        db.link_entity_file(inserted.id, row.id, &path).await?;
        existing.push(inserted);
        items_added += 1;
    }

    Ok((files_observed, items_added))
}

async fn parse_file_for_plugin(
    runtime: &dyn PluginRuntime,
    schema: &MediaSchema,
    plugin_name: &str,
    file_path: &Path,
) -> Result<(String, serde_json::Value, Vec<(String, String)>)> {
    let stem = fallback_stem(file_path);
    let parsed_file = runtime.parse_release(plugin_name, &stem).await?;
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

    Ok((title, serde_json::Value::Object(props_map), path))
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
    if let Some(item) = existing
        .iter()
        .find(|item| item.title.trim().eq_ignore_ascii_case(&qualified))
    {
        return item.title.clone();
    }
    if let Some(item) = existing
        .iter()
        .find(|item| item.title.trim().eq_ignore_ascii_case(base))
    {
        let stored: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_default();
        if stored["year"].as_i64().is_some_and(|old| old != year) {
            return format!("{}{suffix}", item.title.trim());
        }
        return item.title.clone();
    }
    title.to_owned()
}

fn find_tracked_item<'a>(
    existing: &'a [MediaItemRow],
    schema: &MediaSchema,
    title: &str,
    props: &serde_json::Value,
) -> Option<&'a MediaItemRow> {
    let target = normalize_key(title);
    if target.is_empty() {
        return None;
    }
    if schema.media_type == "movie" && props["year"].is_null() {
        // A yearless file must not default to the unsuffixed original.
        let mut candidates = existing.iter().filter(|item| {
            let stored: serde_json::Value =
                serde_json::from_str(&item.properties_json).unwrap_or_default();
            let base = stored["year"]
                .as_i64()
                .and_then(|year| item.title.strip_suffix(&format!(" ({year})")))
                .unwrap_or(&item.title);
            normalize_key(base) == target
        });
        let first = candidates.next()?;
        return candidates.next().is_none().then_some(first);
    }
    let req_keys: Vec<&str> = schema
        .fields
        .iter()
        .filter(|f| f.required)
        .map(|f| f.name.as_str())
        .collect();

    existing.iter().find(|item| {
        if normalize_key(&item.title) != target {
            return false;
        }
        if req_keys.is_empty() {
            return true;
        }
        let existing_props: serde_json::Value =
            serde_json::from_str(&item.properties_json).unwrap_or_else(|_| serde_json::json!({}));
        req_keys.iter().all(|k| {
            let a = existing_props.get(*k);
            let b = props.get(*k);
            a == b || a.is_none() || b.is_none()
        })
    })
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
