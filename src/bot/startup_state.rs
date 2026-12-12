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

    pub(super) fn has_deferred(&self, node_id: u32) -> bool {
        self.deferred_events.lock().unwrap().iter().any(
            |d| matches!(&d.event, MeshEvent::NodeDiscovered { node_id: id, .. } if *id == node_id),
        )
    }

    /// Fills in names learned after the event was deferred; empty names are ignored.
    pub(super) fn patch_deferred_names(&self, node_id: u32, short: &str, long: &str) {
        for d in self.deferred_events.lock().unwrap().iter_mut() {
            if let MeshEvent::NodeDiscovered {
                node_id: id,
                long_name,
                short_name,
                ..
            } = &mut d.event
            {
                if *id == node_id {
                    if !long.is_empty() {
                        *long_name = long.to_string();
                    }
                    if !short.is_empty() {
                        *short_name = short.to_string();
                    }
                }
            }
        }
    }

    pub(super) fn take_deferred(&self) -> Vec<DeferredNode> {
        let mut deferred = self.deferred_events.lock().unwrap();
        std::mem::take(&mut *deferred)
    }
}
