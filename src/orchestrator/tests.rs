//! Orchestrator runtime integration tests using a fake in-memory tracker and the
//! test-only dispatch path (no real Copilot agent). Covers SPEC §17.4 wiring beyond the
//! pure-logic unit tests in `schedule`/`retry`/`reconcile`.

use std::sync::Arc;

use tokio::sync::Mutex;

use super::*;
use crate::config::ServiceConfig;
use crate::domain::{Issue, WorkflowDefinition};
use crate::tracker::{IssueTracker, TrackerError};

/// A fake tracker returning canned candidate/refresh results.
#[derive(Default)]
struct FakeTracker {
    candidates: Mutex<Vec<Issue>>,
    refresh: Mutex<Vec<Issue>>,
    terminal: Mutex<Vec<Issue>>,
}

impl FakeTracker {
    fn with_candidates(issues: Vec<Issue>) -> Self {
        Self {
            candidates: Mutex::new(issues.clone()),
            refresh: Mutex::new(issues),
            terminal: Mutex::new(vec![]),
        }
    }
}

impl IssueTracker for FakeTracker {
    async fn fetch_candidate_issues(&self) -> Result<Vec<Issue>, TrackerError> {
        Ok(self.candidates.lock().await.clone())
    }
    async fn fetch_issues_by_states(&self, states: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if states.is_empty() {
            return Ok(vec![]);
        }
        Ok(self.terminal.lock().await.clone())
    }
    async fn fetch_issue_states_by_ids(&self, ids: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let refresh = self.refresh.lock().await.clone();
        Ok(refresh.into_iter().filter(|i| ids.contains(&i.id)).collect())
    }
}

fn issue(id: &str, state: &str) -> Issue {
    Issue {
        id: id.to_string(),
        identifier: format!("acme/web#{id}"),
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

fn config(yaml: &str) -> ServiceConfig {
    let env = |k: &str| if k == "GITHUB_TOKEN" { Some("t".into()) } else { None };
    let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
    let wf = WorkflowDefinition::new(v, String::new());
    ServiceConfig::from_workflow_with_env(&wf, std::path::Path::new("/r"), &env).unwrap()
}

fn make_orch(cfg: ServiceConfig, tracker: FakeTracker) -> Orchestrator<FakeTracker> {
    let workspace = Arc::new(WorkspaceManager::new(
        cfg.workspace.clone(),
        cfg.hooks.clone(),
    ));
    let workflow = WorkflowDefinition::new(WorkflowDefinition::empty_config(), "do it".to_string());
    let mut o = Orchestrator::new(cfg, workflow, Arc::new(tracker), workspace);
    // Use the test dispatch path: report a normal exit immediately instead of launching
    // a real Copilot agent.
    o.test_outcome = Some(WorkerOutcome::Normal);
    o
}

#[tokio::test]
async fn tick_dispatches_eligible_issue() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let tracker = FakeTracker::with_candidates(vec![issue("1", "Todo")]);
    let mut o = make_orch(cfg, tracker);

    o.tick().await;

    assert!(o.state().running.contains_key("1"));
    assert!(o.state().claimed.contains("1"));
}

#[tokio::test]
async fn tick_respects_global_concurrency() {
    let cfg = config(
        "tracker:\n  kind: github\n  owner: a\n  project_number: 1\nagent:\n  max_concurrent_agents: 1",
    );
    let tracker = FakeTracker::with_candidates(vec![issue("1", "Todo"), issue("2", "Todo")]);
    let mut o = make_orch(cfg, tracker);

    o.tick().await;

    assert_eq!(o.state().running.len(), 1, "only one slot available");
}

#[tokio::test]
async fn normal_exit_schedules_continuation_retry() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let tracker = FakeTracker::with_candidates(vec![issue("1", "Todo")]);
    let mut o = make_orch(cfg, tracker);

    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "In Progress"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );

    o.handle_worker_exit("1".to_string(), WorkerOutcome::Normal);

    let retry = o.state().retry_attempts.get("1").expect("retry scheduled");
    assert_eq!(retry.delay_kind, crate::domain::RetryDelayKind::Continuation);
    assert_eq!(retry.attempt, 1);
    assert!(o.state().completed.contains("1"));
}

