//! Scheduled retry state for an issue (SPEC §4.1.7).

use serde::{Deserialize, Serialize};

/// Whether a scheduled retry is a short continuation (after a clean worker exit) or a
/// failure-driven exponential backoff retry (SPEC §8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetryDelayKind {
    /// Short fixed delay (~1000 ms) after a normal worker exit, to re-check whether the
    /// issue remains active and needs another worker session.
    Continuation,
    /// Failure-driven `min(10000 * 2^(attempt - 1), max_retry_backoff_ms)`.
    Backoff,
}

/// Scheduled retry state for an issue (SPEC §4.1.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryEntry {
    pub issue_id: String,
    /// Best-effort human ID for status surfaces/logs.
    pub identifier: String,
    /// 1-based attempt counter for the retry queue.
    pub attempt: u32,
    /// Monotonic clock timestamp (ms) when the retry is due.
    pub due_at_ms: u64,
    pub error: Option<String>,
    pub delay_kind: RetryDelayKind,
}
