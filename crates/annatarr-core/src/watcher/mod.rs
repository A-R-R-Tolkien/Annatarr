//! Read-only filesystem watcher for local media library folders.
//!
//! Observes `created`, `modified`, and `deleted` events via `notify`, writes
//! rows to `file_events`, and maintains `library_files` for plugin `evaluate`.
//! Never moves, renames, or modifies media files in v1.

use std::sync::Arc;

use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::config::LibraryConfig;
use crate::db::Database;
use crate::library_scan::{WatcherCommand, observe_library_file, scan_library_dir};
use crate::plugin::PluginRuntime;

/// Performs an initial read-only scan of all configured/persisted library directories.
pub async fn scan_libraries(
    db: &Database,
    runtime: &dyn PluginRuntime,
    libraries: &[LibraryConfig],
) -> Result<usize> {
    let mut count = 0usize;
    for lib in libraries {
        count += scan_library_dir(db, runtime, &lib.path, &lib.plugin).await?;
    }
    Ok(count)
}

/// Starts the background filesystem watcher across all library paths and
/// processes dynamic [`WatcherCommand`] updates when libraries are added or removed.
pub fn spawn_library_watcher(
    db: Database,
    runtime: Arc<dyn PluginRuntime>,
    mut libraries: Vec<LibraryConfig>,
    mut cmd_rx: mpsc::UnboundedReceiver<WatcherCommand>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<notify::Event>();

    let mut watcher: RecommendedWatcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(ev) => {
                let _ = tx.send(ev);
            }
            Err(err) => {
                tracing::warn!(error = %err, "filesystem watcher error");
            }
        })
        .context("failed to initialize filesystem watcher")?;

    for lib in &libraries {
        watch_path_if_exists(&mut watcher, lib);
    }

    let handle = tokio::spawn(async move {
        let mut watcher = watcher;
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    if let Some(cmd) = maybe_cmd {
                        match cmd {
                            WatcherCommand::Watch(lib) => {
                                watch_path_if_exists(&mut watcher, &lib);
                                if !libraries.iter().any(|l| l.path == lib.path) {
                                    libraries.push(lib);
                                } else if let Some(existing) = libraries.iter_mut().find(|l| l.path == lib.path) {
                                    existing.plugin = lib.plugin;
                                }
                            }
                            WatcherCommand::Unwatch(path) => {
                                if let Err(err) = watcher.unwatch(&path) {
                                    tracing::warn!(path = %path.display(), error = %err, "failed to unwatch library directory");
                                } else {
                                    tracing::info!(path = %path.display(), "stopped watching library directory");
                                }
                                libraries.retain(|l| l.path != path);
                            }
                        }
                    }
                }
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    let event_type = match ev.kind {
                        EventKind::Create(_) => Some("created"),
                        EventKind::Modify(_) => Some("modified"),
                        EventKind::Remove(_) => Some("deleted"),
                        _ => None,
                    };
                    let Some(ev_type) = event_type else {
                        continue;
                    };
                    for path in ev.paths {
                        let matching_lib = libraries.iter().find(|l| path.starts_with(&l.path));
                        if ev_type == "deleted" {
                            let path_str = path.to_string_lossy().into_owned();
                            tracing::debug!(path = %path_str, event = ev_type, "library file event");
                            if let Err(err) = db.record_file_event(&path_str, "deleted", None).await {
                                tracing::warn!(path = %path_str, error = %err, "failed to record deleted file event");
                            }
                            if let Err(err) = db.remove_library_file(&path_str).await {
                                tracing::warn!(path = %path_str, error = %err, "failed to remove library file record");
                            }
                        } else if path.is_file()
                            && let Some(lib) = matching_lib
                        {
                            tracing::trace!(path = %path.display(), event = ev_type, plugin = %lib.plugin, "library file event");
                            if let Err(err) = observe_library_file(
                                &db,
                                runtime.as_ref(),
                                &lib.path,
                                &lib.plugin,
                                &path,
                                Some(ev_type),
                            )
                            .await
                            {
                                tracing::warn!(path = %path.display(), event = ev_type, error = %err, "failed to observe library file event");
                            }
                        }
                    }
                }
            }
        }
    });

    Ok(handle)
}

fn watch_path_if_exists(watcher: &mut RecommendedWatcher, lib: &LibraryConfig) {
    if lib.path.exists() {
        if let Err(err) = watcher.watch(&lib.path, RecursiveMode::Recursive) {
            tracing::warn!(path = %lib.path.display(), error = %err, "failed to watch library directory");
        } else {
            tracing::info!(path = %lib.path.display(), plugin = %lib.plugin, "watching library directory");
        }
    } else {
        tracing::warn!(path = %lib.path.display(), "library directory does not exist; skipping fs watch");
    }
}
