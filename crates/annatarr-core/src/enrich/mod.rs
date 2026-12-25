//! Sans-IO metadata enrichment driver loop.
//!
//! Runs off the hot release-evaluation path (on item creation, manual
//! `annatarr media enrich`, or background schedule) and stores validated
//! properties back on `media_items`.

use anyhow::{Context, Result, bail};

use crate::db::{Database, MediaItemRow};
use crate::http::SafeHttpFetcher;
use crate::plugin::{
    EnrichStep, MediaItem, PluginRuntime, json_value_to_properties, properties_to_json_value,
    validate_item_properties_json,
};

/// Drives a plugin's `enrich_step` state machine to completion for one media item.
#[tracing::instrument(skip_all, fields(item_id))]
pub async fn run_enrichment(
    db: &Database,
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    item_id: i64,
) -> Result<MediaItemRow> {
    crate::intent::Dispatcher::new(db, runtime, fetcher, &[])
        .dispatch(crate::intent::RefreshMetadata(item_id)).await
}

pub(crate) async fn execute(
    db: &Database,
    runtime: &dyn PluginRuntime,
    fetcher: &SafeHttpFetcher,
    row: MediaItemRow,
    loaded: crate::plugin::LoadedPlugin,
    policy: crate::plugin::EffectivePolicy,
) -> Result<MediaItemRow> {
    let item_id = row.id;
    let props_val: serde_json::Value =
        serde_json::from_str(&row.properties_json).unwrap_or_else(|_| serde_json::json!({}));
    if loaded.schema.media_type == "movie"
        && props_val["tmdb_id"]
            .as_str()
            .is_none_or(|v| v.trim().is_empty())
    {
        bail!("Choose and confirm a movie match before refreshing metadata.");
    }
    let existing_props = json_value_to_properties(&loaded.schema, &props_val)?;

    let media_item = MediaItem {
        id: row.id as u64,
        title: row.title.clone(),
        monitored: row.monitored != 0,
        properties: existing_props,
    };

    tracing::debug!(
        plugin = %row.plugin_name,
        title = %row.title,
        max_rounds = policy.max_rounds,
        "starting media item enrichment"
    );

    let mut state: Option<Vec<u8>> = None;
    let mut responses = Vec::new();

    for round in 0..policy.max_rounds {
        let step = match loaded
            .generation
            .run(runtime.enrich_step(&row.plugin_name, &media_item, state.as_deref(), &responses))
            .await
        {
            Ok(s) => s,
            Err(err) => {
                loaded.generation.check()?;
                let _ = db
                    .update_media_enrichment(item_id, &row.properties_json, "failed")
                    .await;
                return Err(err);
            }
        };

        match step {
            EnrichStep::Done(new_props) => {
                let mut merged_obj = props_val.as_object().cloned().unwrap_or_default();
                if let serde_json::Value::Object(new_map) = properties_to_json_value(&new_props) {
                    for (k, v) in new_map {
                        merged_obj.insert(k, v);
                    }
                }
                let metadata = merged_obj.remove("entity_metadata");
                let merged_val = validate_item_properties_json(
                    &loaded.schema,
                    &serde_json::Value::Object(merged_obj),
                    false,
                )?;
                let json_str = serde_json::to_string(&merged_val)?;
                loaded.generation.check()?;
                if let Some(metadata) = metadata {
                    store_entities(
                        db,
                        &loaded.generation,
                        &row,
                        &loaded.schema.hierarchy,
                        &json_str,
                        metadata,
                    )
                    .await?;
                } else {
                    db.update_media_enrichment(item_id, &json_str, "ok").await?;
                }
                tracing::info!(
                    plugin = %row.plugin_name,
                    item_id,
                    props_added = new_props.len(),
                    "completed media item enrichment"
                );
                return db
                    .get_media_item(item_id)
                    .await?
                    .context("updated media item disappeared");
            }
            EnrichStep::Failed(msg) => {
                tracing::warn!(
                    plugin = %row.plugin_name,
                    item_id,
                    round,
                    error = %msg,
                    "plugin reported enrichment failure"
                );
                let _ = db
                    .update_media_enrichment(item_id, &row.properties_json, "failed")
                    .await;
                bail!("plugin '{}' enrichment failed: {msg}", row.plugin_name);
            }
            EnrichStep::Need(need) => {
                if need.requests.len() > policy.max_requests_per_step {
                    tracing::warn!(
                        plugin = %row.plugin_name,
                        item_id,
                        round,
                        requests = need.requests.len(),
                        max_requests_per_step = policy.max_requests_per_step,
                        "plugin exceeded max_requests_per_step during enrichment"
                    );
                    let _ = db
                        .update_media_enrichment(item_id, &row.properties_json, "failed")
                        .await;
                    bail!(
                        "plugin '{}' exceeded max_requests_per_step ({} > {})",
                        row.plugin_name,
                        need.requests.len(),
                        policy.max_requests_per_step
                    );
                }
                tracing::debug!(
                    plugin = %row.plugin_name,
                    item_id,
                    round,
                    requests = need.requests.len(),
                    "executing enrichment HTTP requests"
                );
                responses = loaded
                    .generation
                    .run(async { Ok(fetcher.execute_all(&policy, need.requests).await) })
                    .await?;
                state = Some(need.state);
            }
        }
    }

    tracing::warn!(
        plugin = %row.plugin_name,
        item_id,
        max_rounds = policy.max_rounds,
        "plugin enrichment exceeded max rounds"
    );
    let _ = db
        .update_media_enrichment(item_id, &row.properties_json, "failed")
        .await;
    bail!(
        "plugin '{}' enrichment exceeded max rounds ({})",
        row.plugin_name,
        policy.max_rounds
    );
}

