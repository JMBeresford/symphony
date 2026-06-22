//! Normalized issue record (SPEC §4.1.1) and blocker references.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A reference to an issue that blocks another issue (SPEC §4.1.1 `blocked_by`).
///
/// In this build, blockers are derived from GitHub native issue dependencies
/// (blocked-by relations) rather than Linear inverse `blocks` relations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BlockerRef {
    pub id: Option<String>,
    pub identifier: Option<String>,
    pub state: Option<String>,
}

impl BlockerRef {
    /// Whether this blocker is in a terminal tracker state (case-insensitive match
    /// against the configured terminal states is performed by the caller; this helper
    /// only checks presence of a state value).
    pub fn has_state(&self) -> bool {
        self.state.is_some()
    }
}

/// Normalized issue record used by orchestration, prompt rendering, and observability
/// (SPEC §4.1.1).
///
/// Field names are deliberately stable because they are exposed to the Liquid prompt
/// template (SPEC §5.4 / §12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Stable tracker-internal ID. Used for tracker lookups and internal map keys.
    pub id: String,
    /// Human-readable ticket key (example: `ABC-123`). Used for logs and workspace
    /// naming. For GitHub this is rendered as `<owner>/<repo>#<number>`.
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    /// Lower numbers are higher priority in dispatch sorting.
    pub priority: Option<i64>,
    /// Current tracker state name (from the Projects v2 Status field in this build).
    pub state: String,
    /// Tracker-provided branch metadata if available.
    pub branch_name: Option<String>,
    pub url: Option<String>,
    /// Label names, trimmed and lowercased (SPEC §11.3).
    pub labels: Vec<String>,
    pub blocked_by: Vec<BlockerRef>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

impl Issue {
    /// Normalized state for comparison: lowercased (SPEC §4.2).
    pub fn normalized_state(&self) -> String {
        self.state.to_lowercase()
    }

    /// Whether this issue carries the minimum fields required to be dispatch-eligible
    /// (SPEC §8.2): non-empty `id`, `identifier`, `title`, and `state`.
    pub fn has_required_fields(&self) -> bool {
        !self.id.is_empty()
            && !self.identifier.is_empty()
            && !self.title.is_empty()
            && !self.state.is_empty()
    }
}
