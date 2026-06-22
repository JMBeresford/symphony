//! Retry/backoff decision logic (SPEC §8.3). Pure and unit-tested (SPEC §17.4).

/// Fixed short delay for continuation retries after a clean worker exit (SPEC §8.3).
pub const CONTINUATION_DELAY_MS: u64 = 1_000;

/// Base used for failure-driven exponential backoff (SPEC §8.3).
pub const BACKOFF_BASE_MS: u64 = 10_000;

/// Compute a failure-driven retry delay (SPEC §8.3):
/// `min(BACKOFF_BASE_MS * 2^(attempt - 1), max_backoff_ms)`.
///
/// `attempt` is 1-based. Values are saturated to avoid overflow at large attempts.
pub fn backoff_delay_ms(attempt: u32, max_backoff_ms: u64) -> u64 {
    let exp = attempt.saturating_sub(1);
    // Saturating shift: anything past 63 bits is clamped to the cap anyway.
    let factor = if exp >= 64 { u64::MAX } else { 1u64 << exp };
    let delay = BACKOFF_BASE_MS.saturating_mul(factor);
    delay.min(max_backoff_ms)
}

/// Normalize an attempt value: `None` (first run) maps to `0`, so the next attempt is `1`.
pub fn normalize_attempt(attempt: Option<u32>) -> u32 {
    attempt.unwrap_or(0)
}

/// The next attempt number given the current (possibly absent) attempt.
pub fn next_attempt(attempt: Option<u32>) -> u32 {
    normalize_attempt(attempt).saturating_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_then_caps() {
        let cap = 300_000;
        assert_eq!(backoff_delay_ms(1, cap), 10_000);
        assert_eq!(backoff_delay_ms(2, cap), 20_000);
        assert_eq!(backoff_delay_ms(3, cap), 40_000);
        assert_eq!(backoff_delay_ms(4, cap), 80_000);
        assert_eq!(backoff_delay_ms(5, cap), 160_000);
        // 6th would be 320_000 -> capped at 300_000.
        assert_eq!(backoff_delay_ms(6, cap), 300_000);
        assert_eq!(backoff_delay_ms(100, cap), 300_000);
    }

    #[test]
    fn backoff_respects_custom_cap() {
        assert_eq!(backoff_delay_ms(10, 25_000), 25_000);
    }

    #[test]
    fn attempt_helpers() {
        assert_eq!(normalize_attempt(None), 0);
        assert_eq!(normalize_attempt(Some(3)), 3);
        assert_eq!(next_attempt(None), 1);
        assert_eq!(next_attempt(Some(2)), 3);
    }
}
