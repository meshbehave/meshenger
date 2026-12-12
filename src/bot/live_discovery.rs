use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A node triggers at most one live NodeDiscovered dispatch per this interval.
const MIN_INTERVAL: Duration = Duration::from_secs(60 * 60);
const PRUNE_ABOVE: usize = 1024;

pub(super) struct LiveDiscovery {
    last_dispatch: Mutex<HashMap<u32, Instant>>,
}

impl LiveDiscovery {
    pub(super) fn new() -> Self {
        Self {
            last_dispatch: Mutex::new(HashMap::new()),
        }
    }

    /// Records a dispatch for `node_id` and returns true, unless one happened within the
    /// last hour.
    pub(super) fn allow(&self, node_id: u32) -> bool {
        self.allow_at(node_id, Instant::now())
    }

    fn allow_at(&self, node_id: u32, now: Instant) -> bool {
        let mut map = self.last_dispatch.lock().unwrap();
        if let Some(prev) = map.get(&node_id) {
            if now.saturating_duration_since(*prev) < MIN_INTERVAL {
                return false;
            }
        }
        if map.len() >= PRUNE_ABOVE {
            map.retain(|_, t| now.saturating_duration_since(*t) < MIN_INTERVAL);
        }
        map.insert(node_id, now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_once_per_hour_per_node() {
        let d = LiveDiscovery::new();
        let t0 = Instant::now();
        assert!(d.allow_at(1, t0));
        assert!(!d.allow_at(1, t0 + Duration::from_secs(3599)));
        assert!(d.allow_at(2, t0 + Duration::from_secs(10)));
        assert!(d.allow_at(1, t0 + Duration::from_secs(3600)));
    }

    #[test]
    fn prunes_expired_entries() {
        let d = LiveDiscovery::new();
        let t0 = Instant::now();
        for id in 0..PRUNE_ABOVE as u32 {
            assert!(d.allow_at(id, t0));
        }
        assert!(d.allow_at(u32::MAX, t0 + Duration::from_secs(3600)));
        assert_eq!(d.last_dispatch.lock().unwrap().len(), 1);
    }
}
