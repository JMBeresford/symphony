//! Live coding-agent session metadata (SPEC §4.1.6).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// State tracked while a coding-agent subprocess is running (SPEC §4.1.6).
///
/// In this build the agent is GitHub Copilot driven over ACP; field names retain the
/// spec's `agent`-oriented semantics. `session_id` is `<thread_id>-<turn_id>` where
/// `thread_id` is the ACP session id and `turn_id` is a per-turn sequence (SPEC §4.2).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LiveSession {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    /// PID of the launched agent subprocess, if available.
    pub agent_pid: Option<String>,
    pub last_event: Option<String>,
    pub last_timestamp: Option<DateTime<Utc>>,
    pub last_message: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub last_reported_input_tokens: u64,
    pub last_reported_output_tokens: u64,
    pub last_reported_total_tokens: u64,
    /// Number of agent turns started within the current worker lifetime.
    pub turn_count: u32,
}
