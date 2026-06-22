//! Typed configuration structures and their constructors from raw YAML (SPEC §6.4).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use super::resolve::{as_string, as_string_list, as_u64, expand_path, resolve_var, EnvLookup};
use super::{ConfigError, DEFAULT_GITHUB_ENDPOINT, GITHUB_TOKEN_ENV, GITHUB_TOKEN_ENV_FALLBACK};

/// Top-level typed runtime configuration derived from `WORKFLOW.md` front matter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub tracker: TrackerConfig,
    pub polling: PollingConfig,
    pub workspace: WorkspaceConfig,
    pub hooks: HooksConfig,
    pub agent: AgentConfig,
    pub copilot: CopilotConfig,
}

/// GitHub Projects v2 tracker configuration (replaces the Linear adapter, SPEC §5.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerConfig {
    /// Currently the only supported value is `github`. `None` when unset (a dispatch
    /// validation error, handled in [`super::validate`]).
    pub kind: Option<String>,
    pub endpoint: String,
    /// Auth token resolved from a literal or `$VAR`. Empty string means "missing".
    pub token: String,
    /// GitHub owner login (org or user) that owns the Projects v2 board.
    pub owner: Option<String>,
    /// Projects v2 board number.
    pub project_number: Option<u64>,
    /// Name of the single-select field used as the issue state.
    pub status_field: String,
    /// Name of the single-select field used as the issue priority.
    pub priority_field: String,
    pub required_labels: Vec<String>,
    pub active_states: Vec<String>,
    pub terminal_states: Vec<String>,
}

impl TrackerConfig {
    pub(super) fn from_value(value: &Value, env: &EnvLookup) -> Result<Self, ConfigError> {
        let kind = as_string(get(value, "kind"), "tracker.kind")?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let endpoint = as_string(get(value, "endpoint"), "tracker.endpoint")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GITHUB_ENDPOINT.to_string());

        // Token: explicit `token` (or `api_key` alias), resolving `$VAR`. If absent,
        // fall back to the canonical env vars. Empty => missing (validated later).
        let raw_token = as_string(get(value, "token"), "tracker.token")?
            .or(as_string(get(value, "api_key"), "tracker.api_key")?);
        let token = match raw_token {
            Some(t) => resolve_var(&t, env),
            None => env(GITHUB_TOKEN_ENV)
                .or_else(|| env(GITHUB_TOKEN_ENV_FALLBACK))
                .unwrap_or_default(),
        };

        let owner = as_string(get(value, "owner"), "tracker.owner")?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let project_number = as_u64(get(value, "project_number"), "tracker.project_number")?;

        let status_field = as_string(get(value, "status_field"), "tracker.status_field")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Status".to_string());
        let priority_field = as_string(get(value, "priority_field"), "tracker.priority_field")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Priority".to_string());

        let required_labels =
            as_string_list(get(value, "required_labels"), "tracker.required_labels")?;

        let active_states = {
            let v = as_string_list(get(value, "active_states"), "tracker.active_states")?;
            if v.is_empty() {
                vec!["Todo".to_string(), "In Progress".to_string()]
            } else {
                v
            }
        };
        let terminal_states = {
            let v = as_string_list(get(value, "terminal_states"), "tracker.terminal_states")?;
            if v.is_empty() {
                ["Done", "Closed", "Cancelled", "Canceled", "Duplicate"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                v
            }
        };

        Ok(Self {
            kind,
            endpoint,
            token,
            owner,
            project_number,
            status_field,
            priority_field,
            required_labels,
            active_states,
            terminal_states,
        })
    }

    /// Whether `state` (case-insensitive) is in the configured active states.
    pub fn is_active_state(&self, state: &str) -> bool {
        let s = state.trim().to_lowercase();
        self.active_states
            .iter()
            .any(|a| a.trim().to_lowercase() == s)
    }

    /// Whether `state` (case-insensitive) is in the configured terminal states.
    pub fn is_terminal_state(&self, state: &str) -> bool {
        let s = state.trim().to_lowercase();
        self.terminal_states
            .iter()
            .any(|t| t.trim().to_lowercase() == s)
    }
}

/// Polling cadence (SPEC §5.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollingConfig {
    pub interval_ms: u64,
}

impl PollingConfig {
    pub(super) fn from_value(value: &Value) -> Result<Self, ConfigError> {
        let interval_ms =
            as_u64(get(value, "interval_ms"), "polling.interval_ms")?.unwrap_or(30_000);
        Ok(Self { interval_ms })
    }
}

/// Workspace root configuration (SPEC §5.3 / §9).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    /// Effective workspace root, normalized to an absolute path.
    pub root: PathBuf,
}

