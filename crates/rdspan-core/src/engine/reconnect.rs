//! Auto-reconnect policy (mstsc "Attempting to reconnect (n of 20)").

use std::time::Duration;

/// Default number of reconnect attempts when the settings say 0.
pub const DEFAULT_MAX_RETRIES: u32 = 20;
/// First backoff step.
pub const BACKOFF_START: Duration = Duration::from_secs(1);
/// Backoff cap.
pub const BACKOFF_CAP: Duration = Duration::from_secs(10);

/// Delay before reconnect attempt `attempt` (1-based): 1 s, 2 s, 4 s, 8 s, then 10 s.
pub fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
    let d = BACKOFF_START.saturating_mul(1u32 << shift);
    d.min(BACKOFF_CAP)
}

/// Effective retry limit for `autoreconnect_max_retries` (0 means "use the default").
pub fn max_retries(configured: u32) -> u32 {
    if configured == 0 {
        DEFAULT_MAX_RETRIES
    } else {
        configured
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule() {
        let secs: Vec<u64> = (1..=8).map(|a| backoff_delay(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 10, 10, 10, 10]);
        assert_eq!(backoff_delay(0).as_secs(), 1);
        assert_eq!(backoff_delay(u32::MAX).as_secs(), 10);
    }

    #[test]
    fn retries() {
        assert_eq!(max_retries(0), 20);
        assert_eq!(max_retries(5), 5);
    }
}
