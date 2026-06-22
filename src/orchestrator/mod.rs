//! Orchestrator runtime (SPEC §7, §8, §16).
//!
//! The orchestrator is the single authority that mutates scheduling state. All worker
//! outcomes, agent events, retry timers, and config reloads are funneled into one event
//! loop ([`Orchestrator::run`]) so state transitions are serialized (SPEC §7.4).

mod reconcile;
mod retry;
mod schedule;
mod worker;

pub use reconcile::ReconcileAction;
pub use schedule::{should_dispatch, sort_for_dispatch};
pub use worker::{WorkerContext, WorkerOutcome};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::agent::AgentEvent;
use crate::config::{ConfigUpdate, ServiceConfig};
use crate::domain::{
    Issue, LiveSession, OrchestratorState, RetryDelayKind, RetryEntry, RunningEntry,
    WorkflowDefinition,
};
use crate::tracker::IssueTracker;
use crate::workspace::WorkspaceManager;

/// Internal messages delivered to the single-authority event loop.
#[derive(Debug)]
pub enum Msg {
    /// A worker attempt finished (normal or abnormal exit).
    WorkerExit {
        issue_id: String,
        outcome: WorkerOutcome,
    },
    /// A scheduled retry timer fired for an issue.
    RetryFire(String),
}

/// The orchestrator, generic over the issue tracker for testability.
pub struct Orchestrator<T: IssueTracker> {
    config: ServiceConfig,
    workflow: WorkflowDefinition,
    tracker: Arc<T>,
    workspace: Arc<WorkspaceManager>,
    state: OrchestratorState,

    running_handles: HashMap<String, JoinHandle<()>>,
    retry_handles: HashMap<String, JoinHandle<()>>,

    msg_tx: mpsc::Sender<Msg>,
    msg_rx: mpsc::Receiver<Msg>,
    agent_tx: mpsc::Sender<(String, AgentEvent)>,
    agent_rx: mpsc::Receiver<(String, AgentEvent)>,

    start_instant: Instant,

    /// Test-only: when set, dispatch reports this outcome immediately instead of
    /// launching a real Copilot agent. Always `None` in production.
    test_outcome: Option<WorkerOutcome>,
}

