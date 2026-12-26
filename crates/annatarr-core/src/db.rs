//! SQLite persistence layer, migrations, and query helpers.

use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};

pub(crate) struct CandidateWrite<'a> {
    pub media_id: Option<i64>,
    pub plugin_name: &'a str,
    pub action: &'a str,
    pub reason: Option<String>,
    pub parsed_json: String,
}

pub(crate) struct FileObservation {
    pub path: String,
    pub size: i64,
    pub quality: Option<String>,
}

/// Embedded SQL migrations from the workspace `migrations/` directory.
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

fn media_write_error(error: sqlx::Error) -> anyhow::Error {
    if error
        .as_database_error()
        .is_some_and(|e| e.is_unique_violation())
    {
        anyhow::anyhow!("This title already exists in this library.")
    } else {
        anyhow::Error::new(error).context("failed to save media item")
    }
}

/// Database handle wrapping an SQLx SQLite connection pool.
#[derive(Debug, Clone)]
pub struct Database {
    pool: SqlitePool,
}

/// Stored release row from `releases`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ReleaseRow {
    /// Primary key.
    pub id: i64,
    /// Indexer or feed name.
    pub indexer: String,
    /// Raw release title.
    pub title: String,
    /// Release link (`.torrent`, `.nzb`, or `magnet:` URI).
    pub link: String,
    /// ISO 8601 published timestamp.
    pub published: String,
    /// ISO 8601 fetched timestamp.
    pub fetched_at: String,
    /// Raw feed entry JSON payload.
    pub raw_json: String,
}

/// Stored media item row from `media_items`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MediaItemRow {
    pub catalog_id: i64,
    pub library_slug: String,
    /// Primary key.
    pub id: i64,
    /// Name of the owning plugin.
    pub plugin_name: String,
    /// Opaque media type label declared by the plugin schema.
    pub media_type: String,
    /// Display title.
    pub title: String,
    /// Non-zero when monitored.
    pub monitored: i64,
    /// JSON object/array of validated properties.
    pub properties_json: String,
    /// Last enrichment status (`ok`, `failed`, or `NULL`).
    pub enrich_status: Option<String>,
    /// ISO 8601 timestamp of last enrichment.
    pub enriched_at: Option<String>,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
}

/// Stored candidate verdict row from `candidates`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct CandidateRow {
    /// Primary key.
    pub id: i64,
    /// Foreign key to `releases.id`.
    pub release_id: i64,
    /// Matched `media_items.id`, if any.
    pub media_id: Option<i64>,
    /// Evaluating plugin name.
    pub plugin_name: String,
    /// Verdict action (`skip`, `grab`, `upgrade`, `manual-review`).
    pub action: String,
    /// Human-readable reason string.
    pub reason: Option<String>,
    /// Serialized `ParsedRelease` JSON.
    pub parsed_json: String,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
}

/// Stored grab row from `grabs`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct GrabRow {
    /// Primary key.
    pub id: i64,
    /// Foreign key to `releases.id`.
    pub release_id: i64,
    /// Foreign key to `media_items.id`.
    pub media_id: Option<i64>,
    /// Download client type (`qbittorrent`, `sabnzbd`, `mock`, etc.).
    pub client_type: String,
    /// Client-assigned opaque reference/hash.
    pub client_ref: Option<String>,
    /// Grab lifecycle state (`approved`, `grabbed`, `downloading`, `completed`, `failed`, `rejected`).
    pub state: String,
    /// Non-zero if recorded under dry-run mode.
    pub dry_run: i64,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
    /// ISO 8601 last update timestamp.
    pub updated_at: String,
}

/// Stored filesystem observation event from `file_events`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FileEventRow {
    /// Primary key.
    pub id: i64,
    /// Observed file path.
    pub path: String,
    /// Event type (`created`, `modified`, `deleted`).
    pub event_type: String,
    /// File size in bytes if available.
    pub size_bytes: Option<i64>,
    /// ISO 8601 detection timestamp.
    pub detected_at: String,
}

/// Stored observed library file record from `library_files`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LibraryFileRow {
    /// Primary key.
    pub id: i64,
    /// Configured library root path.
    pub library_path: String,
    /// Plugin owning this library.
    pub plugin_name: String,
    /// Observed file path.
    pub file_path: String,
    /// File size in bytes.
    pub size_bytes: i64,
    /// Optional quality label derived by plugin/host.
    pub quality: Option<String>,
    /// ISO 8601 update timestamp.
    pub updated_at: String,
}

/// Stored download client snapshot row from `client_snapshots`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ClientSnapshotRow {
    /// Primary key.
    pub id: i64,
    /// Client identifier (`qbittorrent`, `sabnzbd`).
    pub client_type: String,
    /// ISO 8601 snapshot timestamp.
    pub snapshot_at: String,
    /// JSON snapshot of queue + history items.
    pub payload_json: String,
}

/// Stored feed poll execution log row from `feed_polls`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FeedPollRow {
    /// Primary key.
    pub id: i64,
    /// Redacted feed URL.
    pub feed_url: String,
    /// ISO 8601 timestamp.
    pub polled_at: String,
    /// Poll status (`ok` or `error`).
    pub status: String,
    /// Optional error message.
    pub error: Option<String>,
    /// Number of newly inserted releases.
    pub entries_new: i64,
}

/// Stored outbound HTTP audit row from `http_audit`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct HttpAuditRow {
    /// Primary key.
    pub id: i64,
    /// Requesting plugin or subsystem name.
    pub plugin_name: String,
    /// Redacted target URL.
    pub url: String,
    /// HTTP status code if a response was received.
    pub status: Option<i64>,
    /// Response body byte length.
    pub bytes: Option<i64>,
    /// Non-zero if served from cache.
    pub cached: i64,
    /// ISO 8601 timestamp.
    pub at: String,
}

/// Stored indexer definition row from `definitions`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct DefinitionRow {
    /// Primary key.
    pub id: i64,
    /// Unique definition name.
    pub name: String,
    /// Definition kind (`torznab`, `newznab`, `plugin`, `declarative`).
    pub kind: String,
    /// Current definition version.
    pub version: String,
    /// Previous version for rollback.
    pub previous_version: Option<String>,
    /// SHA-256 hex digest of definition file(s).
    pub sha256: String,
    /// Optional source URL or path.
    pub source: Option<String>,
    /// ISO 8601 install timestamp.
    pub installed_at: String,
}

/// Stored cached indexer capability row from `indexer_caps`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct IndexerCapsRow {
    /// Indexer name.
    pub indexer_name: String,
    /// Redacted indexer URL.
    pub url: String,
    /// Serialized capability JSON.
    pub caps_json: String,
    /// ISO 8601 fetch timestamp.
    pub fetched_at: String,
}

/// Stored watched library directory from `libraries`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LibraryRow {
    pub catalog_id: i64,
    pub library_slug: String,
    /// Primary key.
    pub id: i64,
    /// Filesystem directory path.
    pub path: String,
    /// Bound plugin name.
    pub plugin_name: String,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
}

/// Library directory with observed file count for API/Web UI display.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LibraryView {
    pub catalog_id: i64,
    pub library_slug: String,
    /// Primary key.
    pub id: i64,
    /// Filesystem directory path.
    pub path: String,
    /// Bound plugin name.
    pub plugin_name: String,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
    /// Number of observed files recorded for this library.
    pub file_count: i64,
}

