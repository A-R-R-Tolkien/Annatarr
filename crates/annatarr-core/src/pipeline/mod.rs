//! Host-agnostic release evaluation and grab pipeline.
//!
//! Coordinates matching, file comparison, multi-plugin precedence, host-owned
//! deduplication/cap policy, candidate recording, and dispatch to [`Grabber`].

use futures_util::{StreamExt, stream};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::clients::ClientReader;
use crate::db::{Database, ReleaseRow};
use crate::feeds::release_row_to_entry;
use crate::grab::{GrabOutcome, Grabber};
use crate::plugin::{
    FileInfo, LoadedPlugin, MatchDecision, MediaItem, ParsedRelease, PluginRuntime, Verdict,
    VerdictAction, json_value_to_properties,
};

/// Summary statistics from running one pipeline pass.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PipelineSummary {
    /// Releases inspected in this cycle.
    pub releases_processed: usize,
    /// Candidate rows written.
    pub candidates_recorded: usize,
    /// Live grabs sent to clients.
    pub grabs_dispatched: usize,
    /// Dry-run would-grabs logged.
    pub would_grabs: usize,
    /// Releases skipped by policy or plugin verdict.
    pub skipped: usize,
}

struct PluginLibrary {
    plugin: LoadedPlugin,
    catalogs: BTreeMap<i64, Vec<MediaItem>>,
}

struct PluginEval {
    generation: crate::plugin::lifecycle::Generation,
    plugin_name: String,
    media_id: Option<i64>,
    verdict: Verdict,
    parsed: ParsedRelease,
}

/// Evaluates newly ingested releases against bound plugins and dispatches grabs.
pub struct Pipeline {
    db: Database,
    runtime: Arc<dyn PluginRuntime>,
    grabber: Arc<Grabber>,
    max_grabs_per_cycle: AtomicUsize,
}

impl Pipeline {
    /// Creates a new host-agnostic [`Pipeline`].
    pub fn new(
        db: Database,
        runtime: Arc<dyn PluginRuntime>,
        grabber: Arc<Grabber>,
        max_grabs_per_cycle: usize,
    ) -> Self {
        Self {
            db,
            runtime,
            grabber,
            max_grabs_per_cycle: AtomicUsize::new(max_grabs_per_cycle),
        }
    }

    /// Updates the per-cycle grab cap live without restarting the daemon.
    pub fn set_max_grabs_per_cycle(&self, value: usize) {
        self.max_grabs_per_cycle.store(value, Ordering::Relaxed);
    }

