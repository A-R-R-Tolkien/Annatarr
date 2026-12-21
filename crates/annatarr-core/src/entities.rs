//! Plugin-defined paths below a tracked media item. A paused parent gates all
//! descendants without erasing their individual choices.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::FromRow;

use crate::{
    db::{Database, LibraryFileRow},
    plugin::MediaSchema,
};

#[derive(Debug, Serialize, Deserialize, FromRow)]
pub struct Entity {
    pub id: i64,
    pub media_id: i64,
    pub parent_id: Option<i64>,
    pub kind: String,
    pub value: String,
    pub monitored: bool,
    pub effective: bool,
    pub depth: i64,
    pub file_count: i64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub air_date: Option<String>,
}

impl MediaSchema {
    /// Never attach a deeper key to the wrong ancestor when a level is absent.
    pub fn entity_path(&self, properties: &Value) -> Vec<(String, String)> {
        self.hierarchy
            .iter()
            .map_while(|key| {
                let value = match properties.get(key)? {
                    Value::String(s) if !s.trim().is_empty() => s.clone(),
                    Value::Number(n) if n.is_i64() => n.to_string(),
                    _ => return None,
                };
                Some((key.clone(), value))
            })
            .collect()
    }
}

impl Database {
    /// Insert missing descendants and associate a file in one transaction.
    /// Repeated calls can attach the same file to multiple paths.
    pub async fn link_entity_file(
        &self,
        media_id: i64,
        file_id: i64,
        path: &[(String, String)],
    ) -> Result<i64> {
        ensure!(path.len() <= 16, "too many levels");
        let mut tx = self.pool().begin().await?;
        let mut parent: i64 = sqlx::query_scalar(
            "SELECT e.id FROM media_entities e JOIN media_items m ON m.id=e.media_id
             JOIN catalog_files f ON f.catalog_id=m.catalog_id
             WHERE e.media_id=? AND e.parent_id IS NULL AND f.id=?",
        )
        .bind(media_id)
        .bind(file_id)
        .fetch_optional(&mut *tx)
        .await?
        .context("missing item or file, or plugin mismatch")?;
        for (kind, value) in path {
            ensure!(
                !kind.trim().is_empty() && !value.trim().is_empty(),
                "empty entity key"
            );
            parent = sqlx::query_scalar(
                "INSERT INTO media_entities(media_id,parent_id,kind,value) VALUES(?,?,?,?)
                 ON CONFLICT(parent_id,kind,value) DO UPDATE SET value=excluded.value RETURNING id",
            )
            .bind(media_id)
            .bind(parent)
            .bind(kind)
            .bind(value)
            .fetch_one(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO media_file_entities(file_id,entity_id) VALUES(?,?) ON CONFLICT DO NOTHING",
        )
        .bind(file_id)
        .bind(parent)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(parent)
    }

    pub async fn media_entities(&self, media_id: i64) -> Result<Vec<Entity>> {
        Ok(sqlx::query_as(
            "WITH RECURSIVE tree(id,media_id,parent_id,kind,value,monitored,effective,depth) AS (
    SELECT e.id,e.media_id,NULL,e.kind,e.value,m.monitored,m.monitored,0
    FROM media_entities e JOIN media_items m ON m.id=e.media_id WHERE e.parent_id IS NULL AND e.media_id=?
    UNION ALL
    SELECT e.id,e.media_id,e.parent_id,e.kind,e.value,e.monitored,
           tree.effective AND e.monitored,tree.depth+1
    FROM tree JOIN media_entities e ON e.parent_id=tree.id
)
SELECT tree.*, meta.title, meta.air_date, (SELECT COUNT(*) FROM media_file_entities WHERE entity_id=tree.id) AS file_count
             FROM tree JOIN media_entities meta ON meta.id=tree.id ORDER BY tree.depth,tree.parent_id,CAST(tree.value AS INTEGER),tree.id")
            .bind(media_id).fetch_all(self.pool()).await?)
    }

    /// Only descendants have independent switches. Root edits use the media API.
    pub async fn monitor_entity(&self, media_id: i64, id: i64, enabled: bool) -> Result<bool> {
        Ok(sqlx::query("UPDATE media_entities SET monitored=? WHERE media_id=? AND id=? AND parent_id IS NOT NULL")
            .bind(enabled).bind(media_id).bind(id).execute(self.pool()).await?.rows_affected()>0)
    }

    /// Follow the supplied path, inheriting the nearest known parent's switch
    /// when a new release has not yet been imported.
    pub async fn resolve_entity(
        &self,
        media_id: i64,
        path: &[(String, String)],
    ) -> Result<(Option<i64>, bool)> {
        let (id,enabled,depth):(i64,bool,i64)=sqlx::query_as(
            "WITH RECURSIVE matched(id,enabled,depth) AS (
                SELECT e.id,m.monitored,0 FROM media_entities e JOIN media_items m ON m.id=e.media_id
                WHERE e.media_id=?1 AND e.parent_id IS NULL
                UNION ALL
                SELECT child.id,matched.enabled AND child.monitored,matched.depth+1
                FROM matched JOIN media_entities child ON child.parent_id=matched.id
                WHERE child.kind=json_extract(?2,'$[' || matched.depth || '][0]')
                  AND child.value=json_extract(?2,'$[' || matched.depth || '][1]')
             ) SELECT id,enabled,depth FROM matched ORDER BY depth DESC LIMIT 1")
            .bind(media_id).bind(serde_json::to_string(path)?).fetch_one(self.pool()).await?;
        Ok(((depth as usize == path.len()).then_some(id), enabled))
    }

    /// Exclude files known to belong to other entities. Unmapped observations
    /// retain the old plugin-wide evaluation until their library is imported.
    pub async fn evaluation_files(
        &self,
        plugin: &str,
        entity: Option<i64>,
    ) -> Result<Vec<LibraryFileRow>> {
        self.catalog_evaluation_files(plugin, entity, None).await
    }

    pub async fn catalog_evaluation_files(
        &self,
        plugin: &str,
        entity: Option<i64>,
        catalog: Option<i64>,
    ) -> Result<Vec<LibraryFileRow>> {
        Ok(sqlx::query_as(
            "SELECT f.* FROM catalog_files f WHERE f.plugin_name=? AND (? IS NULL OR f.catalog_id=?) AND (
                EXISTS (SELECT 1 FROM media_file_entities x WHERE x.file_id=f.id AND x.entity_id=?)
                OR NOT EXISTS (SELECT 1 FROM media_file_entities x WHERE x.file_id=f.id))
            ORDER BY f.file_path",
        )
        .bind(plugin)
        .bind(catalog)
        .bind(catalog)
        .bind(entity)
        .fetch_all(self.pool())
        .await?)
    }
}
