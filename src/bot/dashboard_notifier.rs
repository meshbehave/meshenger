use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// At most one SSE refresh per this interval. Every stored packet notifies, and each
/// refresh makes every open dashboard re-run all of its queries.
const MIN_INTERVAL: Duration = Duration::from_secs(5);

struct Window {
    last_sent: Option<Instant>,
    /// A trailing refresh is already scheduled for the end of the window.
    trailing_scheduled: bool,
}

pub(super) struct DashboardNotifier {
    tx: Option<tokio::sync::broadcast::Sender<()>>,
    window: Arc<Mutex<Window>>,
    min_interval: Duration,
}

impl DashboardNotifier {
    pub(super) fn new() -> Self {
        Self::with_interval(MIN_INTERVAL)
    }

    fn with_interval(min_interval: Duration) -> Self {
        Self {
            tx: None,
            window: Arc::new(Mutex::new(Window {
                last_sent: None,
                trailing_scheduled: false,
            })),
            min_interval,
        }
    }

    pub(super) fn set_sender(&mut self, tx: tokio::sync::broadcast::Sender<()>) {
        self.tx = Some(tx);
    }

    /// Sends a refresh right away when the last one is old enough. Otherwise one trailing
    /// refresh is scheduled for the end of the window, so the final change of a burst is
    /// never left unannounced.
    pub(super) fn notify(&self) {
        let Some(tx) = &self.tx else { return };
        let now = Instant::now();
        let mut window = self.window.lock().unwrap();
        let wait = match window.last_sent {
            Some(sent) if now.duration_since(sent) < self.min_interval => {
                self.min_interval - now.duration_since(sent)
            }
            _ => Duration::ZERO,
        };
        if wait.is_zero() {
            window.last_sent = Some(now);
            let _ = tx.send(());
            return;
        }
        if window.trailing_scheduled {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        window.trailing_scheduled = true;
        let (tx, shared) = (tx.clone(), Arc::clone(&self.window));
        handle.spawn(async move {
            tokio::time::sleep(wait).await;
            let mut window = shared.lock().unwrap();
            window.trailing_scheduled = false;
            window.last_sent = Some(Instant::now());
            let _ = tx.send(());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notifier(interval: Duration) -> (DashboardNotifier, tokio::sync::broadcast::Receiver<()>) {
        let (tx, rx) = tokio::sync::broadcast::channel(16);
        let mut n = DashboardNotifier::with_interval(interval);
        n.set_sender(tx);
        (n, rx)
    }

    #[tokio::test]
    async fn burst_collapses_to_one_immediate_and_one_trailing_event() {
        let (n, mut rx) = notifier(Duration::from_millis(200));
        for _ in 0..50 {
            n.notify();
        }
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());

        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(rx.try_recv().is_ok(), "trailing refresh must arrive");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn quiet_period_sends_again_immediately() {
        let (n, mut rx) = notifier(Duration::from_millis(50));
        n.notify();
        assert!(rx.try_recv().is_ok());
        tokio::time::sleep(Duration::from_millis(80)).await;
        n.notify();
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn no_sender_is_a_no_op() {
        DashboardNotifier::new().notify();
    }
}
