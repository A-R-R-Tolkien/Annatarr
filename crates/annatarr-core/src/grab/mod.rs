//! Release grab dispatching, payload fetching, and `dry_run` enforcement.
//!
//! This is the ONLY module in `annatarr` permitted to hold [`Downloader`]
//! instances. Every grab passes through the single `dry_run` check here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::clients::{ClientRef, Downloader};
use crate::db::{Database, ReleaseRow};
use crate::http::SafeHttpFetcher;
use crate::plugin::VerdictAction;

/// Outcome of attempting to dispatch a grab for an approved release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum GrabOutcome {
    /// `dry_run = true`: logged as a would-grab without touching clients or creating a grab row.
    DryRunWouldGrab,
    /// A grab already exists for `(release_id, media_id)`.
    AlreadyGrabbed,
    /// Successfully downloaded/passed payload and submitted to client.
    Grabbed {
        /// Inserted `grabs.id`.
        grab_id: i64,
        /// Reference returned by the download client.
        client_ref: ClientRef,
    },
}

/// Grab dispatcher holding the sole write-capable [`Downloader`] handles.
pub struct Grabber {
    #[cfg(feature = "sabnzbd")]
    managed_sab: std::sync::RwLock<Option<Arc<crate::clients::sabnzbd::SabnzbdClient>>>,
    #[cfg(feature = "qbittorrent")]
    managed_qbit: std::sync::RwLock<Option<Arc<crate::clients::qbittorrent::QbittorrentClient>>>,
    db: Database,
    fetcher: Arc<SafeHttpFetcher>,
    downloaders: Vec<Arc<dyn Downloader>>,
    dry_run: AtomicBool,
}

impl Grabber {
    /// Creates a new [`Grabber`] with the configured `dry_run` flag.
    pub fn new(
        db: Database,
        fetcher: Arc<SafeHttpFetcher>,
        downloaders: Vec<Arc<dyn Downloader>>,
        dry_run: bool,
    ) -> Self {
        Self {
            #[cfg(feature = "sabnzbd")]
            managed_sab: Default::default(),
            #[cfg(feature = "qbittorrent")]
            managed_qbit: Default::default(),
            db,
            fetcher,
            downloaders,
            dry_run: AtomicBool::new(dry_run),
        }
    }

    #[cfg(feature = "sabnzbd")]
    pub(crate) fn set_managed_sab(
        &self,
        client: Option<Arc<crate::clients::sabnzbd::SabnzbdClient>>,
    ) {
        *self.managed_sab.write().unwrap() = client;
    }

    #[cfg(feature = "qbittorrent")]
    pub(crate) fn set_managed_qbit(
        &self,
        client: Option<Arc<crate::clients::qbittorrent::QbittorrentClient>>,
    ) {
        *self.managed_qbit.write().unwrap() = client;
    }

