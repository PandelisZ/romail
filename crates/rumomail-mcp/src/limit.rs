//! Token-bucket rate limiting for tool calls.

use std::time::Instant;

/// A token bucket whose rate can change between calls (the setting is
/// re-read for every request). Capacity is one minute's worth of calls, so a
/// fresh session may burst up to the per-minute limit and then proceeds at
/// the steady rate.
#[derive(Debug)]
pub struct TokenBucket {
    tokens: f64,
    refilled_at: Instant,
    started: bool,
}

impl Default for TokenBucket {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenBucket {
    pub fn new() -> Self {
        Self {
            tokens: 0.0,
            refilled_at: Instant::now(),
            started: false,
        }
    }

    /// Take one token. `per_minute == 0` means unlimited.
    pub fn try_take(&mut self, per_minute: u32) -> bool {
        self.try_take_at(per_minute, Instant::now())
    }

    pub fn try_take_at(&mut self, per_minute: u32, now: Instant) -> bool {
        if per_minute == 0 {
            return true;
        }
        let capacity = f64::from(per_minute);
        if !self.started {
            self.started = true;
            self.tokens = capacity;
        } else {
            let elapsed = now
                .saturating_duration_since(self.refilled_at)
                .as_secs_f64();
            self.tokens = (self.tokens + elapsed * capacity / 60.0).min(capacity);
        }
        self.refilled_at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn bursts_then_refills_at_the_steady_rate() {
        let mut b = TokenBucket::new();
        let t0 = Instant::now();
        for _ in 0..60 {
            assert!(b.try_take_at(60, t0));
        }
        assert!(!b.try_take_at(60, t0));
        // One token per second at 60/min.
        assert!(!b.try_take_at(60, t0 + Duration::from_millis(500)));
        assert!(b.try_take_at(60, t0 + Duration::from_millis(1600)));
        assert!(!b.try_take_at(60, t0 + Duration::from_millis(1700)));
        // Never more than a minute's worth, however long the pause.
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..60 {
            assert!(b.try_take_at(60, later));
        }
        assert!(!b.try_take_at(60, later));
    }

    #[test]
    fn zero_means_unlimited() {
        let mut b = TokenBucket::new();
        for _ in 0..10_000 {
            assert!(b.try_take(0));
        }
    }
}
