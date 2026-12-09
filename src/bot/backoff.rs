//! Reconnect delay shared with the official Meshtastic SDK: exponential from 1 s, capped,
//! +/-20 % jitter, and the attempt counter resets only after a connection stayed up long enough.

use rand::Rng;
use std::time::Duration;

#[derive(Debug, Clone)]
pub(super) struct Backoff {
    attempt: u32,
    base: Duration,
    cap: Duration,
    jitter: f64,
    stable_after: Duration,
}

impl Backoff {
    pub(super) fn new(cap: Duration) -> Self {
        Self {
            attempt: 0,
            base: Duration::from_secs(1),
            cap,
            jitter: 0.2,
            stable_after: Duration::from_secs(30),
        }
    }

    /// `min(base * 2^(attempt-1), cap) * (1 + U(-jitter, +jitter))`, counting this call as an attempt.
    pub(super) fn next_delay<R: Rng>(&mut self, rng: &mut R) -> Duration {
        self.attempt = self.attempt.saturating_add(1);
        let exp = (self.attempt - 1).min(32);
        let raw = self
            .base
            .checked_mul(2u32.saturating_pow(exp))
            .map_or(self.cap, |d| d.min(self.cap));
        let factor = 1.0 + self.jitter * (2.0 * rng.gen::<f64>() - 1.0);
        raw.mul_f64(factor)
    }

    /// Call when a connection ends. Only a connection that stayed up `stable_after` resets the counter.
    pub(super) fn on_connected_for(&mut self, uptime: Duration) {
        if uptime >= self.stable_after {
            self.attempt = 0;
        }
    }

    /// Reset unconditionally. For links that are short-lived by design (the on-demand write link),
    /// where a delivered message, not 30 s of uptime, shows the path works.
    pub(super) fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::mock::StepRng;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    const DEFAULT_CAP: Duration = Duration::from_secs(60);

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn within(actual: Duration, nominal: u64) {
        let n = nominal as f64;
        let a = actual.as_secs_f64();
        assert!(
            a >= n * 0.8 - 1e-9 && a <= n * 1.2 + 1e-9,
            "{a}s not within 20% of {n}s"
        );
    }

    #[test]
    fn grows_1_2_4_to_the_cap_and_stays() {
        let mut b = Backoff::new(DEFAULT_CAP);
        let mut rng = StdRng::seed_from_u64(7);
        let want = [1, 2, 4, 8, 16, 32, 60, 60, 60];
        for nominal in want {
            within(b.next_delay(&mut rng), nominal);
        }
    }

    #[test]
    fn jitter_reaches_both_edges() {
        let mut lo = Backoff::new(DEFAULT_CAP);
        let mut hi = Backoff::new(DEFAULT_CAP);
        assert_eq!(
            lo.next_delay(&mut StepRng::new(0, 0)),
            Duration::from_millis(800)
        );
        assert!(hi.next_delay(&mut StepRng::new(u64::MAX, 0)) >= Duration::from_millis(1199));
    }

    #[test]
    fn custom_cap_applies() {
        let mut b = Backoff::new(secs(5));
        let mut rng = StdRng::seed_from_u64(1);
        let want = [1, 2, 4, 5, 5];
        for nominal in want {
            within(b.next_delay(&mut rng), nominal);
        }
    }

    #[test]
    fn resets_only_after_a_stable_connection() {
        let mut b = Backoff::new(DEFAULT_CAP);
        let mut rng = StdRng::seed_from_u64(2);
        for _ in 0..4 {
            b.next_delay(&mut rng);
        }
        b.on_connected_for(secs(29));
        within(b.next_delay(&mut rng), 16);
        b.on_connected_for(secs(30));
        within(b.next_delay(&mut rng), 1);
    }

    #[test]
    fn reset_starts_over() {
        let mut b = Backoff::new(DEFAULT_CAP);
        let mut rng = StdRng::seed_from_u64(5);
        for _ in 0..5 {
            b.next_delay(&mut rng);
        }
        b.reset();
        within(b.next_delay(&mut rng), 1);
    }

    #[test]
    fn a_connection_that_drops_at_once_keeps_growing() {
        let mut b = Backoff::new(DEFAULT_CAP);
        let mut rng = StdRng::seed_from_u64(3);
        for nominal in [1, 2, 4, 8] {
            b.on_connected_for(Duration::ZERO);
            within(b.next_delay(&mut rng), nominal);
        }
    }

    #[test]
    fn huge_attempt_counts_do_not_overflow() {
        let mut b = Backoff::new(DEFAULT_CAP);
        let mut rng = StdRng::seed_from_u64(4);
        for _ in 0..10 {
            b.next_delay(&mut rng);
        }
        for _ in 0..200 {
            within(b.next_delay(&mut rng), 60);
        }
    }
}