    pub(crate) fn managed_readers(&self) -> Vec<Arc<dyn crate::clients::ClientReader>> {
        #[cfg_attr(
            not(any(feature = "sabnzbd", feature = "qbittorrent")),
            allow(unused_mut)
        )]
        let mut out: Vec<Arc<dyn crate::clients::ClientReader>> = Vec::new();
        #[cfg(feature = "sabnzbd")]
        if let Some(c) = self.managed_sab.read().unwrap().clone() {
            out.push(c);
        }
        #[cfg(feature = "qbittorrent")]
        if let Some(c) = self.managed_qbit.read().unwrap().clone() {
            out.push(c);
        }
        out
    }

    /// Returns whether dry-run mode is enabled.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run.load(Ordering::Relaxed)
    }

    /// Updates dry-run mode live without restarting the daemon.
    pub fn set_dry_run(&self, value: bool) {
        self.dry_run.store(value, Ordering::Relaxed);
    }

    /// Dispatches a grab (or logs `would-grab` when `dry_run = true`).
    pub async fn dispatch_grab(
        &self,
        release: &ReleaseRow,
        media_id: i64,
        action: VerdictAction,
    ) -> Result<GrabOutcome> {
        self.dispatch(release, Some(media_id), action, None).await
    }

    pub(crate) async fn dispatch_manual(
        &self,
        release: &ReleaseRow,
        client: Option<&str>,
    ) -> Result<GrabOutcome> {
        self.dispatch(release, None, VerdictAction::Grab, client)
            .await
    }

    #[tracing::instrument(skip_all, fields(release_id = release.id, media_id, action = %action.as_str(), indexer = %release.indexer))]
    async fn dispatch(
        &self,
        release: &ReleaseRow,
        media_id: Option<i64>,
        action: VerdictAction,
        client: Option<&str>,
    ) -> Result<GrabOutcome> {
        let existing = if media_id.is_some() {
            Some(release.id)
        } else {
            self.db.release_id(&release.indexer, &release.link).await?
        };
        if let Some(id) = existing
            && self.db.submission_blocked(id, media_id).await?
        {
            tracing::debug!(
                release_id = id,
                media_id,
                title = %release.title,
                "skipping grab: submission already exists or is blocked"
            );
            return Ok(GrabOutcome::AlreadyGrabbed);
        }

        // Single dry_run gate enforced before any payload fetch or client submission.
        if self.is_dry_run() {
            tracing::info!(
                release_id = release.id,
                media_id,
                action = %action.as_str(),
                title = %release.title,
                link = %self.fetcher.redact_url(&release.link),
                "dry_run=true: would-grab release"
            );
            return Ok(GrabOutcome::DryRunWouldGrab);
        }

        #[allow(unused_mut)]
        let mut downloaders = self.downloaders.clone();
        #[cfg(feature = "sabnzbd")]
        if let Some(c) = self.managed_sab.read().unwrap().clone() {
            downloaders.push(c);
        }
        #[cfg(feature = "qbittorrent")]
        if let Some(c) = self.managed_qbit.read().unwrap().clone() {
            downloaders.push(c);
        }
        if downloaders.is_empty() {
            bail!(
                "cannot grab release '{}': no download clients enabled",
                release.title
            );
        }

        let payload = self
            .fetcher
            .fetch_payload(&release.indexer, &release.link)
            .await?;

        let downloader = downloaders
            .iter()
            .find(|d| {
                client.is_none_or(|name| name == d.client_type()) && d.supports_payload(&payload)
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no enabled download client supports payload type for '{}'",
                    release.title
                )
            })?;

        // Manual searches must not consume a future feed entry during a dry run.
        let release_id = if let Some(id) = existing {
            id
        } else {
            match self
                .db
                .insert_release_if_new(
                    &release.indexer,
                    &release.title,
                    &release.link,
                    &release.published,
                    &release.raw_json,
                )
                .await?
            {
                Some(id) => id,
                None => self
                    .db
                    .release_id(&release.indexer, &release.link)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Release disappeared during grab"))?,
            }
        };
        let Some(grab_id) = self
            .db
            .insert_grab(
                release_id,
                media_id,
                downloader.client_type(),
                None,
                "approved",
                false,
            )
            .await?
        else {
            tracing::debug!(
                release_id,
                media_id,
                downloader = %downloader.client_type(),
                title = %release.title,
                "skipping grab: concurrent grab claim already exists"
            );
            return Ok(GrabOutcome::AlreadyGrabbed);
        };

        tracing::debug!(
            grab_id,
            release_id,
            media_id,
            downloader = %downloader.client_type(),
            title = %release.title,
            "submitting payload to download client"
        );
        match downloader.add(payload).await {
            Ok(client_ref) => {
                self.db
                    .update_grab_state(grab_id, "grabbed", Some(&client_ref.reference))
                    .await?;
                tracing::info!(
                    grab_id,
                    release_id,
                    media_id,
                    client = %client_ref.client_type,
                    reference = %client_ref.reference,
                    title = %release.title,
                    "grabbed release"
                );
                Ok(GrabOutcome::Grabbed {
                    grab_id,
                    client_ref,
                })
            }
            Err(err) => {
                tracing::error!(
                    grab_id,
                    release_id,
                    media_id,
                    client = %downloader.client_type(),
                    error = %err,
                    "download client rejected grab"
                );
                self.db.update_grab_state(grab_id, "failed", None).await?;
                Err(err)
            }
        }
    }
}