impl<T: IssueTracker + Send + Sync + 'static> Orchestrator<T> {
    /// Construct an orchestrator from typed config, the parsed workflow, a tracker, and a
    /// workspace manager.
    pub fn new(
        config: ServiceConfig,
        workflow: WorkflowDefinition,
        tracker: Arc<T>,
        workspace: Arc<WorkspaceManager>,
    ) -> Self {
        let poll = config.polling.interval_ms;
        let max = config.agent.max_concurrent_agents;
        let (msg_tx, msg_rx) = mpsc::channel(256);
        let (agent_tx, agent_rx) = mpsc::channel(256);
        Self {
            config,
            workflow,
            tracker,
            workspace,
            state: OrchestratorState::new(poll, max),
            running_handles: HashMap::new(),
            retry_handles: HashMap::new(),
            msg_tx,
            msg_rx,
            agent_tx,
            agent_rx,
            start_instant: Instant::now(),
            test_outcome: None,
        }
    }

    /// A snapshot clone of the current orchestrator state (SPEC §13.3 seam).
    pub fn state(&self) -> &OrchestratorState {
        &self.state
    }

    /// Run the service event loop until shutdown (`Ctrl-C`) (SPEC §16.1).
    ///
    /// `config_updates` is an optional receiver of dynamic-reload results (SPEC §6.2);
    /// pass `None` to disable live reload.
    pub async fn run(
        mut self,
        mut config_updates: Option<mpsc::Receiver<ConfigUpdate>>,
    ) -> anyhow::Result<()> {
        // Startup validation: fail startup on error (SPEC §6.3 / §16.1).
        self.config
            .validate_for_dispatch()
            .map_err(|e| anyhow::anyhow!("startup validation failed: {e}"))?;

        self.startup_terminal_cleanup().await;

        let mut current_interval = self.state.poll_interval_ms;
        let mut ticker = new_ticker(current_interval);

        info!(
            poll_interval_ms = current_interval,
            max_concurrent_agents = self.state.max_concurrent_agents,
            "symphony orchestrator started"
        );

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    self.tick().await;
                }
                Some(msg) = self.msg_rx.recv() => {
                    self.handle_msg(msg).await;
                }
                Some((id, ev)) = self.agent_rx.recv() => {
                    self.handle_agent_event(&id, ev);
                }
                update = recv_opt(&mut config_updates) => {
                    if let Some(update) = update {
                        self.apply_config_update(update);
                    }
                }
                _ = tokio::signal::ctrl_c() => {
                    info!("shutdown signal received; stopping orchestrator");
                    break;
                }
            }

            // Re-apply poll interval if a reload changed it (SPEC §6.2).
            if self.state.poll_interval_ms != current_interval {
                current_interval = self.state.poll_interval_ms;
                ticker = new_ticker(current_interval);
                info!(poll_interval_ms = current_interval, "poll interval re-applied");
            }
        }

        self.shutdown().await;
        Ok(())
    }

    /// One poll-and-dispatch tick (SPEC §16.2).
    pub async fn tick(&mut self) {
        self.reconcile().await;

        if let Err(e) = self.config.validate_for_dispatch() {
            error!(error = %e, "dispatch validation failed; skipping dispatch this tick");
            return;
        }

        let mut candidates = match self.tracker.fetch_candidate_issues().await {
            Ok(c) => c,
            Err(e) => {
                error!(error = %e, "candidate fetch failed; skipping dispatch this tick");
                return;
            }
        };

        sort_for_dispatch(&mut candidates);

        for issue in candidates {
            if self.state.available_slots() == 0 {
                break;
            }
            if should_dispatch(&issue, &self.state, &self.config) {
                self.dispatch_issue(issue, None);
            }
        }
    }

    /// Reconcile active runs (SPEC §8.5 / §16.3).
    async fn reconcile(&mut self) {
        // Part A: stall detection.
        let stall_timeout = self.config.copilot.stall_timeout_ms;
        if stall_timeout > 0 {
            let now = Utc::now();
            let stalled: Vec<String> = self
                .state
                .running
                .iter()
                .filter_map(|(id, entry)| {
                    let reference = entry
                        .session
                        .last_timestamp
                        .unwrap_or(entry.started_at);
                    let elapsed_ms = (now - reference).num_milliseconds().max(0) as u64;
                    if elapsed_ms > stall_timeout {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for id in stalled {
                warn!(issue_id = %id, "session stalled; terminating and scheduling retry");
                let identifier = self
                    .state
                    .running
                    .get(&id)
                    .map(|e| e.identifier.clone())
                    .unwrap_or_else(|| id.clone());
                let attempt = self
                    .state
                    .running
                    .get(&id)
                    .and_then(|e| e.retry_attempt);
                self.terminate(&id, false, false).await;
                self.schedule_retry(
                    id,
                    identifier,
                    retry::next_attempt(attempt),
                    Some("session stalled".to_string()),
                    RetryDelayKind::Backoff,
                );
            }
        }

        // Part B: tracker state refresh.
        let running_ids: Vec<String> = self.state.running.keys().cloned().collect();
        if running_ids.is_empty() {
            return;
        }
        let refreshed = match self.tracker.fetch_issue_states_by_ids(&running_ids).await {
            Ok(r) => r,
            Err(e) => {
                debug!(error = %e, "running-state refresh failed; keeping workers running");
                return;
            }
        };
        for issue in refreshed {
            match reconcile::classify(&issue.state, &self.config) {
                ReconcileAction::TerminateAndClean => {
                    info!(issue_id = %issue.id, state = %issue.state, "issue terminal; terminating and cleaning workspace");
                    self.terminate(&issue.id, true, true).await;
                }
                ReconcileAction::TerminateNoClean => {
                    info!(issue_id = %issue.id, state = %issue.state, "issue no longer active; terminating without cleanup");
                    self.terminate(&issue.id, false, true).await;
                }
                ReconcileAction::UpdateSnapshot => {
                    if let Some(entry) = self.state.running.get_mut(&issue.id) {
                        entry.issue = issue;
                    }
                }
            }
        }
    }

    /// Dispatch a worker for an issue (SPEC §16.4).
    fn dispatch_issue(&mut self, issue: Issue, attempt: Option<u32>) {
        let issue_id = issue.id.clone();
        let identifier = issue.identifier.clone();
        let msg_tx = self.msg_tx.clone();
        let agent_tx = self.agent_tx.clone();

        let handle = if let Some(outcome) = self.test_outcome.clone() {
            let id = issue_id.clone();
            tokio::spawn(async move {
                let _ = msg_tx.send(Msg::WorkerExit { issue_id: id, outcome }).await;
            })
        } else {
            let ctx = self.worker_context();
            let id = issue_id.clone();
            let issue = issue.clone();
            tokio::spawn(async move {
                let outcome = worker::run_agent_attempt(ctx, issue, attempt, agent_tx).await;
                let _ = msg_tx.send(Msg::WorkerExit { issue_id: id, outcome }).await;
            })
        };

        self.running_handles.insert(issue_id.clone(), handle);
        self.state.running.insert(
            issue_id.clone(),
            RunningEntry {
                identifier: identifier.clone(),
                issue,
                session: LiveSession::default(),
                retry_attempt: attempt,
                started_at: Utc::now(),
            },
        );
        self.state.claimed.insert(issue_id.clone());
        self.state.retry_attempts.remove(&issue_id);
        if let Some(h) = self.retry_handles.remove(&issue_id) {
            h.abort();
        }
        info!(issue_id = %issue_id, identifier = %identifier, attempt = ?attempt, "dispatched worker");
    }

    /// Build a fresh worker context from current config so reloads are reflected.
    fn worker_context(&self) -> WorkerContext<T> {
        WorkerContext {
            workspace: self.workspace.clone(),
            tracker: self.tracker.clone(),
            prompt_template: self.workflow.prompt_template.clone(),
            copilot: self.config.copilot.clone(),
            max_turns: self.config.agent.max_turns,
            active_states: self.config.tracker.active_states.clone(),
        }
    }

    async fn handle_msg(&mut self, msg: Msg) {
        match msg {
            Msg::WorkerExit { issue_id, outcome } => self.handle_worker_exit(issue_id, outcome),
            Msg::RetryFire(issue_id) => self.handle_retry_fire(issue_id).await,
        }
    }

    /// Worker exit handling (SPEC §16.6).
    fn handle_worker_exit(&mut self, issue_id: String, outcome: WorkerOutcome) {
        self.running_handles.remove(&issue_id);
        let Some(entry) = self.state.running.remove(&issue_id) else {
            return; // already terminated by reconciliation
        };
        self.add_runtime_seconds(&entry);
        let identifier = entry.identifier.clone();

        match outcome {
            WorkerOutcome::Normal => {
                self.state.completed.insert(issue_id.clone());
                self.schedule_retry(
                    issue_id,
                    identifier,
                    1,
                    None,
                    RetryDelayKind::Continuation,
                );
            }
            WorkerOutcome::Abnormal(reason) => {
                warn!(issue_id = %issue_id, reason = %reason, "worker exited abnormally; scheduling backoff retry");
                let attempt = retry::next_attempt(entry.retry_attempt);
                self.schedule_retry(
                    issue_id,
                    identifier,
                    attempt,
                    Some(reason),
                    RetryDelayKind::Backoff,
                );
            }
        }
    }

    /// Retry timer fired (SPEC §16.6 / §8.3).
    async fn handle_retry_fire(&mut self, issue_id: String) {
        self.retry_handles.remove(&issue_id);
        let Some(retry_entry) = self.state.retry_attempts.remove(&issue_id) else {
            return;
        };

        let candidates = match self.tracker.fetch_candidate_issues().await {
            Ok(c) => c,
            Err(e) => {
                warn!(issue_id = %issue_id, error = %e, "retry poll failed; rescheduling");
                self.schedule_retry(
                    issue_id,
                    retry_entry.identifier,
                    retry_entry.attempt + 1,
                    Some("retry poll failed".to_string()),
                    RetryDelayKind::Backoff,
                );
                return;
            }
        };

        let Some(issue) = candidates.into_iter().find(|i| i.id == issue_id) else {
            self.state.claimed.remove(&issue_id); // release claim
            return;
        };

        // No longer active -> release claim.
        if !self.config.tracker.is_active_state(&issue.state)
            || self.config.tracker.is_terminal_state(&issue.state)
        {
            self.state.claimed.remove(&issue_id);
            return;
        }

        if self.state.available_slots() == 0 {
            self.schedule_retry(
                issue_id,
                issue.identifier.clone(),
                retry_entry.attempt + 1,
                Some("no available orchestrator slots".to_string()),
                RetryDelayKind::Backoff,
            );
            return;
        }

        self.dispatch_issue(issue, Some(retry_entry.attempt));
    }

    /// Schedule a retry timer for an issue (SPEC §8.3).
    fn schedule_retry(
        &mut self,
        issue_id: String,
        identifier: String,
        attempt: u32,
        error: Option<String>,
        delay_kind: RetryDelayKind,
    ) {
        if let Some(h) = self.retry_handles.remove(&issue_id) {
            h.abort();
        }
        let delay_ms = match delay_kind {
            RetryDelayKind::Continuation => retry::CONTINUATION_DELAY_MS,
            RetryDelayKind::Backoff => {
                retry::backoff_delay_ms(attempt, self.config.agent.max_retry_backoff_ms)
            }
        };
        let due_at_ms = self.start_instant.elapsed().as_millis() as u64 + delay_ms;

        self.state.retry_attempts.insert(
            issue_id.clone(),
            RetryEntry {
                issue_id: issue_id.clone(),
                identifier,
                attempt,
                due_at_ms,
                error,
                delay_kind,
            },
        );
        self.state.claimed.insert(issue_id.clone());

        let msg_tx = self.msg_tx.clone();
        let id = issue_id.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = msg_tx.send(Msg::RetryFire(id)).await;
        });
        self.retry_handles.insert(issue_id, handle);
    }

    /// Terminate a running worker (SPEC §8.5). Optionally clean the workspace and/or
    /// release the claim.
    async fn terminate(&mut self, issue_id: &str, cleanup_workspace: bool, release_claim: bool) {
        if let Some(handle) = self.running_handles.remove(issue_id) {
            handle.abort();
        }
        if let Some(entry) = self.state.running.remove(issue_id) {
            self.add_runtime_seconds(&entry);
            if cleanup_workspace {
                if let Err(e) = self.workspace.remove_for_issue(&entry.identifier).await {
                    warn!(issue_id = %issue_id, error = %e, "workspace cleanup failed");
                }
            }
        }
        if release_claim {
            self.state.claimed.remove(issue_id);
        }
    }

    /// Update aggregate runtime seconds when a session ends (SPEC §13.5).
    fn add_runtime_seconds(&mut self, entry: &RunningEntry) {
        let elapsed_ms = (Utc::now() - entry.started_at).num_milliseconds().max(0) as f64;
        self.state.agent_totals.seconds_running += elapsed_ms / 1000.0;
    }

    /// Update live-session metrics and token totals from an agent event (SPEC §13.5).
    fn handle_agent_event(&mut self, issue_id: &str, ev: AgentEvent) {
        if let Some(rl) = ev.rate_limits.clone() {
            self.state.rate_limits = Some(rl);
        }
        let Some(entry) = self.state.running.get_mut(issue_id) else {
            return;
        };
        let session = &mut entry.session;
        session.last_event = Some(ev.event.clone());
        session.last_timestamp = Some(ev.timestamp);
        if ev.message.is_some() {
            session.last_message = ev.message.clone();
        }
        if let Some(pid) = ev.agent_pid.clone() {
            session.agent_pid = Some(pid);
        }
        if let Some(usage) = ev.usage {
            // Prefer absolute totals; add deltas vs last reported to avoid double counting.
            let d_in = usage.input_tokens.saturating_sub(session.last_reported_input_tokens);
            let d_out = usage.output_tokens.saturating_sub(session.last_reported_output_tokens);
            let d_total = usage.total_tokens.saturating_sub(session.last_reported_total_tokens);

            session.input_tokens = usage.input_tokens;
            session.output_tokens = usage.output_tokens;
            session.total_tokens = usage.total_tokens;
            session.last_reported_input_tokens = usage.input_tokens;
            session.last_reported_output_tokens = usage.output_tokens;
            session.last_reported_total_tokens = usage.total_tokens;

            self.state.agent_totals.input_tokens += d_in;
            self.state.agent_totals.output_tokens += d_out;
            self.state.agent_totals.total_tokens += d_total;
        }
        if ev.event == "turn_completed" {
            entry.session.turn_count += 1;
        }
    }

    /// Startup terminal workspace cleanup (SPEC §8.6).
    async fn startup_terminal_cleanup(&mut self) {
        match self
            .tracker
            .fetch_issues_by_states(&self.config.tracker.terminal_states)
            .await
        {
            Ok(issues) => {
                for issue in issues {
                    if let Err(e) = self.workspace.remove_for_issue(&issue.identifier).await {
                        warn!(identifier = %issue.identifier, error = %e, "startup workspace cleanup failed");
                    }
                }
            }
            Err(e) => warn!(error = %e, "terminal-issue fetch failed during startup cleanup; continuing"),
        }
    }

    /// Apply a dynamic config reload (SPEC §6.2). Invalid reloads keep the last-known-good
    /// configuration and emit an operator-visible error.
    fn apply_config_update(&mut self, update: ConfigUpdate) {
        match update {
            ConfigUpdate::Reloaded { workflow, config } => {
                self.workflow = workflow;
                self.state.poll_interval_ms = config.polling.interval_ms;
                self.state.max_concurrent_agents = config.agent.max_concurrent_agents;
                self.workspace = Arc::new(WorkspaceManager::new(
                    config.workspace.clone(),
                    config.hooks.clone(),
                ));
                self.config = config;
                info!("workflow reloaded and re-applied");
            }
            ConfigUpdate::Failed(msg) => {
                error!(error = %msg, "workflow reload failed; keeping last known good configuration");
            }
        }
    }

    /// Abort all running workers and pending retry timers on shutdown.
    async fn shutdown(&mut self) {
        for (_, h) in self.running_handles.drain() {
            h.abort();
        }
        for (_, h) in self.retry_handles.drain() {
            h.abort();
        }
    }
}

/// Build a tokio interval whose first tick fires immediately (the startup tick).
fn new_ticker(interval_ms: u64) -> tokio::time::Interval {
    let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

/// Await an optional receiver: resolves to the next value, or never resolves when the
/// receiver is absent (live reload disabled).
async fn recv_opt(rx: &mut Option<mpsc::Receiver<ConfigUpdate>>) -> Option<ConfigUpdate> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
