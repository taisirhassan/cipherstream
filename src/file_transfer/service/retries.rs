//! Decides when to try again after an interruption, and when to give up.

use std::time::Duration;

/// How long to keep trying to send or get a file without getting any further
pub(super) const RETRY_FOR: Duration = Duration::from_secs(5 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Retries {
    /// How far we, or the receiver, have got
    pub(super) done: u64,
    /// How often, and for how long, we have tried without getting any further
    failures: u32,
    pub(super) wasted: Duration,
}

impl Retries {
    /// How long to wait after an attempt that took up some time without success
    pub(super) fn next(&mut self, done: u64, wasted: Duration) -> Option<Duration> {
        if done > self.done {
            self.advance(done);
        } else {
            self.wasted += wasted;
        }
        if self.wasted > RETRY_FOR {
            return None;
        }
        let delay = FIRST_RETRY * 2_u32.saturating_pow(self.failures);
        let delay = delay.min(MAX_RETRY_DELAY);
        self.failures += 1;
        self.wasted += delay;
        Some(delay)
    }

    /// Something has arrived, so all that was wasted before does not count any more
    pub(super) fn advance(&mut self, done: u64) {
        *self = Self {
            done,
            ..Self::default()
        };
    }

    /// How long the next attempt can take without getting any further. The last one
    /// gets some time as well.
    pub(super) fn remaining(&self) -> Duration {
        RETRY_FOR.saturating_sub(self.wasted).max(MAX_RETRY_DELAY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sending_is_given_up_unless_there_is_progress() {
        let second = Duration::from_secs(1);
        let mut retries = Retries::default();
        assert_eq!(retries.next(0, second), Some(FIRST_RETRY));
        assert_eq!(retries.next(0, second), Some(2 * FIRST_RETRY));
        // Progress starts it all over
        assert_eq!(retries.next(1, second), Some(FIRST_RETRY));
        // Which reporting the same again does not
        let delays: Vec<_> = std::iter::from_fn(|| retries.next(1, second)).collect();
        assert!(delays.iter().all(|delay| *delay <= MAX_RETRY_DELAY));
        let waited: Duration = delays.iter().sum();
        assert!(waited > RETRY_FOR / 2 && waited <= RETRY_FOR + MAX_RETRY_DELAY);

        // One long attempt that leads nowhere is enough
        let mut retries = Retries::default();
        assert_eq!(retries.remaining(), RETRY_FOR);
        retries.wasted = RETRY_FOR / 2;
        assert_eq!(retries.remaining(), RETRY_FOR / 2);
        retries.wasted = RETRY_FOR;
        assert!(retries.remaining() > second);
        // What is wasted after something has arrived counts as well
        retries.advance(1);
        assert_eq!(retries.remaining(), RETRY_FOR);
        assert_eq!(retries.next(1, 2 * RETRY_FOR), None);
        assert_eq!(Retries::default().next(0, 2 * RETRY_FOR), None);
        assert!(Retries::default().next(1, 2 * RETRY_FOR).is_some());
    }
}