impl WorkspaceConfig {
    pub(super) fn from_value(
        value: &Value,
        workflow_dir: &Path,
        env: &EnvLookup,
    ) -> Result<Self, ConfigError> {
        let raw = as_string(get(value, "root"), "workspace.root")?;
        let root = match raw.filter(|s| !s.is_empty()) {
            Some(s) => {
                let expanded = expand_path(&s, env);
                let p = PathBuf::from(expanded);
                if p.is_absolute() {
                    p
                } else {
                    // Relative paths resolve relative to the WORKFLOW.md directory.
                    workflow_dir.join(p)
                }
            }
            None => std::env::temp_dir().join("symphony_workspaces"),
        };
        // Normalize without requiring the path to exist.
        Ok(Self {
            root: normalize_absolute(&root),
        })
    }
}

/// Workspace lifecycle hooks (SPEC §5.3 / §9.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HooksConfig {
    pub after_create: Option<String>,
    pub before_run: Option<String>,
    pub after_run: Option<String>,
    pub before_remove: Option<String>,
    pub timeout_ms: u64,
}

impl HooksConfig {
    pub(super) fn from_value(value: &Value) -> Result<Self, ConfigError> {
        let hook = |name: &str| -> Result<Option<String>, ConfigError> {
            as_string(get(value, name), &format!("hooks.{name}"))
                .map(|o| o.filter(|s| !s.is_empty()))
        };
        let timeout_ms = as_u64(get(value, "timeout_ms"), "hooks.timeout_ms")?.unwrap_or(60_000);
        if timeout_ms == 0 {
            return Err(ConfigError::InvalidValue {
                field: "hooks.timeout_ms".to_string(),
                reason: "must be a positive integer".to_string(),
            });
        }
        Ok(Self {
            after_create: hook("after_create")?,
            before_run: hook("before_run")?,
            after_run: hook("after_run")?,
            before_remove: hook("before_remove")?,
            timeout_ms,
        })
    }
}

/// Agent concurrency, turn, and retry settings (SPEC §5.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub max_concurrent_agents: u32,
    pub max_turns: u32,
    pub max_retry_backoff_ms: u64,
    /// Per-state concurrency overrides, keyed by normalized (lowercased) state name.
    pub max_concurrent_agents_by_state: HashMap<String, u32>,
}

impl AgentConfig {
    pub(super) fn from_value(value: &Value) -> Result<Self, ConfigError> {
        let max_concurrent_agents = as_u64(
            get(value, "max_concurrent_agents"),
            "agent.max_concurrent_agents",
        )?
        .unwrap_or(10) as u32;

        let max_turns = as_u64(get(value, "max_turns"), "agent.max_turns")?.unwrap_or(20);
        if max_turns == 0 {
            return Err(ConfigError::InvalidValue {
                field: "agent.max_turns".to_string(),
                reason: "must be a positive integer".to_string(),
            });
        }

        let max_retry_backoff_ms = as_u64(
            get(value, "max_retry_backoff_ms"),
            "agent.max_retry_backoff_ms",
        )?
        .unwrap_or(300_000);

        // Per-state map: normalize keys to lowercase; ignore non-positive/non-numeric
        // entries (SPEC §5.3 / §17.1).
        let mut by_state = HashMap::new();
        if let Some(map) = get(value, "max_concurrent_agents_by_state").as_mapping() {
            for (k, v) in map {
                let key = match k.as_str() {
                    Some(s) => s.trim().to_lowercase(),
                    None => continue,
                };
                if key.is_empty() {
                    continue;
                }
                match v.as_u64() {
                    Some(n) if n > 0 => {
                        by_state.insert(key, n as u32);
                    }
                    _ => continue, // ignore invalid entries
                }
            }
        }

        Ok(Self {
            max_concurrent_agents,
            max_turns: max_turns as u32,
            max_retry_backoff_ms,
            max_concurrent_agents_by_state: by_state,
        })
    }

    /// Effective per-state concurrency limit, falling back to the global limit when no
    /// override is configured (SPEC §8.2).
    pub fn state_limit(&self, normalized_state: &str) -> u32 {
        self.max_concurrent_agents_by_state
            .get(normalized_state)
            .copied()
            .unwrap_or(self.max_concurrent_agents)
    }
}

/// Copilot agent (ACP) settings. Renamed from the spec's `codex` block; drives the
/// GitHub Copilot CLI via the Agent Client Protocol (SPEC §5.3, adapted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopilotConfig {
    /// Shell command launched via `bash -lc` in the workspace directory.
    pub command: String,
    /// Pass-through approval posture for the agent. `None` uses the implementation's
    /// documented high-trust default (auto-approve).
    pub approval_policy: Option<String>,
    /// Pass-through sandbox posture for the agent.
    pub sandbox: Option<String>,
    pub turn_timeout_ms: u64,
    pub read_timeout_ms: u64,
    /// Stall detection threshold. `0` disables stall detection (SPEC §8.5).
    pub stall_timeout_ms: u64,
}

