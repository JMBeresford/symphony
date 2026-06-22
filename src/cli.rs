//! CLI parsing and host lifecycle (SPEC §16.1 / §17.7).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{self, ServiceConfig};
use crate::orchestrator::Orchestrator;
use crate::tracker::GithubProjectsTracker;
use crate::workflow;
use crate::workspace::WorkspaceManager;

/// Symphony — orchestrate GitHub Copilot coding-agent sessions to work issues from a
/// GitHub Projects v2 board.
#[derive(Debug, Parser)]
#[command(name = "symphony", version, about)]
struct Cli {
    /// Path to the workflow contract. Defaults to `./WORKFLOW.md`.
    #[arg(value_name = "path-to-WORKFLOW.md")]
    workflow_path: Option<PathBuf>,

    /// Validate the workflow and configuration, then exit without polling the tracker or
    /// launching any agents. Useful for checking `WORKFLOW.md` safely before a real run.
    #[arg(long, visible_alias = "dry-run")]
    validate: bool,
}

/// Entry point invoked by `main`. Returns process exit code: success on clean shutdown,
/// failure on startup error or abnormal exit (SPEC §17.7).
pub async fn run() -> ExitCode {
    init_tracing();
    match run_inner().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %format!("{e:#}"), "symphony exited with error");
            eprintln!("symphony: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_inner() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Resolve the workflow path (explicit arg, else ./WORKFLOW.md) and require it to exist
    // (SPEC §17.7: error on nonexistent explicit path or missing default).
    let path = workflow::resolve_path(cli.workflow_path.as_deref());
    if !path.exists() {
        anyhow::bail!("workflow file not found: {}", path.display());
    }

    let workflow_def =
        workflow::load(&path).with_context(|| format!("loading workflow {}", path.display()))?;
    let workflow_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let config = ServiceConfig::from_workflow(&workflow_def, &workflow_dir)
        .context("building service configuration")?;

    // Validate early for a clean operator-visible message before any side effects.
    config
        .validate_for_dispatch()
        .context("dispatch configuration is invalid")?;

    // `--validate` / `--dry-run`: report success and exit without side effects.
    if cli.validate {
        // Surface effective settings an operator most often wants to confirm.
        let owner = config.tracker.owner.as_deref().unwrap_or("");
        let project = config
            .tracker
            .project_number
            .map(|n| n.to_string())
            .unwrap_or_default();
        info!(
            workflow = %path.display(),
            tracker_owner = owner,
            tracker_project_number = %project,
            active_states = ?config.tracker.active_states,
            poll_interval_ms = config.polling.interval_ms,
            max_concurrent_agents = config.agent.max_concurrent_agents,
            agent_command = %config.copilot.command,
            "configuration is valid"
        );
        println!(
            "OK: {} is valid (tracker=github owner={} project_number={}, agent='{}').",
            path.display(),
            owner,
            project,
            config.copilot.command
        );
        return Ok(());
    }

    let tracker = Arc::new(
        GithubProjectsTracker::from_config(config.tracker.clone())
            .context("initializing GitHub tracker")?,
    );
    let workspace = Arc::new(WorkspaceManager::new(
        config.workspace.clone(),
        config.hooks.clone(),
    ));

    // Begin watching WORKFLOW.md for dynamic reload (SPEC §6.2). Failure to start the
    // watcher is non-fatal: the service runs without live reload.
    let (watcher, updates) = match config::watch(&path) {
        Ok((w, rx)) => (Some(w), Some(rx)),
        Err(e) => {
            error!(error = %e, "failed to start workflow watcher; live reload disabled");
            (None, None)
        }
    };

    info!(workflow = %path.display(), "starting symphony");
    let orchestrator = Orchestrator::new(config, workflow_def, tracker, workspace);
    let result = orchestrator.run(updates).await;

    drop(watcher); // keep the watcher alive until the loop exits
    result
}

/// Configure structured logging to stderr (SPEC §13.2). Honors `RUST_LOG`, defaulting to
/// `info`. Set `SYMPHONY_LOG_JSON=1` for JSON-formatted logs.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let json = std::env::var("SYMPHONY_LOG_JSON").map(|v| v == "1").unwrap_or(false);
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
}
