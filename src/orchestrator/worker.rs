//! Worker attempt: workspace + prompt + ACP agent session (SPEC §16.5).

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::agent::{AgentEvent, AgentSession, TurnInput};
use crate::config::CopilotConfig;
use crate::domain::Issue;
use crate::tracker::IssueTracker;
use crate::workspace::WorkspaceManager;

/// Continuation guidance sent on turns after the first (SPEC §7.1 / §10.2): only
/// incremental guidance is sent, not the original task prompt which already lives in the
/// session history.
pub const CONTINUATION_GUIDANCE: &str =
    "Continue working on this issue using the context already in this session. If the \
     work is complete or ready for handoff, finalize it and summarize what changed. \
     Otherwise keep making progress.";

/// Immutable context shared by a worker attempt. Cloned per dispatch from current config.
#[derive(Clone)]
pub struct WorkerContext<T: IssueTracker> {
    pub workspace: Arc<WorkspaceManager>,
    pub tracker: Arc<T>,
    pub prompt_template: String,
    pub copilot: CopilotConfig,
    pub max_turns: u32,
    /// Active tracker states (case-insensitive) used to decide whether to continue with
    /// another turn after a state refresh (SPEC §16.5).
    pub active_states: Vec<String>,
}

impl<T: IssueTracker> WorkerContext<T> {
    fn state_is_active(&self, state: &str) -> bool {
        let s = state.trim().to_lowercase();
        self.active_states.iter().any(|a| a.trim().to_lowercase() == s)
    }
}

/// The outcome reported by a worker attempt back to the orchestrator (SPEC §16.6).
#[derive(Debug, Clone)]
pub enum WorkerOutcome {
    /// The worker finished its turn loop normally (issue went inactive or max_turns hit).
    Normal,
    /// The worker failed; the string is a concise reason for logs and retry bookkeeping.
    Abnormal(String),
}

/// Run a single worker attempt for `issue` (SPEC §16.5).
///
/// Agent events are forwarded to the orchestrator tagged with the issue id so the
/// single-authority loop can update live-session metrics and token totals.
pub async fn run_agent_attempt<T: IssueTracker>(
    ctx: WorkerContext<T>,
    issue: Issue,
    attempt: Option<u32>,
    agent_events: mpsc::Sender<(String, AgentEvent)>,
) -> WorkerOutcome {
    let issue_id = issue.id.clone();

    // 1. Workspace (runs after_create on new workspaces).
    let workspace = match ctx.workspace.create_for_issue(&issue.identifier).await {
        Ok(ws) => ws,
        Err(e) => return WorkerOutcome::Abnormal(format!("workspace error: {e}")),
    };

    // 2. before_run hook (fatal to the attempt on failure).
    if let Err(e) = ctx.workspace.run_before_run(&workspace).await {
        return WorkerOutcome::Abnormal(format!("before_run hook error: {e}"));
    }

    // 3. Start the ACP agent session in the per-issue workspace.
    let (aev_tx, mut aev_rx) = mpsc::channel::<AgentEvent>(64);
    let fwd_id = issue_id.clone();
    let fwd_events = agent_events.clone();
    let forwarder = tokio::spawn(async move {
        while let Some(ev) = aev_rx.recv().await {
            if fwd_events.send((fwd_id.clone(), ev)).await.is_err() {
                break;
            }
        }
    });

    let mut session = match AgentSession::start(
        &ctx.copilot.command,
        &workspace.path,
        &ctx.copilot,
        aev_tx,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            ctx.workspace.run_after_run(&workspace).await;
            forwarder.abort();
            return WorkerOutcome::Abnormal(format!("agent session startup error: {e}"));
        }
    };

    // 4. Turn loop (SPEC §16.5).
    let mut issue = issue;
    let mut turn_number: u32 = 1;
    let outcome = loop {
        let input = if turn_number == 1 {
            match crate::prompt::render(&ctx.prompt_template, &issue, attempt) {
                Ok(p) => TurnInput::Initial(p),
                Err(e) => break WorkerOutcome::Abnormal(format!("prompt error: {e}")),
            }
        } else {
            TurnInput::Continuation(CONTINUATION_GUIDANCE.to_string())
        };

        if let Err(e) = session.run_turn(input).await {
            break WorkerOutcome::Abnormal(format!("agent turn error: {e}"));
        }

        // Re-check tracker state between turns.
        match ctx.tracker.fetch_issue_states_by_ids(std::slice::from_ref(&issue_id)).await {
            Ok(refreshed) => {
                if let Some(updated) = refreshed.into_iter().next() {
                    issue = updated;
                }
            }
            Err(e) => break WorkerOutcome::Abnormal(format!("issue state refresh error: {e}")),
        }

        if !ctx.state_is_active(&issue.state) {
            break WorkerOutcome::Normal;
        }
        if turn_number >= ctx.max_turns {
            break WorkerOutcome::Normal;
        }
        turn_number += 1;
    };

    // 5. Teardown: stop session, best-effort after_run hook.
    session.stop().await;
    ctx.workspace.run_after_run(&workspace).await;
    forwarder.abort();
    outcome
}
