//! Orchestrator runtime state (SPEC §4.1.8) — the single authoritative scheduling state.
//!
//! This module holds the *data* view of orchestrator state. Runtime-only handles
//! (worker task handles, retry timer handles) live in the `orchestrator` module so that
//! this domain type stays serializable for the future runtime-snapshot API (SPEC §13.3).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Issue, LiveSession, RetryEntry};

/// Aggregate token + runtime accounting (SPEC §13.5).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub seconds_running: f64,
}

/// One running issue entry tracked in `OrchestratorState.running` (SPEC §16.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningEntry {
    pub identifier: String,
    pub issue: Issue,
    pub session: LiveSession,
    /// `None` for the first run, `Some(>=1)` for retries/continuation.
    pub retry_attempt: Option<u32>,
    pub started_at: DateTime<Utc>,
}

/// Single authoritative in-memory state owned by the orchestrator (SPEC §4.1.8).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrchestratorState {
    pub poll_interval_ms: u64,
    pub max_concurrent_agents: u32,
    /// `issue_id -> running entry`.
    pub running: HashMap<String, RunningEntry>,
    /// Set of issue IDs reserved/running/retrying.
    pub claimed: HashSet<String>,
    /// `issue_id -> RetryEntry`.
    pub retry_attempts: HashMap<String, RetryEntry>,
    /// Bookkeeping only, not dispatch gating.
    pub completed: HashSet<String>,
    pub agent_totals: AgentTotals,
    /// Latest rate-limit snapshot from agent events, if any.
    pub rate_limits: Option<serde_json::Value>,
}

impl OrchestratorState {
    pub fn new(poll_interval_ms: u64, max_concurrent_agents: u32) -> Self {
        Self {
            poll_interval_ms,
            max_concurrent_agents,
            ..Default::default()
        }
    }

    pub fn running_count(&self) -> u32 {
        self.running.len() as u32
    }

    /// Available global dispatch slots: `max(max_concurrent_agents - running_count, 0)`
    /// (SPEC §8.2).
    pub fn available_slots(&self) -> u32 {
        self.max_concurrent_agents
            .saturating_sub(self.running_count())
    }

    /// Count currently-running issues by their tracked state (normalized lowercase),
    /// for per-state concurrency limiting (SPEC §8.2).
    pub fn running_count_for_state(&self, normalized_state: &str) -> u32 {
        self.running
            .values()
            .filter(|e| e.issue.normalized_state() == normalized_state)
            .count() as u32
    }
}