impl Database {
    /// Opens (or creates) a file-backed SQLite database and runs all pending migrations.
    pub async fn open(path: &Path) -> Result<Self> {
        tracing::debug!(path = %path.display(), "opening sqlite database");
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory '{}'", parent.display())
            })?;
        }
        let conn_str = format!("sqlite://{}", path.display());
        let opts = SqliteConnectOptions::from_str(&conn_str)
            .with_context(|| format!("invalid sqlite connection string '{conn_str}'"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await
            .with_context(|| format!("failed to open sqlite database '{}'", path.display()))?;

        let db = Self { pool };
        db.migrate().await?;
        tracing::info!(path = %path.display(), "sqlite database ready");
        Ok(db)
    }

    /// Opens an in-memory SQLite database (single connection) and runs all migrations.
    pub async fn open_in_memory() -> Result<Self> {
        tracing::debug!("opening in-memory sqlite database");
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .context("failed to open in-memory sqlite database")?;

        let db = Self { pool };
        db.migrate().await?;
        Ok(db)
    }

    /// Runs embedded numbered migrations from `migrations/`.
    pub async fn migrate(&self) -> Result<()> {
        tracing::debug!("running database migrations");
        MIGRATOR
            .run(&self.pool)
            .await
            .context("failed to run database migrations")?;
        tracing::debug!("database migrations complete");
        Ok(())
    }

    /// Returns the underlying SQLx pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Inserts a release if `(indexer, link)` does not already exist.
    ///
    /// Returns `Some(id)` when a new row was inserted, or `None` if it was already present.
    pub async fn insert_release_if_new(
        &self,
        indexer: &str,
        title: &str,
        link: &str,
        published: &str,
        raw_json: &str,
    ) -> Result<Option<i64>> {
        let now = now_iso8601();
        let res = sqlx::query(
            "INSERT OR IGNORE INTO releases (indexer, title, link, published, fetched_at, raw_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(indexer)
        .bind(title)
        .bind(link)
        .bind(published)
        .bind(&now)
        .bind(raw_json)
        .execute(&self.pool)
        .await
        .context("failed to insert release")?;

        if res.rows_affected() == 0 {
            Ok(None)
        } else {
            Ok(Some(res.last_insert_rowid()))
        }
    }

    pub(crate) async fn release_id(&self, indexer: &str, link: &str) -> Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT id FROM releases WHERE indexer=? AND link=?")
                .bind(indexer)
                .bind(link)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Lists releases ordered newest first.
    pub async fn list_releases(&self, limit: i64) -> Result<Vec<ReleaseRow>> {
        sqlx::query_as::<_, ReleaseRow>(
            "SELECT id, indexer, title, link, published, fetched_at, raw_json
             FROM releases ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to list releases")
    }

    /// Fetches a single release by ID.
    pub async fn get_release(&self, id: i64) -> Result<Option<ReleaseRow>> {
        sqlx::query_as::<_, ReleaseRow>(
            "SELECT id, indexer, title, link, published, fetched_at, raw_json
             FROM releases WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to load release")
    }

    /// Inserts a new media item and returns its row.
    pub async fn insert_media_item(
        &self,
        plugin_name: &str,
        media_type: &str,
        title: &str,
        monitored: bool,
        properties_json: &str,
    ) -> Result<MediaItemRow> {
        let catalog = self.default_catalog(plugin_name, plugin_name).await?;
        self.insert_in_catalog(&catalog, media_type, title, monitored, properties_json)
            .await
    }

    pub async fn insert_in_catalog(
        &self,
        catalog: &crate::catalog::Catalog,
        media_type: &str,
        title: &str,
        monitored: bool,
        properties_json: &str,
    ) -> Result<MediaItemRow> {
        let plugin_name = &catalog.plugin_name;
        let mut props: serde_json::Value = serde_json::from_str(properties_json)?;
        if !catalog.quality.is_empty() && props.get("quality_cutoff").is_none() {
            props["quality_cutoff"] = serde_json::Value::String(catalog.quality.clone());
        }
        let properties_json = serde_json::to_string(&props)?;
        let now = now_iso8601();
        let monitored_int: i64 = if monitored { 1 } else { 0 };
        let res = sqlx::query(
            "INSERT INTO media_items (plugin_name, media_type, title, monitored, properties_json, created_at,catalog_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6,?7)",
        )
        .bind(plugin_name)
        .bind(media_type)
        .bind(title)
        .bind(monitored_int)
        .bind(properties_json)
        .bind(&now)
        .bind(catalog.id)
        .execute(&self.pool)
        .await
        .map_err(media_write_error)?;

        let id = res.last_insert_rowid();
        self.get_media_item(id)
            .await?
            .context("inserted media item missing")
    }

    /// Updates an existing media item's title, monitored flag, and properties JSON.
    pub async fn update_media_item(
        &self,
        id: i64,
        title: &str,
        monitored: bool,
        properties_json: &str,
    ) -> Result<Option<MediaItemRow>> {
        let monitored_int: i64 = if monitored { 1 } else { 0 };
        let res = sqlx::query(
            "UPDATE media_items SET title = ?1, monitored = ?2, properties_json = ?3 WHERE id = ?4",
        )
        .bind(title)
        .bind(monitored_int)
        .bind(properties_json)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(media_write_error)?;

        if res.rows_affected() == 0 {
            Ok(None)
        } else {
            self.get_media_item(id).await
        }
    }

    /// Updates enrichment status, timestamp, and merged properties JSON on a media item.
    pub async fn update_media_enrichment(
        &self,
        id: i64,
        properties_json: &str,
        status: &str,
    ) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "UPDATE media_items SET properties_json = ?1, enrich_status = ?2, enriched_at = ?3 WHERE id = ?4",
        )
        .bind(properties_json)
        .bind(status)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("failed to update media enrichment")?;
        Ok(())
    }

    /// Deletes a media item by ID (along with dependent candidates/grabs).
    pub async fn delete_media_item(&self, id: i64) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM grabs WHERE media_id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("failed to delete dependent grabs")?;
        sqlx::query("DELETE FROM candidates WHERE media_id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("failed to delete dependent candidates")?;
        let res = sqlx::query("DELETE FROM media_items WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("failed to delete media item")?;
        tx.commit().await?;
        Ok(res.rows_affected() > 0)
    }

    /// Fetches a media item by ID.
    pub async fn get_media_item(&self, id: i64) -> Result<Option<MediaItemRow>> {
        sqlx::query_as::<_, MediaItemRow>("SELECT * FROM catalog_media WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .context("failed to get media item")
    }

    /// Lists all media items, optionally filtered by `plugin_name`.
    pub async fn list_media_items(&self, plugin_name: Option<&str>) -> Result<Vec<MediaItemRow>> {
        match plugin_name {
            Some(plugin) => {
                sqlx::query_as::<_, MediaItemRow>(
                    "SELECT * FROM catalog_media WHERE plugin_name = ?1 OR library_slug = ?1 ORDER BY id ASC",
                )
                .bind(plugin)
                .fetch_all(&self.pool)
                .await
                .context("failed to list media items by plugin")
            }
            None => {
                sqlx::query_as::<_, MediaItemRow>(
                    "SELECT * FROM catalog_media ORDER BY id ASC",
                )
                .fetch_all(&self.pool)
                .await
                .context("failed to list media items")
            }
        }
    }

    /// Lists monitored media items of a given opaque `media_type`.
    pub async fn list_monitored_by_media_type(
        &self,
        media_type: &str,
    ) -> Result<Vec<MediaItemRow>> {
        sqlx::query_as::<_, MediaItemRow>(
            "SELECT * FROM catalog_media WHERE media_type = ?1 AND monitored != 0 ORDER BY id ASC",
        )
        .bind(media_type)
        .fetch_all(&self.pool)
        .await
        .context("failed to list monitored media items")
    }

    /// Inserts or updates a candidate verdict for `(release_id, plugin_name)`.
    pub async fn upsert_candidate(
        &self,
        release_id: i64,
        media_id: Option<i64>,
        plugin_name: &str,
        action: &str,
        reason: Option<&str>,
        parsed_json: &str,
    ) -> Result<i64> {
        let row = CandidateWrite {
            media_id,
            plugin_name,
            action,
            reason: reason.map(str::to_owned),
            parsed_json: parsed_json.to_owned(),
        };
        self.upsert_candidates(release_id, &[row]).await
    }

    // The single-row API needs the ID. Bulk callers only need the write.
    pub(crate) async fn upsert_candidates(
        &self,
        release_id: i64,
        rows: &[CandidateWrite<'_>],
    ) -> Result<i64> {
        let now = now_iso8601();
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO candidates (release_id, media_id, plugin_name, action, reason, parsed_json, created_at) ",
        );
        query.push_values(rows, |mut b, row| {
            b.push_bind(release_id)
                .push_bind(row.media_id)
                .push_bind(row.plugin_name)
                .push_bind(row.action)
                .push_bind(row.reason.as_deref())
                .push_bind(&row.parsed_json)
                .push_bind(&now);
        });
        query.push(
            " ON CONFLICT(release_id, plugin_name) DO UPDATE SET
               media_id = excluded.media_id,
               action = excluded.action,
               reason = excluded.reason,
               parsed_json = excluded.parsed_json RETURNING id",
        );
        let (id,): (i64,) = query
            .build_query_as()
            .fetch_one(&self.pool)
            .await
            .context("failed to upsert candidates")?;
        Ok(id)
    }

    /// Lists candidates ordered newest first.
    pub async fn list_candidates(&self, limit: i64) -> Result<Vec<CandidateRow>> {
        sqlx::query_as::<_, CandidateRow>(
            "SELECT id, release_id, media_id, plugin_name, action, reason, parsed_json, created_at
             FROM candidates ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to list candidates")
    }

    /// Gets a candidate by ID.
    pub async fn get_candidate(&self, id: i64) -> Result<Option<CandidateRow>> {
        sqlx::query_as::<_, CandidateRow>(
            "SELECT id, release_id, media_id, plugin_name, action, reason, parsed_json, created_at
             FROM candidates WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to get candidate")
    }

    /// Updates a candidate's action and reason.
    pub async fn update_candidate_action(
        &self,
        id: i64,
        action: &str,
        reason: Option<&str>,
    ) -> Result<bool> {
        let res = sqlx::query("UPDATE candidates SET action = ?1, reason = ?2 WHERE id = ?3")
            .bind(action)
            .bind(reason)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("failed to update candidate action")?;
        Ok(res.rows_affected() > 0)
    }

    /// An automatic feed poll must never re-submit an existing job.
    pub async fn grab_exists(&self, release_id: i64, media_id: i64) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM grabs WHERE release_id=? AND media_id=?)",
        )
        .bind(release_id)
        .bind(media_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Only confirmed failures may be retried, with a one to sixty minute cooldown.
    pub async fn submission_blocked(
        &self,
        release_id: i64,
        media_id: impl Into<Option<i64>>,
    ) -> Result<bool> {
        let row = sqlx::query_as::<_, (String, i64)>(
            "SELECT state, unixepoch(updated_at) + min(3600, 60 << min(attempts - 1, 6)) - unixepoch()
             FROM grabs WHERE release_id = ?1 AND (media_id IS ?2 OR media_id IS NULL OR ?2 IS NULL) ORDER BY state = 'failed', updated_at DESC LIMIT 1"
        ).bind(release_id).bind(media_id.into()).fetch_optional(&self.pool).await?;
        match &row {
            Some((state, wait)) if state == "failed" => {
                anyhow::ensure!(*wait <= 0, "Retry available in {wait} seconds");
                Ok(false)
            }
            _ => Ok(row.is_some()),
        }
    }

    /// Return all downloads awaiting a terminal client state.
    pub async fn active_grabs(&self) -> Result<Vec<GrabRow>> {
        Ok(sqlx::query_as("SELECT * FROM grabs WHERE state IN ('grabbed','downloading') AND client_ref IS NOT NULL")
            .fetch_all(&self.pool).await?)
    }

    /// Ignore stale poll results if a job has already ended or been resubmitted.
    pub async fn reconcile_grab(&self, grab: &GrabRow, state: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE grabs SET state = ?, updated_at = ? WHERE id = ? AND client_ref = ?
                     AND state IN ('grabbed','downloading') AND updated_at = ?",
        )
        .bind(state)
        .bind(now_iso8601())
        .bind(grab.id)
        .bind(&grab.client_ref)
        .bind(&grab.updated_at)
        .execute(&self.pool)
        .await?;
        let changed = result.rows_affected() == 1;
        tracing::debug!(
            grab_id = grab.id,
            from = %grab.state,
            to = %state,
            changed,
            "reconciled grab state"
        );
        Ok(changed)
    }

    /// Atomically claim a new submission or reclaim a cooled-down failure.
    pub async fn insert_grab(
        &self,
        release_id: i64,
        media_id: impl Into<Option<i64>>,
        client_type: &str,
        client_ref: Option<&str>,
        state: &str,
        dry_run: bool,
    ) -> Result<Option<i64>> {
        let now = now_iso8601();
        let dry_int: i64 = if dry_run { 1 } else { 0 };
        let id = sqlx::query_scalar(
            "INSERT INTO grabs (release_id, media_id, client_type, client_ref, state, dry_run, created_at, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
             WHERE NOT EXISTS (SELECT 1 FROM grabs WHERE release_id = ?1
               AND (media_id IS NULL OR ?2 IS NULL) AND media_id IS NOT ?2 AND state != 'failed')
             ON CONFLICT DO UPDATE SET
                state = 'approved', client_ref = NULL, client_type = excluded.client_type,
                attempts = attempts + 1, updated_at = excluded.updated_at
             WHERE grabs.state = 'failed' AND excluded.state = 'approved'
               AND unixepoch() >= unixepoch(updated_at) + min(3600, 60 << min(attempts - 1, 6))
             RETURNING id",
        )
        .bind(release_id)
        .bind(media_id.into())
        .bind(client_type)
        .bind(client_ref)
        .bind(state)
        .bind(dry_int)
        .bind(&now)
        .bind(&now)
        .fetch_optional(&self.pool)
        .await
        .context("failed to insert grab")?;

        Ok(id)
    }

    /// Updates a grab's state and optional `client_ref`.
    pub async fn update_grab_state(
        &self,
        grab_id: i64,
        state: &str,
        client_ref: Option<&str>,
    ) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "UPDATE grabs SET state = ?1, client_ref = COALESCE(?2, client_ref), updated_at = ?3 WHERE id = ?4",
        )
        .bind(state)
        .bind(client_ref)
        .bind(&now)
        .bind(grab_id)
        .execute(&self.pool)
        .await
        .context("failed to update grab state")?;
        Ok(())
    }

    /// Lists grabs ordered newest first.
    pub async fn list_grabs(&self, limit: i64) -> Result<Vec<GrabRow>> {
        sqlx::query_as::<_, GrabRow>(
            "SELECT id, release_id, media_id, client_type, client_ref, state, dry_run, created_at, updated_at
             FROM grabs ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to list grabs")
    }

    /// Records a filesystem observation event in `file_events`.
    pub async fn record_file_event(
        &self,
        path: &str,
        event_type: &str,
        size_bytes: Option<i64>,
    ) -> Result<i64> {
        let now = now_iso8601();
        let res = sqlx::query(
            "INSERT INTO file_events (path, event_type, size_bytes, detected_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(path)
        .bind(event_type)
        .bind(size_bytes)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("failed to record file event")?;
        Ok(res.last_insert_rowid())
    }

    /// Lists recent file events ordered newest first.
    pub async fn list_file_events(&self, limit: i64) -> Result<Vec<FileEventRow>> {
        sqlx::query_as::<_, FileEventRow>(
            "SELECT id, path, event_type, size_bytes, detected_at
             FROM file_events ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to list file events")
    }

    /// Upserts an observed library file in `library_files`.
    pub async fn upsert_library_file(
        &self,
        library_path: &str,
        plugin_name: &str,
        file_path: &str,
        size_bytes: i64,
        quality: Option<&str>,
    ) -> Result<()> {
        self.upsert_library_files(
            library_path,
            plugin_name,
            &[FileObservation {
                path: file_path.to_owned(),
                size: size_bytes,
                quality: quality.map(str::to_owned),
            }],
        )
        .await
    }

    pub(crate) async fn upsert_library_files(
        &self,
        library_path: &str,
        plugin_name: &str,
        rows: &[FileObservation],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let now = now_iso8601();
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO library_files (library_path, plugin_name, file_path, size_bytes, quality, updated_at) ",
        );
        query.push_values(rows, |mut b, row| {
            b.push_bind(library_path)
                .push_bind(plugin_name)
                .push_bind(&row.path)
                .push_bind(row.size)
                .push_bind(row.quality.as_deref())
                .push_bind(&now);
        });
        query.push(
            " ON CONFLICT(file_path) DO UPDATE SET
               library_path = excluded.library_path,
               plugin_name = excluded.plugin_name,
               size_bytes = excluded.size_bytes,
               quality = excluded.quality,
               updated_at = excluded.updated_at",
        );
        query
            .build()
            .execute(&self.pool)
            .await
            .context("failed to upsert library files")?;
        Ok(())
    }

    /// Deletes an observed library file record by path.
    pub async fn remove_library_file(&self, file_path: &str) -> Result<()> {
        sqlx::query("DELETE FROM library_files WHERE file_path = ?1")
            .bind(file_path)
            .execute(&self.pool)
            .await
            .context("failed to delete library file")?;
        Ok(())
    }

    /// Lists observed library files for a given plugin.
    pub async fn list_library_files_for_plugin(
        &self,
        plugin_name: &str,
    ) -> Result<Vec<LibraryFileRow>> {
        sqlx::query_as::<_, LibraryFileRow>(
            "SELECT id, library_path, plugin_name, file_path, size_bytes, quality, updated_at
             FROM library_files WHERE plugin_name = ?1 ORDER BY file_path ASC",
        )
        .bind(plugin_name)
        .fetch_all(&self.pool)
        .await
        .context("failed to list library files")
    }

    /// Fetches a single observed library file by ID.
    pub async fn get_library_file(&self, id: i64) -> Result<Option<LibraryFileRow>> {
        sqlx::query_as::<_, LibraryFileRow>(
            "SELECT id, library_path, plugin_name, file_path, size_bytes, quality, updated_at
             FROM library_files WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to get library file")
    }

    /// Lists observed library files across all plugins or filtered by `plugin_name`.
    pub async fn list_library_files(
        &self,
        plugin_name: Option<&str>,
    ) -> Result<Vec<LibraryFileRow>> {
        match plugin_name {
            Some(plugin) => self.list_library_files_for_plugin(plugin).await,
            None => sqlx::query_as::<_, LibraryFileRow>(
                "SELECT id, library_path, plugin_name, file_path, size_bytes, quality, updated_at
                 FROM library_files ORDER BY file_path ASC",
            )
            .fetch_all(&self.pool)
            .await
            .context("failed to list all library files"),
        }
    }

    /// Lists observed library files belonging to a specific `library_path`.
    pub async fn list_library_files_for_library_path(
        &self,
        library_path: &str,
    ) -> Result<Vec<LibraryFileRow>> {
        sqlx::query_as::<_, LibraryFileRow>(
            "SELECT id, library_path, plugin_name, file_path, size_bytes, quality, updated_at
             FROM library_files WHERE library_path = ?1 ORDER BY file_path ASC",
        )
        .bind(library_path)
        .fetch_all(&self.pool)
        .await
        .context("failed to list library files for library path")
    }

    /// Inserts a download client snapshot.
    pub async fn insert_client_snapshot(
        &self,
        client_type: &str,
        payload_json: &str,
    ) -> Result<i64> {
        let now = now_iso8601();
        let res = sqlx::query(
            "INSERT INTO client_snapshots (client_type, snapshot_at, payload_json)
             VALUES (?1, ?2, ?3)",
        )
        .bind(client_type)
        .bind(&now)
        .bind(payload_json)
        .execute(&self.pool)
        .await
        .context("failed to insert client snapshot")?;
        Ok(res.last_insert_rowid())
    }

    /// Returns the latest snapshot per client type.
    pub async fn list_latest_client_snapshots(&self) -> Result<Vec<ClientSnapshotRow>> {
        sqlx::query_as::<_, ClientSnapshotRow>(
            "SELECT c1.id, c1.client_type, c1.snapshot_at, c1.payload_json
             FROM client_snapshots c1
             INNER JOIN (
               SELECT client_type, MAX(id) AS max_id
               FROM client_snapshots GROUP BY client_type
             ) c2 ON c1.id = c2.max_id
             ORDER BY c1.client_type ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list latest client snapshots")
    }

    /// Records a feed poll result.
    pub async fn record_feed_poll(
        &self,
        feed_url: &str,
        status: &str,
        error: Option<&str>,
        entries_new: i64,
    ) -> Result<i64> {
        let now = now_iso8601();
        let res = sqlx::query(
            "INSERT INTO feed_polls (feed_url, polled_at, status, error, entries_new)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(feed_url)
        .bind(&now)
        .bind(status)
        .bind(error)
        .bind(entries_new)
        .execute(&self.pool)
        .await
        .context("failed to record feed poll")?;
        Ok(res.last_insert_rowid())
    }

    /// Records an HTTP audit entry (with pre-redacted URL).
    pub async fn record_http_audit(
        &self,
        plugin_name: &str,
        url: &str,
        status: Option<i64>,
        bytes: Option<i64>,
        cached: bool,
    ) -> Result<i64> {
        let now = now_iso8601();
        let cached_int: i64 = if cached { 1 } else { 0 };
        let res = sqlx::query(
            "INSERT INTO http_audit (plugin_name, url, status, bytes, cached, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(plugin_name)
        .bind(url)
        .bind(status)
        .bind(bytes)
        .bind(cached_int)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("failed to insert http audit log")?;
        Ok(res.last_insert_rowid())
    }

    /// Lists recent HTTP audit rows.
    pub async fn list_http_audit(&self, limit: i64) -> Result<Vec<HttpAuditRow>> {
        sqlx::query_as::<_, HttpAuditRow>(
            "SELECT id, plugin_name, url, status, bytes, cached, at
             FROM http_audit ORDER BY id DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to list http audit")
    }

    /// Upserts an indexer definition record.
    pub async fn upsert_definition(
        &self,
        name: &str,
        kind: &str,
        version: &str,
        sha256: &str,
        source: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            !name.starts_with("preset:"),
            "definition names beginning with preset: are reserved"
        );
        Self::write_definition(
            &mut *self.pool.acquire().await?,
            name,
            kind,
            version,
            sha256,
            source,
            None,
        )
        .await
    }

    pub(crate) async fn sync_presets(&self, presets: &[crate::indexers::Preset]) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        for preset in presets {
            let json = serde_json::to_string(preset)?;
            Self::write_definition(
                &mut tx,
                &format!("preset:{}", preset.id),
                &preset.kind,
                &preset.version,
                &crate::indexers::sha256_hex(json.as_bytes()),
                preset.endpoint.as_deref(),
                Some(&json),
            )
            .await?;
        }
        let ids: Vec<_> = presets.iter().map(|p| format!("preset:{}", p.id)).collect();
        sqlx::query("DELETE FROM definitions WHERE preset_json IS NOT NULL AND name NOT IN (SELECT value FROM json_each(?1))")
            .bind(serde_json::to_string(&ids)?).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn indexer_presets(&self) -> Result<Vec<crate::indexers::Preset>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT preset_json FROM definitions WHERE preset_json IS NOT NULL ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| serde_json::from_str(&row).context("invalid stored indexer preset"))
            .collect()
    }

    async fn write_definition(
        conn: &mut sqlx::SqliteConnection,
        name: &str,
        kind: &str,
        version: &str,
        sha256: &str,
        source: Option<&str>,
        preset_json: Option<&str>,
    ) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "INSERT INTO definitions (name, kind, version, previous_version, sha256, source, installed_at, preset_json)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7)
             ON CONFLICT(name) DO UPDATE SET
               previous_version = CASE
                 WHEN definitions.version != excluded.version THEN definitions.version
                 ELSE definitions.previous_version
               END,
               kind = excluded.kind,
               version = excluded.version,
               sha256 = excluded.sha256,
               source = excluded.source,
               installed_at = excluded.installed_at,
               preset_json = excluded.preset_json
             WHERE definitions.sha256 != excluded.sha256 OR definitions.preset_json IS NOT excluded.preset_json",
        )
        .bind(name)
        .bind(kind)
        .bind(version)
        .bind(sha256)
        .bind(source)
        .bind(&now)
        .bind(preset_json)
        .execute(conn)
        .await
        .context("failed to upsert definition")?;
        Ok(())
    }

    /// Lists all recorded indexer definitions.
    pub async fn list_definitions(&self) -> Result<Vec<DefinitionRow>> {
        sqlx::query_as::<_, DefinitionRow>(
            "SELECT id, name, kind, version, previous_version, sha256, source, installed_at
             FROM definitions ORDER BY name ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list definitions")
    }

    /// Saves cached Torznab/Newznab capabilities.
    pub async fn upsert_indexer_caps(
        &self,
        indexer_name: &str,
        url: &str,
        caps_json: &str,
    ) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "INSERT INTO indexer_caps (indexer_name, url, caps_json, fetched_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(indexer_name) DO UPDATE SET
               url = excluded.url,
               caps_json = excluded.caps_json,
               fetched_at = excluded.fetched_at",
        )
        .bind(indexer_name)
        .bind(url)
        .bind(caps_json)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("failed to upsert indexer caps")?;
        Ok(())
    }

    /// Fetches cached Torznab/Newznab capabilities if available.
    pub async fn get_indexer_caps(&self, indexer_name: &str) -> Result<Option<IndexerCapsRow>> {
        sqlx::query_as::<_, IndexerCapsRow>(
            "SELECT indexer_name, url, caps_json, fetched_at
             FROM indexer_caps WHERE indexer_name = ?1",
        )
        .bind(indexer_name)
        .fetch_optional(&self.pool)
        .await
        .context("failed to fetch indexer caps")
    }

    /// Inserts or updates a library directory bound to a plugin by name.
    pub async fn upsert_library(&self, path: &str, plugin_name: &str) -> Result<LibraryRow> {
        let catalog = self.default_catalog(plugin_name, plugin_name).await?;
        self.attach_root(path, &catalog).await
    }

    pub async fn attach_root(
        &self,
        path: &str,
        catalog: &crate::catalog::Catalog,
    ) -> Result<LibraryRow> {
        let result=sqlx::query(
            "INSERT INTO libraries(path,plugin_name,created_at,catalog_id) VALUES(?,?,?,?)
             ON CONFLICT(path) DO UPDATE SET path=excluded.path WHERE libraries.catalog_id=excluded.catalog_id",
        )
        .bind(path)
        .bind(&catalog.plugin_name)
        .bind(now_iso8601())
        .bind(catalog.id)
        .execute(&self.pool)
        .await
        .context("failed to upsert library")?;
        anyhow::ensure!(
            result.rows_affected() == 1,
            "Folder already belongs to a different library"
        );

        sqlx::query_as::<_, LibraryRow>(
            "SELECT *, (SELECT slug FROM catalogs WHERE id=libraries.catalog_id) AS library_slug FROM libraries WHERE path = ?1",
        )
        .bind(path)
        .fetch_one(&self.pool)
        .await
        .context("failed to fetch upserted library")
    }

    /// Fetches a single library by ID.
    pub async fn get_library(&self, id: i64) -> Result<Option<LibraryRow>> {
        sqlx::query_as::<_, LibraryRow>(
            "SELECT *, (SELECT slug FROM catalogs WHERE id=libraries.catalog_id) AS library_slug FROM libraries WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to get library")
    }

    /// Lists all configured/registered libraries.
    pub async fn list_libraries(&self) -> Result<Vec<LibraryRow>> {
        sqlx::query_as::<_, LibraryRow>(
            "SELECT *, (SELECT slug FROM catalogs WHERE id=libraries.catalog_id) AS library_slug FROM libraries ORDER BY id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list libraries")
    }

    /// Lists all libraries along with their observed file counts.
    pub async fn list_libraries_with_counts(&self) -> Result<Vec<LibraryView>> {
        sqlx::query_as::<_, LibraryView>(
            "SELECT l.*, (SELECT slug FROM catalogs WHERE id=l.catalog_id) AS library_slug, COUNT(lf.id) AS file_count
             FROM libraries l
             LEFT JOIN library_files lf ON lf.library_path = l.path
             GROUP BY l.id
             ORDER BY l.id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list libraries with counts")
    }

    /// Deletes a library by ID and removes its observed `library_files` rows.
    ///
    /// Returns the deleted library path if a row was removed.
    pub async fn delete_library(&self, id: i64) -> Result<Option<String>> {
        let mut tx = self.pool.begin().await?;
        let Some(path) =
            sqlx::query_scalar::<_, String>("SELECT path FROM libraries WHERE id = ?1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM library_files WHERE library_path = ?1")
            .bind(&path)
            .execute(&mut *tx)
            .await
            .context("failed to delete library files")?;
        sqlx::query("DELETE FROM libraries WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .context("failed to delete library")?;
        tx.commit().await?;
        Ok(Some(path))
    }

    /// Reads persisted live-editable operational settings, if any have been saved.
    pub async fn get_runtime_settings(&self) -> Result<Option<crate::config::RuntimeSettings>> {
        let row: Option<(i64, i64, i64, String, i64)> = sqlx::query_as(
            "SELECT dry_run, max_grabs_per_cycle, imports_enabled, imports_method, imports_fallback_to_copy
             FROM app_settings WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .context("failed to read app_settings")?;
        let Some((dry_run, max_grabs, imports_enabled, method_str, fallback_to_copy)) = row else {
            return Ok(None);
        };
        let imports_method = match method_str.as_str() {
            "auto" => crate::importer::Method::Auto,
            "hardlink" => crate::importer::Method::Hardlink,
            "move" => crate::importer::Method::Move,
            "copy" => crate::importer::Method::Copy,
            other => anyhow::bail!("invalid imports_method '{other}' in app_settings"),
        };
        Ok(Some(crate::config::RuntimeSettings {
            dry_run: dry_run != 0,
            max_grabs_per_cycle: usize::try_from(max_grabs)
                .context("invalid max_grabs_per_cycle in app_settings")?,
            imports_enabled: imports_enabled != 0,
            imports_method,
            imports_fallback_to_copy: fallback_to_copy != 0,
        }))
    }

    /// Persists live-editable operational settings into `app_settings`.
    pub async fn save_runtime_settings(&self, s: &crate::config::RuntimeSettings) -> Result<()> {
        let method_str = match s.imports_method {
            crate::importer::Method::Auto => "auto",
            crate::importer::Method::Hardlink => "hardlink",
            crate::importer::Method::Move => "move",
            crate::importer::Method::Copy => "copy",
        };
        let max_grabs = i64::try_from(s.max_grabs_per_cycle)
            .context("max_grabs_per_cycle out of range")?;
        sqlx::query(
            "INSERT INTO app_settings (id, dry_run, max_grabs_per_cycle, imports_enabled, imports_method, imports_fallback_to_copy)
             VALUES (1, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                 dry_run = excluded.dry_run,
                 max_grabs_per_cycle = excluded.max_grabs_per_cycle,
                 imports_enabled = excluded.imports_enabled,
                 imports_method = excluded.imports_method,
                 imports_fallback_to_copy = excluded.imports_fallback_to_copy",
        )
        .bind(if s.dry_run { 1_i64 } else { 0_i64 })
        .bind(max_grabs)
        .bind(if s.imports_enabled { 1_i64 } else { 0_i64 })
        .bind(method_str)
        .bind(if s.imports_fallback_to_copy { 1_i64 } else { 0_i64 })
        .execute(&self.pool)
        .await
        .context("failed to save app_settings")?;
        Ok(())
    }

    /// Creates a new named API key, persisting only its SHA-256 hash and returning
    /// the plaintext secret once.
    pub async fn create_api_key(
        &self,
        name: &str,
        scope: crate::api::keys::ApiKeyScope,
    ) -> Result<crate::api::keys::CreatedApiKey> {
        let name = crate::api::keys::validate_key_name(name)?;
        let (secret, prefix, key_hash) = crate::api::keys::generate_api_key();
        let created_at = now_iso8601();
        let id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO api_keys (name, key_prefix, key_hash, scope, created_at)
             VALUES (?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(&name)
        .bind(&prefix)
        .bind(&key_hash)
        .bind(scope.as_str())
        .bind(&created_at)
        .fetch_one(&self.pool)
        .await
        .context("failed to create API key")?;

        Ok(crate::api::keys::CreatedApiKey {
            key: crate::api::keys::ApiKeyInfo {
                id,
                name,
                key_prefix: prefix,
                scope,
                created_at,
                last_used_at: None,
                revoked_at: None,
            },
            secret,
        })
    }

    /// Lists all API keys (metadata only, newest first).
    pub async fn list_api_keys(&self) -> Result<Vec<crate::api::keys::ApiKeyInfo>> {
        let rows: Vec<(i64, String, String, String, String, Option<String>, Option<String>)> =
            sqlx::query_as(
                "SELECT id, name, key_prefix, scope, created_at, last_used_at, revoked_at
                 FROM api_keys
                 ORDER BY id DESC",
            )
            .fetch_all(&self.pool)
            .await
            .context("failed to list API keys")?;

        let mut out = Vec::with_capacity(rows.len());
        for (id, name, key_prefix, scope_str, created_at, last_used_at, revoked_at) in rows {
            let scope = scope_str
                .parse::<crate::api::keys::ApiKeyScope>()
                .with_context(|| format!("invalid scope '{scope_str}' for api_key {id}"))?;
            out.push(crate::api::keys::ApiKeyInfo {
                id,
                name,
                key_prefix,
                scope,
                created_at,
                last_used_at,
                revoked_at,
            });
        }
        Ok(out)
    }

    /// Marks an API key as revoked if it exists and is not already revoked.
    /// Returns `None` if no key with `id` exists.
    pub async fn revoke_api_key(&self, id: i64) -> Result<Option<crate::api::keys::ApiKeyInfo>> {
        let now = now_iso8601();
        sqlx::query("UPDATE api_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("failed to revoke API key")?;

        let row: Option<(i64, String, String, String, String, Option<String>, Option<String>)> =
            sqlx::query_as(
                "SELECT id, name, key_prefix, scope, created_at, last_used_at, revoked_at
                 FROM api_keys
                 WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .context("failed to load API key after revocation")?;

        let Some((id, name, key_prefix, scope_str, created_at, last_used_at, revoked_at)) = row
        else {
            return Ok(None);
        };
        let scope = scope_str
            .parse::<crate::api::keys::ApiKeyScope>()
            .with_context(|| format!("invalid scope '{scope_str}' for api_key {id}"))?;
        Ok(Some(crate::api::keys::ApiKeyInfo {
            id,
            name,
            key_prefix,
            scope,
            created_at,
            last_used_at,
            revoked_at,
        }))
    }

    /// Permanently deletes an API key row. Returns `true` if a row was deleted.
    pub async fn delete_api_key(&self, id: i64) -> Result<bool> {
        let res = sqlx::query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("failed to delete API key")?;
        Ok(res.rows_affected() > 0)
    }

    /// Verifies a candidate plaintext API key against stored active SHA-256 hashes.
    /// On success, updates `last_used_at` and returns the key's ID, name, and scope.
    pub async fn verify_api_key(
        &self,
        raw_key: &str,
    ) -> Result<crate::api::keys::VerifyApiKeyResponse> {
        let candidate = raw_key.trim();
        if !crate::api::keys::is_valid_key_length(candidate) {
            return Ok(crate::api::keys::VerifyApiKeyResponse::invalid());
        }
        let hash = crate::api::keys::hash_api_key(candidate);
        let row: Option<(i64, String, String, String)> = sqlx::query_as(
            "SELECT id, name, key_hash, scope
             FROM api_keys
             WHERE key_hash = ? AND revoked_at IS NULL",
        )
        .bind(&hash)
        .fetch_optional(&self.pool)
        .await
        .context("failed to verify API key")?;

        let Some((id, name, stored_hash, scope_str)) = row else {
            return Ok(crate::api::keys::VerifyApiKeyResponse::invalid());
        };
        if stored_hash.len() != hash.len()
            || !constant_time_eq::constant_time_eq(stored_hash.as_bytes(), hash.as_bytes())
        {
            return Ok(crate::api::keys::VerifyApiKeyResponse::invalid());
        }
        let scope = scope_str
            .parse::<crate::api::keys::ApiKeyScope>()
            .with_context(|| format!("invalid scope '{scope_str}' for api_key {id}"))?;
        let now = now_iso8601();
        sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await
            .context("failed to update API key last_used_at")?;

        Ok(crate::api::keys::VerifyApiKeyResponse {
            valid: true,
            id: Some(id),
            name: Some(name),
            scope: Some(scope),
        })
    }

    /// Inserts or updates a Web-UI/API-managed plugin record in `managed_plugins`.
    pub async fn upsert_managed_plugin(
        &self,
        name: &str,
        enabled: bool,
        approved_hosts: &[String],
        installed_path: &str,
    ) -> Result<()> {
        let hosts_json = serde_json::to_string(approved_hosts)
            .context("failed to serialize approved_hosts")?;
        let now = now_iso8601();
        sqlx::query(
            "INSERT INTO managed_plugins (name, enabled, approved_hosts_json, installed_path, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET
                 enabled = excluded.enabled,
                 approved_hosts_json = excluded.approved_hosts_json,
                 installed_path = excluded.installed_path,
                 updated_at = excluded.updated_at",
        )
        .bind(name)
        .bind(if enabled { 1_i64 } else { 0_i64 })
        .bind(&hosts_json)
        .bind(installed_path)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("failed to save managed plugin")?;
        Ok(())
    }

    /// Fetches a single managed plugin record by name.
    pub async fn get_managed_plugin(&self, name: &str) -> Result<Option<ManagedPluginRow>> {
        let row: Option<(String, i64, String, String, String)> = sqlx::query_as(
            "SELECT name, enabled, approved_hosts_json, installed_path, updated_at
             FROM managed_plugins
             WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .context("failed to load managed plugin")?;
        let Some((name, enabled, hosts_json, installed_path, updated_at)) = row else {
            return Ok(None);
        };
        let approved_hosts: Vec<String> = serde_json::from_str(&hosts_json)
            .with_context(|| format!("invalid approved_hosts_json for managed plugin '{name}'"))?;
        Ok(Some(ManagedPluginRow {
            name,
            enabled: enabled != 0,
            approved_hosts,
            installed_path,
            updated_at,
        }))
    }

    /// Lists all Web-UI/API-managed plugins ordered by name.
    pub async fn list_managed_plugins(&self) -> Result<Vec<ManagedPluginRow>> {
        let rows: Vec<(String, i64, String, String, String)> = sqlx::query_as(
            "SELECT name, enabled, approved_hosts_json, installed_path, updated_at
             FROM managed_plugins
             ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to list managed plugins")?;
        let mut out = Vec::with_capacity(rows.len());
        for (name, enabled, hosts_json, installed_path, updated_at) in rows {
            let approved_hosts: Vec<String> = serde_json::from_str(&hosts_json).with_context(
                || format!("invalid approved_hosts_json for managed plugin '{name}'"),
            )?;
            out.push(ManagedPluginRow {
                name,
                enabled: enabled != 0,
                approved_hosts,
                installed_path,
                updated_at,
            });
        }
        Ok(out)
    }

    /// Updates the enabled flag of a managed plugin. Returns `true` if the row existed.
    pub async fn set_managed_plugin_enabled(&self, name: &str, enabled: bool) -> Result<bool> {
        let now = now_iso8601();
        let res = sqlx::query(
            "UPDATE managed_plugins SET enabled = ?, updated_at = ? WHERE name = ?",
        )
        .bind(if enabled { 1_i64 } else { 0_i64 })
        .bind(&now)
        .bind(name)
        .execute(&self.pool)
        .await
        .context("failed to update managed plugin enabled state")?;
        Ok(res.rows_affected() > 0)
    }

    /// Upserts a sidecar fetch attempt record for a library file.
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_sidecar_fetch(
        &self,
        file_id: i64,
        plugin_name: &str,
        kind: &str,
        language: &str,
        file_path: Option<&str>,
        status: &str,
        last_error: Option<&str>,
    ) -> Result<()> {
        self.record_sidecar_fetch(
            &[],
            file_id,
            plugin_name,
            kind,
            language,
            file_path,
            status,
            last_error,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_sidecar_fetch(
        &self,
        generations: &[crate::plugin::lifecycle::Generation],
        file_id: i64,
        plugin_name: &str,
        kind: &str,
        language: &str,
        file_path: Option<&str>,
        status: &str,
        last_error: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let now = now_iso8601();
        sqlx::query(
            "INSERT INTO sidecar_fetches (file_id, plugin_name, kind, language, file_path, status, last_error, attempted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(file_id, plugin_name, kind, language) DO UPDATE SET
               file_path = excluded.file_path,
               status = excluded.status,
               last_error = excluded.last_error,
               attempted_at = excluded.attempted_at",
        )
        .bind(file_id)
        .bind(plugin_name)
        .bind(kind)
        .bind(language)
        .bind(file_path)
        .bind(status)
        .bind(last_error)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .context("failed to upsert sidecar fetch record")?;
        // The pool or a competing writer may have blocked since dispatch.
        for generation in generations {
            generation.check()?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Lists recorded sidecar fetch attempts for a library file.
    pub async fn list_sidecar_fetches_for_file(
        &self,
        file_id: i64,
    ) -> Result<Vec<SidecarFetchRow>> {
        sqlx::query_as::<_, SidecarFetchRow>(
            "SELECT id, file_id, plugin_name, kind, language, file_path, status, last_error, attempted_at
             FROM sidecar_fetches
             WHERE file_id = ?1
             ORDER BY id ASC",
        )
        .bind(file_id)
        .fetch_all(&self.pool)
        .await
        .context("failed to list sidecar fetches for file")
    }

    /// Lists library file IDs linked to a media item.
    pub async fn list_library_file_ids_for_media(&self, media_id: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar(
            "SELECT DISTINCT lf.id
             FROM library_files lf
             JOIN media_file_entities mfe ON mfe.file_id = lf.id
             JOIN media_entities me ON me.id = mfe.entity_id
             WHERE me.media_id = ?1
             ORDER BY lf.id ASC",
        )
        .bind(media_id)
        .fetch_all(&self.pool)
        .await
        .context("failed to list library files for media item")
    }

    /// Fetches a library file alongside its linked media item and entity path (root excluded).
    pub async fn get_library_file_media_context(
        &self,
        file_id: i64,
    ) -> Result<Option<LibraryFileMediaContext>> {
        let Some(file) = sqlx::query_as::<_, LibraryFileRow>(
            "SELECT id, library_path, plugin_name, file_path, size_bytes, quality, updated_at
             FROM library_files WHERE id = ?1",
        )
        .bind(file_id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to fetch library file")?
        else {
            return Ok(None);
        };

        let link: Option<(i64, i64)> = sqlx::query_as(
            "SELECT me.media_id, me.id
             FROM media_file_entities mfe
             JOIN media_entities me ON me.id = mfe.entity_id
             WHERE mfe.file_id = ?1
             ORDER BY me.id ASC
             LIMIT 1",
        )
        .bind(file_id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to resolve linked entity for library file")?;

        let Some((media_id, leaf_entity_id)) = link else {
            return Ok(None);
        };
        let Some(media) = self.get_media_item(media_id).await? else {
            return Ok(None);
        };

        // Walk up from leaf entity to root, excluding the root node itself.
        let mut path_rev = Vec::new();
        let mut current = Some(leaf_entity_id);
        let mut steps = 0;
        while let Some(eid) = current {
            steps += 1;
            if steps > 32 {
                break;
            }
            let row: Option<(Option<i64>, String, String)> = sqlx::query_as(
                "SELECT parent_id, kind, value FROM media_entities WHERE id = ?1",
            )
            .bind(eid)
            .fetch_optional(&self.pool)
            .await
            .context("failed to walk media_entities hierarchy")?;
            let Some((parent_id, kind, value)) = row else {
                break;
            };
            if parent_id.is_some() {
                path_rev.push((kind, value));
            }
            current = parent_id;
        }
        path_rev.reverse();

        Ok(Some(LibraryFileMediaContext {
            file,
            media,
            entity_path: path_rev,
        }))
    }

    async fn load_collection_item_ids(&self, collection_id: i64) -> Result<Vec<i64>> {
        sqlx::query_scalar::<_, i64>(
            "SELECT media_id FROM media_collection_items WHERE collection_id = ?1 ORDER BY media_id ASC",
        )
        .bind(collection_id)
        .fetch_all(&self.pool)
        .await
        .context("failed to load collection item IDs")
    }

    /// Lists all collections in a library ordered by title.
    pub async fn list_collections(&self, library_slug: &str) -> Result<Vec<CollectionRecord>> {
        let rows: Vec<CollectionRow> = sqlx::query_as(
            "SELECT id, library_slug, kind, tmdb_id, title, overview, poster_path, monitored, created_at, updated_at
             FROM media_collections
             WHERE library_slug = ?1
             ORDER BY title COLLATE NOCASE ASC, id ASC",
        )
        .bind(library_slug)
        .fetch_all(&self.pool)
        .await
        .context("failed to list collections")?;

        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let item_ids = self.load_collection_item_ids(row.id).await?;
            records.push(row.into_record(item_ids));
        }
        Ok(records)
    }

    /// Fetches a single collection by ID including its member `media_id`s.
    pub async fn get_collection(&self, id: i64) -> Result<Option<CollectionRecord>> {
        let row: Option<CollectionRow> = sqlx::query_as(
            "SELECT id, library_slug, kind, tmdb_id, title, overview, poster_path, monitored, created_at, updated_at
             FROM media_collections
             WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .context("failed to fetch collection")?;

        let Some(row) = row else {
            return Ok(None);
        };
        let item_ids = self.load_collection_item_ids(row.id).await?;
        Ok(Some(row.into_record(item_ids)))
    }

    /// Creates a new collection and attaches any initial `item_ids`.
    pub async fn create_collection(
        &self,
        req: &CreateCollectionRequest,
    ) -> Result<CollectionRecord> {
        let title = req.title.trim();
        anyhow::ensure!(!title.is_empty(), "collection title must not be empty");
        let library_slug = req.library_slug.trim();
        anyhow::ensure!(!library_slug.is_empty(), "library_slug must not be empty");
        let kind = req.kind.trim();
        let kind = if kind.is_empty() { "custom" } else { kind };
        let tmdb_id = req
            .tmdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let poster_path = req
            .poster_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let now = now_iso8601();

        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(
            "INSERT INTO media_collections (library_slug, kind, tmdb_id, title, overview, poster_path, monitored, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(library_slug)
        .bind(kind)
        .bind(&tmdb_id)
        .bind(title)
        .bind(&req.overview)
        .bind(&poster_path)
        .bind(i64::from(req.monitored))
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .context("failed to create collection")?;

        let id = res.last_insert_rowid();
        for &media_id in &req.item_ids {
            sqlx::query(
                "INSERT OR IGNORE INTO media_collection_items (collection_id, media_id, added_at)
                 VALUES (?1, ?2, ?3)",
            )
            .bind(id)
            .bind(media_id)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .context("failed to add initial collection item")?;
        }
        tx.commit().await?;

        let item_ids = self.load_collection_item_ids(id).await?;
        Ok(CollectionRecord {
            id,
            library_slug: library_slug.to_owned(),
            kind: kind.to_owned(),
            tmdb_id,
            title: title.to_owned(),
            overview: req.overview.clone(),
            poster_path,
            monitored: req.monitored,
            item_ids,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Updates editable fields of an existing collection.
    pub async fn update_collection(
        &self,
        id: i64,
        req: &UpdateCollectionRequest,
    ) -> Result<Option<CollectionRecord>> {
        let Some(existing) = self.get_collection(id).await? else {
            return Ok(None);
        };
        let title = match &req.title {
            Some(t) => {
                let trimmed = t.trim();
                anyhow::ensure!(!trimmed.is_empty(), "collection title must not be empty");
                trimmed.to_owned()
            }
            None => existing.title,
        };
        let overview = req.overview.clone().unwrap_or(existing.overview);
        let monitored = req.monitored.unwrap_or(existing.monitored);
        let now = now_iso8601();

        sqlx::query(
            "UPDATE media_collections
             SET title = ?1, overview = ?2, monitored = ?3, updated_at = ?4
             WHERE id = ?5",
        )
        .bind(&title)
        .bind(&overview)
        .bind(i64::from(monitored))
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .context("failed to update collection")?;

        self.get_collection(id).await
    }

    /// Deletes a collection by ID (cascading its item memberships).
    pub async fn delete_collection(&self, id: i64) -> Result<bool> {
        let res = sqlx::query("DELETE FROM media_collections WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await
            .context("failed to delete collection")?;
        Ok(res.rows_affected() > 0)
    }

    /// Adds a media item to a collection (`INSERT OR IGNORE`).
    pub async fn add_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "INSERT OR IGNORE INTO media_collection_items (collection_id, media_id, added_at)
             VALUES (?1, ?2, ?3)",
        )
        .bind(collection_id)
        .bind(media_id)
        .bind(&now)
        .execute(&self.pool)
        .await
        .context("failed to add collection item")?;
        sqlx::query("UPDATE media_collections SET updated_at = ?1 WHERE id = ?2")
            .bind(&now)
            .bind(collection_id)
            .execute(&self.pool)
            .await
            .context("failed to touch collection updated_at")?;
        Ok(())
    }

    /// Removes a media item from a collection.
    pub async fn remove_collection_item(&self, collection_id: i64, media_id: i64) -> Result<()> {
        let now = now_iso8601();
        sqlx::query(
            "DELETE FROM media_collection_items WHERE collection_id = ?1 AND media_id = ?2",
        )
        .bind(collection_id)
        .bind(media_id)
        .execute(&self.pool)
        .await
        .context("failed to remove collection item")?;
        sqlx::query("UPDATE media_collections SET updated_at = ?1 WHERE id = ?2")
            .bind(&now)
            .bind(collection_id)
            .execute(&self.pool)
            .await
            .context("failed to touch collection updated_at")?;
        Ok(())
    }
}

fn default_collection_kind() -> String {
    "custom".to_owned()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, FromRow)]
struct CollectionRow {
    id: i64,
    library_slug: String,
    kind: String,
    tmdb_id: Option<String>,
    title: String,
    overview: String,
    poster_path: Option<String>,
    monitored: i64,
    created_at: String,
    updated_at: String,
}

impl CollectionRow {
    fn into_record(self, item_ids: Vec<i64>) -> CollectionRecord {
        CollectionRecord {
            id: self.id,
            library_slug: self.library_slug,
            kind: self.kind,
            tmdb_id: self.tmdb_id,
            title: self.title,
            overview: self.overview,
            poster_path: self.poster_path,
            monitored: self.monitored != 0,
            item_ids,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Persisted media collection with its member `media_items` IDs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CollectionRecord {
    pub id: i64,
    pub library_slug: String,
    pub kind: String,
    pub tmdb_id: Option<String>,
    pub title: String,
    pub overview: String,
    pub poster_path: Option<String>,
    pub monitored: bool,
    pub item_ids: Vec<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// Request payload for creating a media collection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCollectionRequest {
    #[serde(default)]
    pub library_slug: String,
    #[serde(default = "default_collection_kind")]
    pub kind: String,
    #[serde(default)]
    pub tmdb_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub overview: String,
    #[serde(default)]
    pub poster_path: Option<String>,
    #[serde(default = "default_true")]
    pub monitored: bool,
    #[serde(default)]
    pub item_ids: Vec<i64>,
}

/// Request payload for updating a media collection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateCollectionRequest {
    pub title: Option<String>,
    pub overview: Option<String>,
    pub monitored: Option<bool>,
}

/// Request payload for adding a media item to a collection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddCollectionItemRequest {
    pub media_id: i64,
}

/// Stored sidecar fetch outcome row from `sidecar_fetches`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SidecarFetchRow {
    pub id: i64,
    pub file_id: i64,
    pub plugin_name: String,
    pub kind: String,
    pub language: String,
    pub file_path: Option<String>,
    pub status: String,
    pub last_error: Option<String>,
    pub attempted_at: String,
}

/// Combined library file, owning media item, and descendant entity path.
#[derive(Debug, Clone)]
pub struct LibraryFileMediaContext {
    pub file: LibraryFileRow,
    pub media: MediaItemRow,
    pub entity_path: Vec<(String, String)>,
}

/// Stored Web-UI/API-managed plugin row from `managed_plugins`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedPluginRow {
    /// Plugin name (matches `plugin.toml`'s `[plugin].name`).
    pub name: String,
    /// Whether the plugin is enabled for automatic loading on startup.
    pub enabled: bool,
    /// Explicitly approved outbound HTTPS hostnames.
    pub approved_hosts: Vec<String>,
    /// Installed `.wasm` path inside `app.plugins_dir()`.
    pub installed_path: String,
    /// RFC 3339 timestamp of the last update.
    pub updated_at: String,
}

/// Returns the current UTC timestamp formatted as RFC 3339 / ISO 8601.
pub fn now_iso8601() -> String {
    Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn media_titles_are_unique_per_plugin() -> Result<()> {
        let db = Database::open_in_memory().await?;
        let add = |plugin, title| db.insert_media_item(plugin, "show", title, true, "{}");
        let first = add("shows", "Station").await?;
        for title in ["Station", " station "] {
            let error = add("shows", title).await.unwrap_err();
            assert!(error.to_string().contains("already exists"));
        }
        add("movies", "Station").await?;
        db.update_media_item(first.id, "Station", false, "{}")
            .await?;
        let other = add("shows", "Winter").await?;
        assert!(
            db.update_media_item(other.id, "STATION", true, "{}")
                .await
                .is_err()
        );
        assert_eq!(db.get_media_item(other.id).await?.unwrap().title, "Winter");
        Ok(())
    }

    #[tokio::test]
    async fn migrations_and_crud_work_in_memory() {
        let db = Database::open_in_memory().await.expect("open in-memory db");

        let r1 = db
            .insert_release_if_new(
                "test-feed",
                "Show.S01E01.1080p",
                "https://example.com/1.torrent",
                "2026-11-26T00:00:00Z",
                "{}",
            )
            .await
            .expect("insert release");
        assert!(r1.is_some());

        let dup = db
            .insert_release_if_new(
                "test-feed",
                "Show.S01E01.1080p",
                "https://example.com/1.torrent",
                "2026-11-26T00:00:00Z",
                "{}",
            )
            .await
            .expect("duplicate release insert");
        assert!(dup.is_none());

        let item = db
            .insert_media_item("saga", "show", "Show", true, r#"{"season":1}"#)
            .await
            .expect("insert media");
        assert_eq!(item.title, "Show");

        let grab_id = db
            .insert_grab(
                r1.expect("release id"),
                item.id,
                "mock",
                Some("ref1"),
                "grabbed",
                false,
            )
            .await
            .expect("insert grab");
        assert!(grab_id.is_some());

        let grab_dup = db
            .insert_grab(
                r1.expect("release id"),
                item.id,
                "mock",
                Some("ref1"),
                "grabbed",
                false,
            )
            .await
            .expect("duplicate grab");
        assert!(grab_dup.is_none());
    }

    #[tokio::test]
    async fn retry_claim_and_delete_rollback() -> anyhow::Result<()> {
        let db = Database::open_in_memory().await?;
        let m = db
            .insert_media_item("saga", "show", "Test", true, "{}")
            .await?
            .id;
        let r = db
            .insert_release_if_new("feed", "Test", "https://example.org/test", "now", "{}")
            .await?
            .unwrap();
        let id = db
            .insert_grab(r, m, "mock", Some("old"), "failed", false)
            .await?
            .unwrap();
        assert!(db.submission_blocked(r, m).await.is_err());
        assert!(
            db.insert_grab(r, m, "mock", None, "approved", false)
                .await?
                .is_none()
        );
        sqlx::query("UPDATE grabs SET updated_at=datetime('now','-65 seconds')")
            .execute(&db.pool)
            .await?;
        assert!(!db.submission_blocked(r, m).await?);
        let claim = || db.insert_grab(r, m, "mock", None, "approved", false);
        let (a, b) = tokio::join!(claim(), claim());
        assert_eq!(
            vec![a?, b?].into_iter().flatten().collect::<Vec<_>>(),
            vec![id]
        );
        assert!(db.list_grabs(1).await?[0].client_ref.is_none());
        db.update_grab_state(id, "failed", None).await?;
        sqlx::query("UPDATE grabs SET updated_at=datetime('now','-65 seconds')")
            .execute(&db.pool)
            .await?;
        assert!(db.submission_blocked(r, m).await.is_err());
        sqlx::query("CREATE TRIGGER prevent_delete BEFORE DELETE ON media_items BEGIN SELECT RAISE(ABORT,'test'); END").execute(&db.pool).await?;
        assert!(db.delete_media_item(m).await.is_err());
        assert!(db.grab_exists(r, m).await?);
        Ok(())
    }

    #[tokio::test]
    async fn api_keys_crud_verify_revoke_and_delete() -> Result<()> {
        use crate::api::keys::ApiKeyScope;

        let db = Database::open_in_memory().await?;
        let created = db.create_api_key("Home Assistant", ApiKeyScope::Read).await?;
        assert!(created.secret.starts_with("ann_"));
        assert_eq!(created.key.name, "Home Assistant");
        assert_eq!(created.key.scope, ApiKeyScope::Read);
        assert!(created.key.last_used_at.is_none());
        assert!(created.key.revoked_at.is_none());

        // Plaintext secret is not stored in SQLite.
        let stored_hash: String =
            sqlx::query_scalar("SELECT key_hash FROM api_keys WHERE id = ?")
                .bind(created.key.id)
                .fetch_one(&db.pool)
                .await?;
        assert_ne!(stored_hash, created.secret);
        assert_eq!(stored_hash, crate::api::keys::hash_api_key(&created.secret));

        // Invalid key is rejected.
        assert!(!db.verify_api_key("ann_invalid").await?.valid);
        assert!(!db.verify_api_key("").await?.valid);

        // Valid key succeeds and updates last_used_at.
        let verified = db.verify_api_key(&created.secret).await?;
        assert!(verified.valid);
        assert_eq!(verified.id, Some(created.key.id));
        assert_eq!(verified.name.as_deref(), Some("Home Assistant"));
        assert_eq!(verified.scope, Some(ApiKeyScope::Read));

        let listed = db.list_api_keys().await?;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].last_used_at.is_some());

        // Revoking immediately prevents verification.
        let revoked = db.revoke_api_key(created.key.id).await?.unwrap();
        assert!(revoked.revoked_at.is_some());
        assert!(!db.verify_api_key(&created.secret).await?.valid);
        assert!(db.revoke_api_key(9999).await?.is_none());

        // Deleting removes the row permanently.
        assert!(db.delete_api_key(created.key.id).await?);
        assert!(!db.delete_api_key(created.key.id).await?);
        assert!(db.list_api_keys().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn managed_plugins_upsert_list_get_and_toggle() -> Result<()> {
        let db = Database::open_in_memory().await?;
        assert!(db.list_managed_plugins().await?.is_empty());
        assert!(db.get_managed_plugin("kino").await?.is_none());

        let hosts = vec!["api.themoviedb.org".to_owned()];
        db.upsert_managed_plugin(
            "kino",
            true,
            &hosts,
            "./data/plugins/kino/kino.wasm",
        )
        .await?;

        let row = db.get_managed_plugin("kino").await?.unwrap();
        assert!(row.enabled);
        assert_eq!(row.approved_hosts, hosts);
        assert_eq!(
            row.installed_path,
            "./data/plugins/kino/kino.wasm"
        );
        assert_eq!(db.list_managed_plugins().await?.len(), 1);

        assert!(db.set_managed_plugin_enabled("kino", false).await?);
        assert!(!db.set_managed_plugin_enabled("missing", false).await?);
        assert!(!db.get_managed_plugin("kino").await?.unwrap().enabled);
        Ok(())
    }

    #[tokio::test]
    async fn media_collections_crud_membership_and_cascade_delete() -> Result<()> {
        let db = Database::open_in_memory().await?;
        let m1 = db
            .insert_media_item("kino", "movie", "The Fellowship of the Ring", true, "{}")
            .await?;
        let m2 = db
            .insert_media_item("kino", "movie", "The Two Towers", true, "{}")
            .await?;

        // Rejects empty title.
        assert!(
            db.create_collection(&CreateCollectionRequest {
                library_slug: "movies".into(),
                kind: "custom".into(),
                tmdb_id: None,
                title: "   ".into(),
                overview: String::new(),
                poster_path: None,
                monitored: true,
                item_ids: vec![],
            })
            .await
            .is_err()
        );

        let created = db
            .create_collection(&CreateCollectionRequest {
                library_slug: "movies".into(),
                kind: "tmdb".into(),
                tmdb_id: Some("119".into()),
                title: "The Lord of the Rings Collection".into(),
                overview: "Middle-earth trilogy".into(),
                poster_path: Some("/lotr.jpg".into()),
                monitored: true,
                item_ids: vec![m1.id],
            })
            .await?;
        assert_eq!(created.library_slug, "movies");
        assert_eq!(created.kind, "tmdb");
        assert_eq!(created.tmdb_id.as_deref(), Some("119"));
        assert_eq!(created.item_ids, vec![m1.id]);

        // Duplicate (library_slug, tmdb_id) is rejected by unique index.
        assert!(
            db.create_collection(&CreateCollectionRequest {
                library_slug: "movies".into(),
                kind: "tmdb".into(),
                tmdb_id: Some("119".into()),
                title: "Duplicate".into(),
                overview: String::new(),
                poster_path: None,
                monitored: true,
                item_ids: vec![],
            })
            .await
            .is_err()
        );

        // Add/idempotent re-add/remove membership.
        db.add_collection_item(created.id, m2.id).await?;
        db.add_collection_item(created.id, m2.id).await?;
        let fetched = db.get_collection(created.id).await?.unwrap();
        assert_eq!(fetched.item_ids, vec![m1.id, m2.id]);

        db.remove_collection_item(created.id, m1.id).await?;
        let fetched = db.get_collection(created.id).await?.unwrap();
        assert_eq!(fetched.item_ids, vec![m2.id]);

        // Deleting a media item cascades from media_collection_items.
        assert!(db.delete_media_item(m2.id).await?);
        let fetched = db.get_collection(created.id).await?.unwrap();
        assert!(fetched.item_ids.is_empty());

        // Update title, overview, and monitored.
        let updated = db
            .update_collection(
                created.id,
                &UpdateCollectionRequest {
                    title: Some("LOTR Extended".into()),
                    overview: Some("Extended editions".into()),
                    monitored: Some(false),
                },
            )
            .await?
            .unwrap();
        assert_eq!(updated.title, "LOTR Extended");
        assert_eq!(updated.overview, "Extended editions");
        assert!(!updated.monitored);

        assert_eq!(db.list_collections("movies").await?.len(), 1);
        assert!(db.list_collections("shows").await?.is_empty());

        // Delete collection cascades its memberships cleanly.
        db.add_collection_item(created.id, m1.id).await?;
        assert!(db.delete_collection(created.id).await?);
        assert!(!db.delete_collection(created.id).await?);
        assert!(db.get_collection(created.id).await?.is_none());
        let remaining: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_collection_items WHERE collection_id = ?1",
        )
        .bind(created.id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(remaining, 0);
        Ok(())
    }
}