#[tokio::test]
async fn abnormal_exit_schedules_backoff_retry() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let tracker = FakeTracker::with_candidates(vec![]);
    let mut o = make_orch(cfg, tracker);

    // Seed a running entry as if it had been dispatched on its first attempt.
    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "In Progress"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );

    o.handle_worker_exit("1".to_string(), WorkerOutcome::Abnormal("boom".to_string()));

    let retry = o.state().retry_attempts.get("1").expect("retry scheduled");
    assert_eq!(retry.delay_kind, crate::domain::RetryDelayKind::Backoff);
    assert_eq!(retry.attempt, 1);
    assert_eq!(retry.error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn reconcile_terminal_state_terminates_running() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    // Candidate dispatched as Todo, but refresh reports it Done (terminal).
    let tracker = FakeTracker {
        candidates: Mutex::new(vec![issue("1", "Todo")]),
        refresh: Mutex::new(vec![issue("1", "Done")]),
        terminal: Mutex::new(vec![]),
    };
    let mut o = make_orch(cfg, tracker);

    // Manually place a running entry (avoid the worker auto-exiting in this test).
    o.test_outcome = None; // don't auto-exit; we only test reconcile
    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "Todo"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );
    o.state.claimed.insert("1".to_string());

    o.reconcile().await;

    assert!(!o.state().running.contains_key("1"), "terminal issue terminated");
    assert!(!o.state().claimed.contains("1"), "claim released");
}

#[tokio::test]
async fn reconcile_active_state_updates_snapshot() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let tracker = FakeTracker {
        candidates: Mutex::new(vec![]),
        refresh: Mutex::new(vec![issue("1", "In Progress")]),
        terminal: Mutex::new(vec![]),
    };
    let mut o = make_orch(cfg, tracker);
    o.test_outcome = None;
    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "Todo"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );

    o.reconcile().await;

    assert_eq!(o.state().running.get("1").unwrap().issue.state, "In Progress");
}

#[tokio::test]
async fn agent_event_accumulates_token_totals() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let mut o = make_orch(cfg, FakeTracker::default());
    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "In Progress"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );

    let ev = crate::agent::AgentEvent {
        event: "notification".to_string(),
        timestamp: Utc::now(),
        agent_pid: Some("123".to_string()),
        message: Some("working".to_string()),
        usage: Some(crate::agent::TokenUsage {
            input_tokens: 100,
            output_tokens: 40,
            total_tokens: 140,
        }),
        rate_limits: None,
    };
    o.handle_agent_event("1", ev.clone());
    assert_eq!(o.state().agent_totals.total_tokens, 140);

    // A second absolute-total event only adds the delta (no double counting).
    let mut ev2 = ev;
    ev2.usage = Some(crate::agent::TokenUsage {
        input_tokens: 150,
        output_tokens: 60,
        total_tokens: 210,
    });
    o.handle_agent_event("1", ev2);
    assert_eq!(o.state().agent_totals.total_tokens, 210);
    assert_eq!(o.state().running.get("1").unwrap().session.last_message.as_deref(), Some("working"));
}

#[tokio::test]
async fn retry_fire_releases_claim_when_issue_absent() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let tracker = FakeTracker::with_candidates(vec![]); // issue no longer a candidate
    let mut o = make_orch(cfg, tracker);

    o.state.claimed.insert("1".to_string());
    o.state.retry_attempts.insert(
        "1".to_string(),
        crate::domain::RetryEntry {
            issue_id: "1".to_string(),
            identifier: "acme/web#1".to_string(),
            attempt: 1,
            due_at_ms: 0,
            error: None,
            delay_kind: crate::domain::RetryDelayKind::Continuation,
        },
    );

    o.handle_retry_fire("1".to_string()).await;

    assert!(!o.state().claimed.contains("1"), "claim released when issue gone");
    assert!(!o.state().retry_attempts.contains_key("1"));
}

