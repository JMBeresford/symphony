//! Pure dispatch decision logic (SPEC §8.2): candidate eligibility, sorting, and
//! concurrency-slot calculation. These functions have no side effects so they can be
//! unit-tested deterministically (SPEC §17.4).

use crate::config::ServiceConfig;
use crate::domain::{Issue, OrchestratorState};

/// Sort issues by dispatch priority (SPEC §8.2):
/// 1. `priority` ascending (`None`/unknown sorts last),
/// 2. `created_at` oldest first (`None` sorts last),
/// 3. `identifier` lexicographic tie-breaker.
pub fn sort_for_dispatch(issues: &mut [Issue]) {
    issues.sort_by(|a, b| {
        priority_key(a.priority)
            .cmp(&priority_key(b.priority))
            .then_with(|| created_key(a).cmp(&created_key(b)))
            .then_with(|| a.identifier.cmp(&b.identifier))
    });
}

fn priority_key(p: Option<i64>) -> (u8, i64) {
    match p {
        Some(v) => (0, v),
        None => (1, 0), // unknown sorts last
    }
}

fn created_key(issue: &Issue) -> (u8, i64) {
    match issue.created_at {
        Some(ts) => (0, ts.timestamp_millis()),
        None => (1, 0), // unknown sorts last
    }
}

/// Whether an issue's required labels are all present (SPEC §5.3 / §8.2).
///
/// Matching ignores case and surrounding whitespace. A blank configured label matches
/// no issue. `issue.labels` are already normalized to trimmed/lowercased by the tracker.
pub fn has_required_labels(issue: &Issue, config: &ServiceConfig) -> bool {
    config.tracker.required_labels.iter().all(|req| {
        let needle = req.trim().to_lowercase();
        if needle.is_empty() {
            return false; // a blank configured label matches no issue
        }
        issue.labels.contains(&needle)
    })
}

/// Whether the `Todo` blocker rule passes (SPEC §8.2): if the issue state is `Todo`, do
/// not dispatch when any blocker is non-terminal. A blocker is terminal only when its
/// state is known and configured terminal; unknown blocker states are treated as
/// non-terminal (blocking) to stay safe.
pub fn blocker_rule_passes(issue: &Issue, config: &ServiceConfig) -> bool {
    if issue.normalized_state() != "todo" {
        return true;
    }
    issue.blocked_by.iter().all(|b| match &b.state {
        Some(state) => config.tracker.is_terminal_state(state),
        None => false,
    })
}

/// Available per-state concurrency slots for an issue's state (SPEC §8.2). Uses the
/// per-state override when configured, else the global limit, minus issues currently
/// running in that state.
pub fn per_state_slots_available(issue: &Issue, state: &OrchestratorState, config: &ServiceConfig) -> bool {
    let normalized = issue.normalized_state();
    let limit = config.agent.state_limit(&normalized);
    state.running_count_for_state(&normalized) < limit
}

