//! Shared exponential retry backoff for daemon background workers (push queue, hub heartbeat,
//! render upload retries).

/// The wait after a first failed attempt; each subsequent failure doubles the wait.
pub const RETRY_MS: i64 = 5_000;

/// The longest wait between consecutive retries.
pub const RETRY_CAP_MS: i64 = 60_000;

/// The wait before trying again after `failures` (at least one) attempts in a row failed:
/// 5 s, doubling, capped at 60 s.
pub fn retry_delay_ms(failures: u32) -> i64 {
    let doublings = failures.saturating_sub(1).min(16);
    (RETRY_MS << doublings).min(RETRY_CAP_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_doubles_from_five_seconds_to_one_minute() {
        let waits: Vec<i64> = (1..=7).map(retry_delay_ms).collect();
        assert_eq!(
            waits,
            [5_000, 10_000, 20_000, 40_000, 60_000, 60_000, 60_000]
        );
        assert_eq!(retry_delay_ms(u32::MAX), 60_000);
    }
}
