//! Per-load cancellation is authoritative. Broadcast events are advisory and
//! observers can rebuild their view from the runtime if they lag.
use anyhow::{Result, ensure};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Loaded,
    Reloaded { previous: u64 },
    Unloaded,
    Faulted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub plugin: String,
    pub generation: u64,
    pub change: Change,
}

#[derive(Clone, Debug)]
pub(crate) struct Generation {
    pub id: u64,
    live: watch::Sender<bool>,
}

// A deserialized API snapshot never authorizes local work.
impl Default for Generation {
    fn default() -> Self {
        Self {
            id: 0,
            live: watch::channel(false).0,
        }
    }
}

impl Generation {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            live: watch::channel(true).0,
        }
    }

    pub fn retire(&self) {
        self.live.send_replace(false);
    }

    pub fn active(&self) -> bool {
        *self.live.borrow()
    }

    pub fn check(&self) -> Result<()> {
        ensure!(self.active(), "plugin generation {} retired", self.id);
        Ok(())
    }

    pub async fn cancelled(&self) {
        let mut state = self.live.subscribe();
        let _ = state.wait_for(|active| !*active).await;
    }

    pub async fn run<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.cancelled() => anyhow::bail!("plugin generation {} retired", self.id),
            value = work => {
                let value = value?;
                self.check()?;
                Ok(value)
            }
        }
    }

    // Serialize only the final synchronous publish with retirement. Never
    // call back into the registry or await while holding these read guards.
    pub fn publish<T>(dependencies: &[Self], action: impl FnOnce() -> Result<T>) -> Result<T> {
        let guards: Vec<_> = dependencies.iter().map(|g| g.live.borrow()).collect();
        ensure!(
            guards.iter().all(|live| **live),
            "plugin retired before publish"
        );
        action()
    }
}