    /// Processes a batch of releases against bound plugins (or all enabled plugins).
    #[tracing::instrument(skip_all, fields(releases = releases.len()))]
    pub async fn process_releases(
        &self,
        releases: &[ReleaseRow],
        bound_plugins: Option<&[String]>,
        client_readers: &[Arc<dyn ClientReader>],
    ) -> Result<PipelineSummary> {
        let mut summary = PipelineSummary::default();
        if releases.is_empty() {
            return Ok(summary);
        }

        let all_loaded = self.runtime.list_loaded();
        let active_plugins: Vec<_> = match bound_plugins {
            Some(filter) if !filter.is_empty() => all_loaded
                .into_iter()
                .filter(|p| filter.iter().any(|name| name == &p.name))
                .collect(),
            _ => all_loaded,
        };

        if active_plugins.is_empty() {
            return Ok(summary);
        }

        // Snapshot client queue & history once per cycle via ClientReader only.
        let mut client_titles = BTreeSet::new();
        for reader in client_readers {
            if let Ok(q) = reader.queue().await {
                for item in q {
                    client_titles.insert(normalize_key(&item.title));
                }
            }
            if let Ok(h) = reader.history().await {
                for item in h {
                    client_titles.insert(normalize_key(&item.title));
                }
            }
        }

        tracing::debug!(
            releases = releases.len(),
            plugins = active_plugins.len(),
            client_titles = client_titles.len(),
            "starting release pipeline"
        );

        // One immutable snapshot per pass. Keep catalogs separate even when
        // they use the same plugin and contain identically named items.
        let mut libraries = Vec::with_capacity(active_plugins.len());
        for plugin in active_plugins {
            let monitored_rows = self
                .db
                .list_monitored_by_media_type(&plugin.schema.media_type)
                .await?;

            let mut groups = BTreeMap::<i64, Vec<MediaItem>>::new();
            for row in monitored_rows
                .into_iter()
                .filter(|row| row.plugin_name == plugin.name)
            {
                let props_val: serde_json::Value = serde_json::from_str(&row.properties_json)
                    .unwrap_or_else(|_| serde_json::json!({}));
                let properties = json_value_to_properties(&plugin.schema, &props_val)?;
                groups.entry(row.catalog_id).or_default().push(MediaItem {
                    id: row.id as u64,
                    title: row.title,
                    monitored: row.monitored != 0,
                    properties,
                });
            }

            if groups.is_empty() {
                groups.insert(0, Vec::new());
            }
            libraries.push(PluginLibrary {
                plugin,
                catalogs: groups,
            });
        }

        // Finish a bounded batch before writing in feed order. A suspended
        // evaluation could otherwise hold the only SQLite connection while
        // this consumer waits for it to record the previous verdict.
        let mut pending = stream::iter(releases.chunks(self.runtime.concurrency()))
            .then(|batch| {
                futures_util::future::join_all(
                    batch.iter().map(|row| self.evaluate_release(row, &libraries)),
                )
            })
            .flat_map(stream::iter);
        let mut grabs_this_cycle = 0usize;
        while let Some(result) = pending.next().await {
            let release_row = &releases[summary.releases_processed];
            summary.releases_processed += 1;
            let mut evals = result?;
            // Buffered results may have waited behind an earlier release.
            evals.retain(|eval| eval.generation.active());
            if evals.is_empty() {
                continue;
            }

            // Pick highest-priority action across plugins; ties broken by config order (`<` keeps earlier index).
            let mut winner_idx = 0usize;
            for (idx, eval) in evals.iter().enumerate().skip(1) {
                if eval.verdict.action.priority() > evals[winner_idx].verdict.action.priority() {
                    winner_idx = idx;
                }
            }

            let winner_name = evals[winner_idx].plugin_name.clone();
            let mut candidates = Vec::with_capacity(evals.len());
            for (idx, eval) in evals.iter().enumerate() {
                let parsed_json =
                    serde_json::to_string(&eval.parsed).unwrap_or_else(|_| "{}".to_owned());

                let (recorded_action, recorded_reason) =
                    if idx != winner_idx && eval.verdict.action != VerdictAction::Skip {
                        (
                            VerdictAction::Skip,
                            format!("superseded by higher-priority match from '{winner_name}'"),
                        )
                    } else {
                        (eval.verdict.action, eval.verdict.reason.clone())
                    };

                candidates.push(crate::db::CandidateWrite {
                    media_id: eval.media_id,
                    plugin_name: &eval.plugin_name,
                    action: recorded_action.as_str(),
                    reason: Some(recorded_reason),
                    parsed_json,
                });
            }
            self.db
                .upsert_candidates(release_row.id, &candidates)
                .await?;
            summary.candidates_recorded += candidates.len();

            let winner = &evals[winner_idx];
            if !matches!(
                winner.verdict.action,
                VerdictAction::Grab | VerdictAction::Upgrade
            ) {
                tracing::debug!(
                    release_id = release_row.id,
                    plugin = %winner.plugin_name,
                    action = %winner.verdict.action.as_str(),
                    reason = %winner.verdict.reason,
                    "skipping grab: non-grab verdict"
                );
                summary.skipped += 1;
                continue;
            }

            let Some(media_id) = winner.media_id else {
                tracing::debug!(
                    release_id = release_row.id,
                    plugin = %winner.plugin_name,
                    "skipping grab: winner verdict missing media_id"
                );
                summary.skipped += 1;
                continue;
            };

            // Host-owned policy checks before dispatching to Grabber.
            let Some(item_row) = self.db.get_media_item(media_id).await? else {
                tracing::debug!(
                    release_id = release_row.id,
                    media_id,
                    "skipping grab: media item not found"
                );
                summary.skipped += 1;
                continue;
            };
            if item_row.monitored == 0 {
                tracing::debug!(
                    release_id = release_row.id,
                    media_id,
                    title = %item_row.title,
                    "skipping grab: media item is unmonitored"
                );
                summary.skipped += 1;
                continue;
            }
            if self.db.grab_exists(release_row.id, media_id).await? {
                tracing::debug!(
                    release_id = release_row.id,
                    media_id,
                    "skipping grab: grab already exists"
                );
                summary.skipped += 1;
                continue;
            }
            if client_titles.contains(&normalize_key(&release_row.title)) {
                tracing::info!(
                    release_id = release_row.id,
                    title = %release_row.title,
                    "skipping grab: release already present in download client queue/history"
                );
                summary.skipped += 1;
                continue;
            }
            let max_grabs = self.max_grabs_per_cycle.load(Ordering::Relaxed);
            if grabs_this_cycle >= max_grabs {
                tracing::warn!(
                    cap = max_grabs,
                    release_id = release_row.id,
                    "skipping grab: per-cycle grab cap reached"
                );
                summary.skipped += 1;
                continue;
            }

            if !winner.generation.active() {
                summary.skipped += 1;
                continue;
            }
            match self
                .grabber
                .dispatch_grab(release_row, media_id, winner.verdict.action)
                .await?
            {
                GrabOutcome::DryRunWouldGrab => {
                    summary.would_grabs += 1;
                }
                GrabOutcome::AlreadyGrabbed => {
                    tracing::debug!(
                        release_id = release_row.id,
                        media_id,
                        "skipping grab: already grabbed"
                    );
                    summary.skipped += 1;
                }
                GrabOutcome::Grabbed { .. } => {
                    grabs_this_cycle += 1;
                    summary.grabs_dispatched += 1;
                    client_titles.insert(normalize_key(&release_row.title));
                }
            }
        }

        if summary.grabs_dispatched > 0 || summary.would_grabs > 0 {
            tracing::info!(
                releases_processed = summary.releases_processed,
                candidates_recorded = summary.candidates_recorded,
                grabs_dispatched = summary.grabs_dispatched,
                would_grabs = summary.would_grabs,
                skipped = summary.skipped,
                "completed release pipeline cycle"
            );
        } else {
            tracing::debug!(
                releases_processed = summary.releases_processed,
                candidates_recorded = summary.candidates_recorded,
                grabs_dispatched = summary.grabs_dispatched,
                would_grabs = summary.would_grabs,
                skipped = summary.skipped,
                "completed release pipeline cycle"
            );
        }

        Ok(summary)
    }