/// Decide whether `issue` is dispatch-eligible right now (SPEC §8.2). `state` is the
/// current orchestrator state; the caller is responsible for global-slot gating across
/// the dispatch loop, but this function also checks it for completeness.
pub fn should_dispatch(issue: &Issue, state: &OrchestratorState, config: &ServiceConfig) -> bool {
    if !issue.has_required_fields() {
        return false;
    }
    if !config.tracker.is_active_state(&issue.state) || config.tracker.is_terminal_state(&issue.state) {
        return false;
    }
    if !has_required_labels(issue, config) {
        return false;
    }
    if state.running.contains_key(&issue.id) || state.claimed.contains(&issue.id) {
        return false;
    }
    if state.available_slots() == 0 {
        return false;
    }
    if !per_state_slots_available(issue, state, config) {
        return false;
    }
    if !blocker_rule_passes(issue, config) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::BlockerRef;
    use chrono::TimeZone;

    fn cfg(yaml: &str) -> ServiceConfig {
        let env = |k: &str| -> Option<String> {
            if k == "GITHUB_TOKEN" {
                Some("t".into())
            } else {
                None
            }
        };
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let wf = crate::domain::WorkflowDefinition::new(v, String::new());
        ServiceConfig::from_workflow_with_env(&wf, std::path::Path::new("/r"), &env).unwrap()
    }

    fn base_cfg() -> ServiceConfig {
        cfg("tracker:\n  kind: github\n  owner: a\n  project_number: 1")
    }

    fn issue(id: &str, state: &str) -> Issue {
        Issue {
            id: id.to_string(),
            identifier: id.to_string(),
            title: "t".to_string(),
            description: None,
            priority: None,
            state: state.to_string(),
            branch_name: None,
            url: None,
            labels: vec![],
            blocked_by: vec![],
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn sort_order_priority_then_created_then_identifier() {
        let mut a = issue("Z-1", "Todo");
        a.priority = Some(2);
        let mut b = issue("A-1", "Todo");
        b.priority = Some(1);
        let mut c = issue("M-1", "Todo"); // no priority -> last
        c.created_at = Some(utc_ymd(2020, 1, 1));
        let mut d = issue("N-1", "Todo");
        d.priority = Some(1);
        d.created_at = Some(utc_ymd(2019, 1, 1)); // older than b (no created)
        let mut v = vec![a.clone(), b.clone(), c.clone(), d.clone()];
        sort_for_dispatch(&mut v);
        // priority 1 group first: d (older created) before b (no created), then a (p2), then c (none)
        let ids: Vec<_> = v.iter().map(|i| i.identifier.clone()).collect();
        assert_eq!(ids, vec!["N-1", "A-1", "Z-1", "M-1"]);
    }

    fn utc_ymd(y: i32, m: u32, d: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    #[test]
    fn todo_with_nonterminal_blocker_not_eligible() {
        let config = base_cfg();
        let state = OrchestratorState::new(1000, 10);
        let mut i = issue("1", "Todo");
        i.blocked_by = vec![BlockerRef {
            id: None,
            identifier: None,
            state: Some("In Progress".to_string()),
        }];
        assert!(!should_dispatch(&i, &state, &config));
    }

    #[test]
    fn todo_with_terminal_blocker_eligible() {
        let config = base_cfg();
        let state = OrchestratorState::new(1000, 10);
        let mut i = issue("1", "Todo");
        i.blocked_by = vec![BlockerRef {
            id: None,
            identifier: None,
            state: Some("Done".to_string()),
        }];
        assert!(should_dispatch(&i, &state, &config));
    }

    #[test]
    fn unknown_blocker_state_blocks_todo() {
        let config = base_cfg();
        let state = OrchestratorState::new(1000, 10);
        let mut i = issue("1", "Todo");
        i.blocked_by = vec![BlockerRef { id: None, identifier: None, state: None }];
        assert!(!should_dispatch(&i, &state, &config));
    }

    #[test]
    fn non_active_state_not_eligible() {
        let config = base_cfg();
        let state = OrchestratorState::new(1000, 10);
        assert!(!should_dispatch(&issue("1", "Done"), &state, &config));
        assert!(!should_dispatch(&issue("1", "Backlog"), &state, &config));
    }

    #[test]
    fn required_labels_enforced() {
        let config = cfg("tracker:\n  kind: github\n  owner: a\n  project_number: 1\n  required_labels: [ready]");
        let state = OrchestratorState::new(1000, 10);
        let mut i = issue("1", "Todo");
        assert!(!should_dispatch(&i, &state, &config));
        i.labels = vec!["ready".to_string()];
        assert!(should_dispatch(&i, &state, &config));
    }

    #[test]
    fn already_running_or_claimed_not_eligible() {
        let config = base_cfg();
        let mut state = OrchestratorState::new(1000, 10);
        state.claimed.insert("1".to_string());
        assert!(!should_dispatch(&issue("1", "Todo"), &state, &config));
    }

    #[test]
    fn global_slot_exhaustion_blocks() {
        let config = base_cfg();
        let mut state = OrchestratorState::new(1000, 1);
        // one running fills the only slot
        state.running.insert(
            "x".to_string(),
            crate::domain::RunningEntry {
                identifier: "x".to_string(),
                issue: issue("x", "In Progress"),
                session: Default::default(),
                retry_attempt: None,
                started_at: chrono::Utc::now(),
            },
        );
        assert_eq!(state.available_slots(), 0);
        assert!(!should_dispatch(&issue("1", "Todo"), &state, &config));
    }

    #[test]
    fn per_state_limit_blocks() {
        let config = cfg(
            "tracker:\n  kind: github\n  owner: a\n  project_number: 1\nagent:\n  max_concurrent_agents: 10\n  max_concurrent_agents_by_state:\n    In Progress: 1",
        );
        let mut state = OrchestratorState::new(1000, 10);
        state.running.insert(
            "x".to_string(),
            crate::domain::RunningEntry {
                identifier: "x".to_string(),
                issue: issue("x", "In Progress"),
                session: Default::default(),
                retry_attempt: None,
                started_at: chrono::Utc::now(),
            },
        );
        // Another In Progress issue is blocked by the per-state cap of 1.
        assert!(!should_dispatch(&issue("2", "In Progress"), &state, &config));
        // But a Todo issue (different state, falls back to global limit) is fine.
        assert!(should_dispatch(&issue("3", "Todo"), &state, &config));
    }
}