// Plugins can return batches of (numeric hierarchy path, title, air date).
// Keep provider data separate from user monitoring flags and local associations.
async fn store_entities(
    db: &Database,
    generation: &crate::plugin::lifecycle::Generation,
    row: &MediaItemRow,
    hierarchy: &[String],
    properties: &str,
    metadata: serde_json::Value,
) -> Result<()> {
    type Entry = (Vec<u32>, Option<String>, Option<String>);
    anyhow::ensure!(
        !hierarchy.is_empty() && hierarchy.len() <= 16,
        "invalid metadata hierarchy"
    );
    let batches: Vec<String> = serde_json::from_value(metadata)?;
    let mut tx = db.pool().begin().await?;
    let updated=sqlx::query("UPDATE media_items SET properties_json=?, enrich_status='ok', enriched_at=? WHERE id=? AND properties_json=? AND title=?")
        .bind(properties).bind(crate::db::now_iso8601()).bind(row.id).bind(&row.properties_json).bind(&row.title)
        .execute(&mut *tx).await?;
    anyhow::ensure!(
        updated.rows_affected() == 1,
        "Title changed during refresh. Please retry."
    );
    let root: i64 =
        sqlx::query_scalar("SELECT id FROM media_entities WHERE media_id=? AND parent_id IS NULL")
            .bind(row.id)
            .fetch_one(&mut *tx)
            .await?;
    let mut count = 0;
    for batch in batches {
        let entries: Vec<Entry> = serde_json::from_str(&batch)?;
        count += entries.len();
        anyhow::ensure!(count <= 10000, "too many child records");
        for (path, title, date) in entries {
            anyhow::ensure!(
                path.len() == hierarchy.len(),
                "incomplete child metadata path"
            );
            let mut parent = root;
            for (kind, value) in hierarchy.iter().zip(path) {
                parent=sqlx::query_scalar("INSERT INTO media_entities(media_id,parent_id,kind,value) VALUES(?,?,?,?)
                    ON CONFLICT(parent_id,kind,value) DO UPDATE SET value=excluded.value RETURNING id")
                    .bind(row.id).bind(parent).bind(kind).bind(value.to_string()).fetch_one(&mut *tx).await?;
            }
            sqlx::query("UPDATE media_entities SET title=?,air_date=? WHERE id=?")
                .bind(title)
                .bind(date)
                .bind(parent)
                .execute(&mut *tx)
                .await?;
        }
    }
    generation.check()?;
    tx.commit().await?;
    tracing::debug!(
        media_id = row.id,
        entities = count,
        "stored enriched child entities"
    );
    Ok(())
}
