use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::message::MeshEvent;

/// A NodeDiscovered event held back during the startup grace period, with the
/// node's own last-heard time so the deferred upsert does not stamp it with now.
pub(super) struct DeferredNode {
    pub(super) event: MeshEvent,
    pub(super) heard_at: Option<i64>,
}

pub(super) struct StartupState {
    connected_at: Mutex<Option<Instant>>,
    deferred_events: Mutex<Vec<DeferredNode>>,
}

impl StartupState {
    pub(super) fn new() -> Self {
        Self {
            connected_at: Mutex::new(None),
            deferred_events: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn mark_connected_and_reset(&self) {
        *self.connected_at.lock().unwrap() = Some(Instant::now());
        self.deferred_events.lock().unwrap().clear();
    }

    pub(super) fn in_grace_period(&self, grace_secs: u64) -> bool {
        self.connected_at
            .lock()
            .unwrap()
            .map(|t| t.elapsed() < Duration::from_secs(grace_secs))
            .unwrap_or(false)
    }

    pub(super) fn defer_event(&self, event: MeshEvent, heard_at: Option<i64>) {
        self.deferred_events
            .lock()
            .unwrap()
            .push(DeferredNode { event, heard_at });
    }

    pub(super) fn take_deferred(&self) -> Vec<DeferredNode> {
        let mut deferred = self.deferred_events.lock().unwrap();
        std::mem::take(&mut *deferred)
    }
}