    async fn evaluate_release(
        &self,
        release_row: &ReleaseRow,
        libraries: &[PluginLibrary],
    ) -> Result<Vec<PluginEval>> {
        let entry = release_row_to_entry(release_row);
        let mut evals = Vec::new();
        for PluginLibrary { plugin, catalogs } in libraries {
            let start = evals.len();
            for (&catalog_id, library) in catalogs {
                if !plugin.generation.active() {
                    break;
                }
                let match_res = match self
                    .runtime
                    .match_release(&plugin.name, &entry, library)
                    .await
                {
                    Ok(m) => m,
                    Err(err) => {
                        tracing::warn!(
                            plugin = %plugin.name,
                            release_id = release_row.id,
                            error = %err,
                            "plugin match_release failed"
                        );
                        continue;
                    }
                };

                if match_res.decision == MatchDecision::Matched
                    && let Some(item_id) = match_res.matched_item
                {
                    let Some(item) = library.iter().find(|m| m.id == item_id) else {
                        continue;
                    };
                    let properties =
                        crate::plugin::properties_to_json_value(&match_res.parsed.properties);
                    let path = plugin.schema.entity_path(&properties);
                    let (entity, monitored) = self.db.resolve_entity(item_id as i64, &path).await?;
                    if !monitored {
                        tracing::debug!(
                            plugin = %plugin.name,
                            release_id = release_row.id,
                            catalog_id,
                            media_id = item_id,
                            "skipping matched release: entity or ancestor is unmonitored"
                        );
                        evals.push(PluginEval {
                            generation: plugin.generation.clone(),
                            plugin_name: plugin.name.clone(),
                            media_id: Some(item_id as i64),
                            verdict: Verdict {
                                action: VerdictAction::Skip,
                                reason: "Entity or ancestor is unmonitored".into(),
                            },
                            parsed: match_res.parsed,
                        });
                        continue;
                    }
                    let existing_rows = self
                        .db
                        .catalog_evaluation_files(&plugin.name, entity, Some(catalog_id))
                        .await?;
                    tracing::trace!(
                        plugin = %plugin.name,
                        release_id = release_row.id,
                        catalog_id,
                        media_id = item_id,
                        existing_files = existing_rows.len(),
                        "evaluating matched release against existing files"
                    );
                    let existing: Vec<FileInfo> = existing_rows
                        .into_iter()
                        .map(|f| FileInfo {
                            path: f.file_path,
                            size_bytes: f.size_bytes as u64,
                            quality: f.quality,
                        })
                        .collect();

                    if !plugin.generation.active() {
                        break;
                    }
                    let verdict = match self
                        .runtime
                        .evaluate(&plugin.name, &entry, &match_res.parsed, item, &existing)
                        .await
                    {
                        Ok(v) => v,
                        Err(err) => {
                            tracing::warn!(
                                plugin = %plugin.name,
                                release_id = release_row.id,
                                error = %err,
                                "plugin evaluate failed"
                            );
                            continue;
                        }
                    };

                    tracing::debug!(
                        plugin = %plugin.name,
                        release_id = release_row.id,
                        catalog_id,
                        media_id = item_id,
                        action = %verdict.action.as_str(),
                        reason = %verdict.reason,
                        "plugin evaluated release"
                    );
                    evals.push(PluginEval {
                        generation: plugin.generation.clone(),
                        plugin_name: plugin.name.clone(),
                        media_id: Some(item_id as i64),
                        verdict,
                        parsed: match_res.parsed,
                    });
                } else {
                    tracing::trace!(
                        plugin = %plugin.name,
                        release_id = release_row.id,
                        catalog_id,
                        reason = %match_res.reason,
                        "release did not match library item"
                    );
                    evals.push(PluginEval {
                        generation: plugin.generation.clone(),
                        plugin_name: plugin.name.clone(),
                        media_id: None,
                        verdict: Verdict {
                            action: VerdictAction::Skip,
                            reason: match_res.reason,
                        },
                        parsed: match_res.parsed,
                    });
                }
            }
            // The existing release policy records one winning verdict per plugin.
            if evals.len() > start + 1 {
                let mut best = start;
                for i in start + 1..evals.len() {
                    if evals[i].verdict.action.priority() > evals[best].verdict.action.priority() {
                        best = i;
                    }
                }
                evals.swap(start, best);
                evals.truncate(start + 1);
            }
        }

        Ok(evals)
    }
}

fn normalize_key(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}
