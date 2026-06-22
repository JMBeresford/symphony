//! Typed configuration layer (SPEC §6).
//!
//! Resolves the raw `WORKFLOW.md` front-matter map into a strongly-typed
//! [`ServiceConfig`], applying defaults, `$VAR`/`~` resolution, coercion, and dispatch
//! preflight validation. Also provides dynamic-reload support (SPEC §6.2) via
//! [`watch`](reload::watch).
//!
//! ## Substitutions from the reference spec
//! * The `tracker` block targets **GitHub Projects v2** (`kind: github`) instead of
//!   Linear. `project_slug` is replaced by `owner` + `project_number`.
//! * The Codex `codex` block is renamed `copilot` and drives the GitHub Copilot CLI via
//!   ACP (`copilot --acp`).

mod reload;
mod resolve;
mod types;
mod validate;

use std::path::Path;

use serde_yaml::Value;

use crate::domain::WorkflowDefinition;

pub use reload::{watch, ConfigUpdate, ConfigWatcher};
pub use resolve::EnvLookup;
pub use types::{
    AgentConfig, CopilotConfig, HooksConfig, PollingConfig, ServiceConfig, TrackerConfig,
    WorkspaceConfig,
};

/// Default endpoint for the GitHub GraphQL API (SPEC §6.4, adapted for GitHub).
pub const DEFAULT_GITHUB_ENDPOINT: &str = "https://api.github.com/graphql";
/// Canonical environment variables consulted for the tracker token when none is set.
pub const GITHUB_TOKEN_ENV: &str = "GITHUB_TOKEN";
pub const GITHUB_TOKEN_ENV_FALLBACK: &str = "GH_TOKEN";

/// Errors raised while building or validating typed config (SPEC §6.3 / §6.4).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("config field '{field}' must be {expected}")]
    TypeError { field: String, expected: String },

    #[error("config field '{field}' is invalid: {reason}")]
    InvalidValue { field: String, reason: String },

    #[error("unsupported_tracker_kind: '{0}' (supported: github)")]
    UnsupportedTrackerKind(String),

    #[error("missing_tracker_kind: tracker.kind is required for dispatch")]
    MissingTrackerKind,

    #[error("missing_tracker_api_key: tracker token is empty after $VAR resolution")]
    MissingTrackerToken,

    #[error("missing_tracker_owner: tracker.owner is required when tracker.kind=github")]
    MissingTrackerOwner,

    #[error(
        "missing_tracker_project_slug: tracker.project_number is required when tracker.kind=github"
    )]
    MissingTrackerProjectNumber,

    #[error("missing_codex_command: copilot.command must be present and non-empty")]
    MissingAgentCommand,
}

impl ServiceConfig {
    /// Build a typed [`ServiceConfig`] from a parsed [`WorkflowDefinition`] using the
    /// real process environment for `$VAR` resolution.
    ///
    /// `workflow_dir` is the directory containing the selected `WORKFLOW.md`; relative
    /// `workspace.root` values resolve against it (SPEC §6.1).
    pub fn from_workflow(
        workflow: &WorkflowDefinition,
        workflow_dir: &Path,
    ) -> Result<Self, ConfigError> {
        Self::from_workflow_with_env(workflow, workflow_dir, &resolve::std_env)
    }

    /// Like [`from_workflow`](Self::from_workflow) but with an injectable environment
    /// lookup, used for deterministic tests.
    pub fn from_workflow_with_env(
        workflow: &WorkflowDefinition,
        workflow_dir: &Path,
        env: &EnvLookup,
    ) -> Result<Self, ConfigError> {
        let root = workflow
            .config
            .as_mapping()
            .map(|_| &workflow.config)
            .unwrap_or(&Value::Null);

        let tracker = types::TrackerConfig::from_value(get(root, "tracker"), env)?;
        let polling = types::PollingConfig::from_value(get(root, "polling"))?;
        let workspace =
            types::WorkspaceConfig::from_value(get(root, "workspace"), workflow_dir, env)?;
        let hooks = types::HooksConfig::from_value(get(root, "hooks"))?;
        let agent = types::AgentConfig::from_value(get(root, "agent"))?;
        let copilot = types::CopilotConfig::from_value(get(root, "copilot"))?;

        Ok(ServiceConfig {
            tracker,
            polling,
            workspace,
            hooks,
            agent,
            copilot,
        })
    }

    /// Run dispatch preflight validation (SPEC §6.3): verify the workflow/config needed
    /// to poll and launch workers. Returns the first error encountered.
    pub fn validate_for_dispatch(&self) -> Result<(), ConfigError> {
        validate::validate_for_dispatch(self)
    }
}

/// Look up a key within a YAML mapping, returning `Value::Null` when absent or when the
/// root is not a mapping.
fn get<'a>(root: &'a Value, key: &str) -> &'a Value {
    root.get(key).unwrap_or(&Value::Null)
}
