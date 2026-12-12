//! What the dashboard and `/healthz` know about the read link.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::Serialize;

/// `/healthz` turns unhealthy when nothing was read for this long. With the default 120 s read
/// watchdog this leaves one reconnect cycle of slack; a longer watchdog raises it.
pub const HEALTHY_RX_WITHIN_SECS: i64 = 180;

/// Slack on top of the read watchdog before `/healthz` reports the link as stale.
const WATCHDOG_SLACK_SECS: i64 = 60;

#[derive(Default)]
struct Inner {
    /// Live read stamp of the current link, if one is up.
    rx: Option<Arc<AtomicI64>>,
    /// Last read stamp of the previous link.
    last_rx: Option<i64>,
    connected_since: Option<i64>,
    connects: u64,
    last_send_ok: Option<bool>,
    last_send_at: Option<i64>,
    last_send_error: Option<String>,
}

pub struct LinkState {
    inner: Mutex<Inner>,
    healthy_within_secs: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LinkSnapshot {
    pub connected: bool,
    pub connected_since: Option<i64>,
    pub last_rx: Option<i64>,
    pub last_rx_age_secs: Option<i64>,
    pub reconnect_count: u64,
    pub last_send_ok: Option<bool>,
    pub last_send_at: Option<i64>,
    pub last_send_error: Option<String>,
    #[serde(skip)]
    healthy_within_secs: i64,
}

impl LinkSnapshot {
    pub fn healthy(&self) -> bool {
        self.last_rx_age_secs
            .is_some_and(|age| age <= self.healthy_within_secs)
    }
}

impl LinkState {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_read_idle(None)
    }

    /// `read_idle` is the read watchdog, if any. The health threshold never drops below
    /// the default and always outlasts the watchdog, or `/healthz` would fail on a link the
    /// bot still treats as alive.
    pub fn with_read_idle(read_idle: Option<std::time::Duration>) -> Self {
        let from_watchdog = read_idle
            .map(|d| d.as_secs().min(i64::MAX as u64 / 2) as i64 + WATCHDOG_SLACK_SECS)
            .unwrap_or(0);
        Self {
            inner: Mutex::default(),
            healthy_within_secs: HEALTHY_RX_WITHIN_SECS.max(from_watchdog),
        }
    }

    pub fn on_connected(&self, rx: Arc<AtomicI64>) {
        self.on_connected_at(rx, Utc::now().timestamp());
    }

    fn on_connected_at(&self, rx: Arc<AtomicI64>, now: i64) {
        let mut s = self.inner.lock().unwrap();
        s.connects += 1;
        s.connected_since = Some(now);
        s.rx = Some(rx);
    }

    pub fn on_disconnected(&self) {
        let mut s = self.inner.lock().unwrap();
        if let Some(rx) = s.rx.take() {
            s.last_rx = Some(rx.load(Ordering::Relaxed));
        }
        s.connected_since = None;
    }

    pub fn record_send(&self, result: Result<(), &str>) {
        self.record_send_at(result, Utc::now().timestamp());
    }

    fn record_send_at(&self, result: Result<(), &str>, now: i64) {
        let mut s = self.inner.lock().unwrap();
        s.last_send_at = Some(now);
        s.last_send_ok = Some(result.is_ok());
        s.last_send_error = result.err().map(str::to_string);
    }

    pub fn snapshot(&self) -> LinkSnapshot {
        self.snapshot_at(Utc::now().timestamp())
    }

    fn snapshot_at(&self, now: i64) -> LinkSnapshot {
        let s = self.inner.lock().unwrap();
        let last_rx = match &s.rx {
            Some(rx) => Some(rx.load(Ordering::Relaxed)),
            None => s.last_rx,
        };
        LinkSnapshot {
            connected: s.rx.is_some(),
            connected_since: s.connected_since,
            last_rx,
            last_rx_age_secs: last_rx.map(|t| (now - t).max(0)),
            // The first connect is not a reconnect.
            reconnect_count: s.connects.saturating_sub(1),
            last_send_ok: s.last_send_ok,
            last_send_at: s.last_send_at,
            last_send_error: s.last_send_error.clone(),
            healthy_within_secs: self.healthy_within_secs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unhealthy_with_nothing_known() {
        let snap = LinkState::new().snapshot_at(1000);
        assert!(!snap.connected);
        assert_eq!(snap.last_rx, None);
        assert!(!snap.healthy());
    }

    #[test]
    fn tracks_rx_age_connects_and_sends() {
        let state = LinkState::new();
        let rx = Arc::new(AtomicI64::new(900));
        state.on_connected_at(rx.clone(), 900);
        let snap = state.snapshot_at(1000);
        assert!(snap.connected && snap.healthy());
        assert_eq!(snap.connected_since, Some(900));
        assert_eq!(snap.last_rx_age_secs, Some(100));
        assert_eq!(snap.reconnect_count, 0);

        rx.store(990, Ordering::Relaxed);
        assert_eq!(state.snapshot_at(1000).last_rx_age_secs, Some(10));

        state.record_send_at(Err("write link closed"), 995);
        let snap = state.snapshot_at(1000);
        assert_eq!(snap.last_send_ok, Some(false));
        assert_eq!(snap.last_send_at, Some(995));
        assert_eq!(snap.last_send_error.as_deref(), Some("write link closed"));
        state.record_send_at(Ok(()), 996);
        assert_eq!(state.snapshot_at(1000).last_send_error, None);
    }

    #[test]
    fn disconnect_keeps_last_rx_and_goes_stale() {
        let state = LinkState::new();
        state.on_connected_at(Arc::new(AtomicI64::new(950)), 900);
        state.on_disconnected();
        let snap = state.snapshot_at(1000);
        assert!(!snap.connected);
        assert_eq!(snap.connected_since, None);
        assert_eq!(snap.last_rx, Some(950));
        assert!(snap.healthy());
        assert!(!state
            .snapshot_at(950 + HEALTHY_RX_WITHIN_SECS + 1)
            .healthy());

        state.on_connected_at(Arc::new(AtomicI64::new(1100)), 1100);
        assert_eq!(state.snapshot_at(1100).reconnect_count, 1);
    }

    #[test]
    fn health_threshold_outlasts_a_long_watchdog() {
        let state = LinkState::with_read_idle(Some(std::time::Duration::from_secs(600)));
        state.on_connected_at(Arc::new(AtomicI64::new(0)), 0);
        assert!(state.snapshot_at(660).healthy());
        assert!(!state.snapshot_at(661).healthy());

        let state = LinkState::with_read_idle(None);
        state.on_connected_at(Arc::new(AtomicI64::new(0)), 0);
        assert!(!state.snapshot_at(HEALTHY_RX_WITHIN_SECS + 1).healthy());
    }
}
