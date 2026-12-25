//! Download client traits and implementations.
//!
//! # Architecture: `ClientReader` vs `Downloader` Split
//!
//! Read access ([`ClientReader`]) and write access ([`Downloader`]) are
//! intentionally separated into distinct traits:
//!
//! - [`ClientReader`] provides read-only inspection (`queue`, `history`) and is
//!   safe for pollers, pipeline deduplication policy checks, and the local API.
//! - [`Downloader`] grants write authority (`add`) to submit releases to a
//!   download client. Only the [`crate::grab`] module may hold [`Downloader`]
//!   trait objects, guaranteeing that all grabs pass through policy checks and
//!   the single `dry_run` gate.

#[cfg(any(feature = "qbittorrent", feature = "sabnzbd"))]
mod component;
#[cfg(feature = "qbittorrent")]
pub mod qbittorrent;
#[cfg(feature = "sabnzbd")]
pub mod sabnzbd;

use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::http::GrabPayload;

/// Lifecycle state of an item reported by a download client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClientItemState {
    /// Queued waiting to start.
    Queued,
    /// Actively downloading.
    Downloading,
    /// Paused by client or user.
    Paused,
    /// Finished downloading.
    Completed,
    /// Failed or errored in client.
    Failed,
}

/// Normalized queue or history item returned by a [`ClientReader`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientItem {
    /// Local path supplied by the client for completed content.
    #[serde(default, skip_serializing)]
    pub content_path: Option<std::path::PathBuf>,
    /// Client identifier (`qbittorrent`, `sabnzbd`, `mock`).
    pub client_type: String,
    /// Client-assigned hash, nzo_id, or reference.
    pub client_ref: String,
    /// Release name as reported by the client.
    pub title: String,
    /// Normalized state.
    pub state: ClientItemState,
    /// Progress fraction (`0.0..=1.0`).
    pub progress: f32,
}

/// Reference returned after successfully adding a release via [`Downloader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRef {
    /// Client identifier.
    pub client_type: String,
    /// Client-assigned reference string.
    pub reference: String,
}

/// Read-only access to a download client's queue and history.
///
/// Used by background client pollers, pipeline deduplication checks, and API read endpoints.
#[async_trait]
pub trait ClientReader: Send + Sync {
    /// Returns the client type label (e.g. `"qbittorrent"`, `"sabnzbd"`).
    fn client_type(&self) -> &str;

    /// Returns currently active/queued items.
    async fn queue(&self) -> Result<Vec<ClientItem>>;

    /// Returns completed/failed historical items.
    async fn history(&self) -> Result<Vec<ClientItem>>;
}

/// Write access to submit payloads to a download client.
///
/// Only [`crate::grab::Grabber`] may hold instances of this trait.
#[async_trait]
pub trait Downloader: Send + Sync {
    /// Returns the client type label (e.g. `"qbittorrent"`, `"sabnzbd"`).
    fn client_type(&self) -> &str;

    /// Returns `true` if this downloader handles the given [`GrabPayload`] variant.
    fn supports_payload(&self, payload: &GrabPayload) -> bool;

    /// Submits a verified [`GrabPayload`] to the download client.
    async fn add(&self, payload: GrabPayload) -> Result<ClientRef>;
}

/// In-memory mock download client implementing both [`ClientReader`] and
/// [`Downloader`] for deterministic tests.
#[derive(Debug, Default)]
pub struct MockClient {
    name: String,
    added: Mutex<Vec<GrabPayload>>,
    queue_items: Mutex<Vec<ClientItem>>,
    history_items: Mutex<Vec<ClientItem>>,
}

impl MockClient {
    /// Creates a new [`MockClient`] with the given client label.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            added: Mutex::new(Vec::new()),
            queue_items: Mutex::new(Vec::new()),
            history_items: Mutex::new(Vec::new()),
        }
    }

    /// Returns a snapshot of all payloads submitted via [`Downloader::add`].
    pub fn submitted_payloads(&self) -> Vec<GrabPayload> {
        self.added.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Seeds queue items for policy deduplication tests.
    pub fn set_queue(&self, items: Vec<ClientItem>) {
        if let Ok(mut guard) = self.queue_items.lock() {
            *guard = items;
        }
    }

    /// Seeds history items for policy deduplication tests.
    pub fn set_history(&self, items: Vec<ClientItem>) {
        if let Ok(mut guard) = self.history_items.lock() {
            *guard = items;
        }
    }
}

#[async_trait]
impl ClientReader for MockClient {
    fn client_type(&self) -> &str {
        &self.name
    }

    async fn queue(&self) -> Result<Vec<ClientItem>> {
        Ok(self
            .queue_items
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default())
    }

    async fn history(&self) -> Result<Vec<ClientItem>> {
        Ok(self
            .history_items
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default())
    }
}

#[async_trait]
impl Downloader for MockClient {
    fn client_type(&self) -> &str {
        &self.name
    }

    fn supports_payload(&self, _payload: &GrabPayload) -> bool {
        true
    }

    async fn add(&self, payload: GrabPayload) -> Result<ClientRef> {
        let mut guard = self
            .added
            .lock()
            .map_err(|_| anyhow::anyhow!("mock client lock poisoned"))?;
        let idx = guard.len() + 1;
        let title = match &payload {
            GrabPayload::Magnet(m) => m.clone(),
            GrabPayload::Torrent { filename, .. } | GrabPayload::Nzb { filename, .. } => {
                filename.clone()
            }
        };
        guard.push(payload);
        let reference = format!("mock-{idx}");
        if let Ok(mut q) = self.queue_items.lock() {
            q.push(ClientItem {
                content_path: None,
                client_type: self.name.clone(),
                client_ref: reference.clone(),
                title,
                state: ClientItemState::Downloading,
                progress: 0.0,
            });
        }
        Ok(ClientRef {
            client_type: self.name.clone(),
            reference,
        })
    }
}