#[tokio::test]
async fn retry_fire_requeues_on_slot_exhaustion() {
    let cfg = config(
        "tracker:\n  kind: github\n  owner: a\n  project_number: 1\nagent:\n  max_concurrent_agents: 1",
    );
    let tracker = FakeTracker::with_candidates(vec![issue("1", "Todo")]);
    let mut o = make_orch(cfg, tracker);

    // Fill the only slot with a different running issue.
    o.state.running.insert(
        "other".to_string(),
        RunningEntry {
            identifier: "acme/web#other".to_string(),
            issue: issue("other", "In Progress"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now(),
        },
    );
    o.state.retry_attempts.insert(
        "1".to_string(),
        crate::domain::RetryEntry {
            issue_id: "1".to_string(),
            identifier: "acme/web#1".to_string(),
            attempt: 2,
            due_at_ms: 0,
            error: None,
            delay_kind: crate::domain::RetryDelayKind::Backoff,
        },
    );

    o.handle_retry_fire("1".to_string()).await;

    let retry = o.state().retry_attempts.get("1").expect("requeued");
    assert_eq!(retry.error.as_deref(), Some("no available orchestrator slots"));
    assert_eq!(retry.attempt, 3);
}

#[tokio::test]
async fn reconcile_stall_detection_terminates_and_retries() {
    let cfg = config(
        "tracker:\n  kind: github\n  owner: a\n  project_number: 1\ncopilot:\n  stall_timeout_ms: 50",
    );
    // Refresh would report active, but stall detection (Part A) runs first.
    let tracker = FakeTracker {
        candidates: Mutex::new(vec![]),
        refresh: Mutex::new(vec![issue("1", "In Progress")]),
        terminal: Mutex::new(vec![]),
    };
    let mut o = make_orch(cfg, tracker);
    o.test_outcome = None;

    // Seed a running entry whose last activity is well past the stall threshold.
    o.state.running.insert(
        "1".to_string(),
        RunningEntry {
            identifier: "acme/web#1".to_string(),
            issue: issue("1", "In Progress"),
            session: LiveSession::default(),
            retry_attempt: None,
            started_at: Utc::now() - chrono::Duration::seconds(5),
        },
    );
    o.state.claimed.insert("1".to_string());

    o.reconcile().await;

    assert!(!o.state().running.contains_key("1"), "stalled worker terminated");
    let retry = o.state().retry_attempts.get("1").expect("retry scheduled after stall");
    assert_eq!(retry.delay_kind, crate::domain::RetryDelayKind::Backoff);
    assert_eq!(retry.error.as_deref(), Some("session stalled"));
}

#[tokio::test]
async fn failed_reload_keeps_last_known_good_config() {
    let cfg = config(
        "tracker:\n  kind: github\n  owner: a\n  project_number: 1\npolling:\n  interval_ms: 12345",
    );
    let mut o = make_orch(cfg, FakeTracker::default());
    let before = o.state().poll_interval_ms;
    assert_eq!(before, 12345);

    o.apply_config_update(crate::config::ConfigUpdate::Failed("bad yaml".to_string()));

    assert_eq!(o.state().poll_interval_ms, before, "config unchanged after failed reload");
}

#[tokio::test]
async fn successful_reload_reapplies_poll_interval() {
    let cfg = config("tracker:\n  kind: github\n  owner: a\n  project_number: 1");
    let mut o = make_orch(cfg, FakeTracker::default());

    let new_cfg = config(
        "tracker:\n  kind: github\n  owner: a\n  project_number: 1\npolling:\n  interval_ms: 999\nagent:\n  max_concurrent_agents: 3",
    );
    let new_wf = WorkflowDefinition::new(WorkflowDefinition::empty_config(), "new prompt".to_string());
    o.apply_config_update(crate::config::ConfigUpdate::Reloaded {
        workflow: new_wf,
        config: new_cfg,
    });

    assert_eq!(o.state().poll_interval_ms, 999);
    assert_eq!(o.state().max_concurrent_agents, 3);
}