impl CopilotConfig {
    pub(super) fn from_value(value: &Value) -> Result<Self, ConfigError> {
        // Command is preserved verbatim as a shell command string (no path/$VAR rewrite).
        let command = as_string(get(value, "command"), "copilot.command")?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "copilot --acp".to_string());

        Ok(Self {
            command,
            approval_policy: as_string(get(value, "approval_policy"), "copilot.approval_policy")?
                .filter(|s| !s.is_empty()),
            sandbox: as_string(get(value, "sandbox"), "copilot.sandbox")?.filter(|s| !s.is_empty()),
            turn_timeout_ms: as_u64(get(value, "turn_timeout_ms"), "copilot.turn_timeout_ms")?
                .unwrap_or(3_600_000),
            read_timeout_ms: as_u64(get(value, "read_timeout_ms"), "copilot.read_timeout_ms")?
                .unwrap_or(5_000),
            stall_timeout_ms: as_u64(get(value, "stall_timeout_ms"), "copilot.stall_timeout_ms")?
                .unwrap_or(300_000),
        })
    }
}

/// Look up a key within a YAML mapping, returning `Value::Null` when absent.
fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.get(key).unwrap_or(&Value::Null)
}

/// Lexically normalize a path to absolute form without touching the filesystem
/// (resolves `.` and `..` segments). The input is assumed already absolute.
fn normalize_absolute(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> Box<EnvLookup> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |k: &str| map.get(k).cloned())
    }

    fn yaml(s: &str) -> Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn tracker_defaults() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let v = yaml("kind: github\nowner: acme\nproject_number: 7");
        let t = TrackerConfig::from_value(&v, &env).unwrap();
        assert_eq!(t.kind.as_deref(), Some("github"));
        assert_eq!(t.endpoint, DEFAULT_GITHUB_ENDPOINT);
        assert_eq!(t.token, "tok");
        assert_eq!(t.owner.as_deref(), Some("acme"));
        assert_eq!(t.project_number, Some(7));
        assert_eq!(t.status_field, "Status");
        assert_eq!(t.active_states, vec!["Todo", "In Progress"]);
        assert!(t.terminal_states.iter().any(|s| s == "Done"));
    }

    #[test]
    fn tracker_token_var_resolution() {
        let env = env_from(&[("MYTOKEN", "abc123")]);
        let v = yaml("kind: github\ntoken: $MYTOKEN\nowner: a\nproject_number: 1");
        let t = TrackerConfig::from_value(&v, &env).unwrap();
        assert_eq!(t.token, "abc123");
    }

    #[test]
    fn per_state_map_normalizes_and_ignores_invalid() {
        let v = yaml("max_concurrent_agents_by_state:\n  In Progress: 3\n  Todo: 0\n  Bad: foo\n");
        let a = AgentConfig::from_value(&v).unwrap();
        assert_eq!(
            a.max_concurrent_agents_by_state.get("in progress"),
            Some(&3)
        );
        assert!(!a.max_concurrent_agents_by_state.contains_key("todo")); // 0 ignored
        assert!(!a.max_concurrent_agents_by_state.contains_key("bad")); // non-numeric ignored
    }

    #[test]
    fn agent_invalid_max_turns_fails() {
        let v = yaml("max_turns: 0");
        let err = AgentConfig::from_value(&v).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }));
    }

    #[test]
    fn copilot_command_default_and_preserved() {
        let def = CopilotConfig::from_value(&Value::Null).unwrap();
        assert_eq!(def.command, "copilot --acp");
        let v = yaml("command: copilot --acp --model gpt-5");
        let c = CopilotConfig::from_value(&v).unwrap();
        assert_eq!(c.command, "copilot --acp --model gpt-5");
        assert_eq!(c.turn_timeout_ms, 3_600_000);
    }

    #[test]
    fn workspace_root_relative_resolves_to_workflow_dir() {
        let env = env_from(&[]);
        let v = yaml("root: ./ws");
        let w = WorkspaceConfig::from_value(&v, Path::new("/repo/sub"), &env).unwrap();
        assert_eq!(w.root, PathBuf::from("/repo/sub/ws"));
    }

    #[test]
    fn hooks_zero_timeout_fails() {
        let v = yaml("timeout_ms: 0");
        let err = HooksConfig::from_value(&v).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }));
    }
}
