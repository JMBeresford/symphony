//! Run-attempt lifecycle and orchestration-state enums (SPEC §7).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Internal claim state for an issue, distinct from tracker state (SPEC §7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrchestrationState {
    /// Not running and no retry scheduled.
    Unclaimed,
    /// Reserved to prevent duplicate dispatch (in practice Running or RetryQueued).
    Claimed,
    /// Worker task exists and the issue is tracked in the `running` map.
    Running,
    /// Worker not running, but a retry timer exists in `retry_attempts`.
    RetryQueued,
    /// Claim removed (issue terminal/non-active/missing, or retry path completed
    /// without re-dispatch).
    Released,
}

/// Phases a single run attempt transitions through (SPEC §7.2). Distinct terminal
/// reasons matter because retry logic and logs differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunPhase {
    PreparingWorkspace,
    BuildingPrompt,
    LaunchingAgentProcess,
    InitializingSession,
    StreamingTurn,
    Finishing,
    Succeeded,
    Failed,
    TimedOut,
    Stalled,
    CanceledByReconciliation,
}

/// One execution attempt for one issue (SPEC §4.1.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunAttempt {
    pub issue_id: String,
    pub issue_identifier: String,
    /// `None` for the first run, `Some(>=1)` for retries/continuation.
    pub attempt: Option<u32>,
    pub workspace_path: String,
    pub started_at: DateTime<Utc>,
    pub status: RunPhase,
    pub error: Option<String>,
}
