//! Workspace lifecycle management for per-issue agent runs (SPEC §9).
//!
//! Workspaces are deterministic directories under the configured workspace root. The
//! manager creates, validates, hooks, and removes those directories while enforcing the
//! workspace current-directory safety invariant from SPEC §15.2.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time;
use tracing::{debug, warn};

use crate::config::{HooksConfig, WorkspaceConfig};

/// Creates, validates, hooks, and removes per-issue workspaces (SPEC §9.2).
#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    workspace: WorkspaceConfig,
    hooks: HooksConfig,
}

/// A per-issue workspace prepared for an agent attempt (SPEC §9.2 / §15.2).
#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: PathBuf,
    pub workspace_key: String,
    pub created_now: bool,
}

/// Errors raised by workspace lifecycle operations (SPEC §9 / §15.2).
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    /// A workspace directory could not be created.
    #[error("workspace_create_failed: cannot create workspace '{path}': {source}")]
    CreateFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The computed workspace path exists but is not a directory.
    #[error("workspace_not_a_directory: workspace path '{path}' exists but is not a directory")]
    NotADirectory { path: PathBuf },

    /// Filesystem metadata could not be read.
    #[error("workspace_metadata_failed: cannot inspect workspace path '{path}': {source}")]
    MetadataFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A fatal hook exited unsuccessfully.
    #[error(
        "workspace_hook_failed: hook '{hook}' failed in '{cwd}' with status {status}; stdout={stdout:?}; stderr={stderr:?}"
    )]
    HookFailed {
        hook: &'static str,
        cwd: PathBuf,
        status: String,
        stdout: String,
        stderr: String,
    },

    /// A fatal hook exceeded its timeout.
    #[error("workspace_hook_timeout: hook '{hook}' timed out after {timeout_ms}ms in '{cwd}'")]
    HookTimeout {
        hook: &'static str,
        cwd: PathBuf,
        timeout_ms: u64,
    },

    /// A hook process could not be spawned.
    #[error("workspace_hook_spawn_failed: cannot start hook '{hook}' in '{cwd}': {source}")]
    HookSpawnFailed {
        hook: &'static str,
        cwd: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The workspace current directory would be outside the configured root.
    #[error(
        "invalid_workspace_cwd: workspace path '{workspace_path}' must be under workspace root '{root}'"
    )]
    OutsideRoot {
        workspace_path: PathBuf,
        root: PathBuf,
    },

    /// A workspace directory could not be removed.
    #[error("workspace_remove_failed: cannot remove workspace '{path}': {source}")]
    RemoveFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl WorkspaceManager {
    /// Build a manager from typed workspace and hook configuration (SPEC §9.1).
    pub fn new(workspace: WorkspaceConfig, hooks: HooksConfig) -> Self {
        Self { workspace, hooks }
    }

    /// Convert an issue identifier into a filesystem-safe workspace key (SPEC §9.2).
    pub fn sanitize_key(identifier: &str) -> String {
        identifier
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    /// Return the deterministic path for an issue identifier (SPEC §9.2).
    pub fn workspace_path(&self, identifier: &str) -> PathBuf {
        self.workspace.root.join(Self::sanitize_key(identifier))
    }

    /// Create-or-reuse a workspace, run `after_create` on new directories, then validate
    /// the path for agent launch (SPEC §9.2 / §15.2).
    pub async fn create_for_issue(&self, identifier: &str) -> Result<Workspace, WorkspaceError> {
        let workspace_key = Self::sanitize_key(identifier);
        let path = self.workspace.root.join(&workspace_key);

        tokio::fs::create_dir_all(&self.workspace.root)
            .await
            .map_err(|source| WorkspaceError::CreateFailed {
                path: self.workspace.root.clone(),
                source,
            })?;

        let created_now = match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => false,
            Ok(_) => return Err(WorkspaceError::NotADirectory { path }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::create_dir(&path).await.map_err(|source| {
                    WorkspaceError::CreateFailed {
                        path: path.clone(),
                        source,
                    }
                })?;
                true
            }
            Err(source) => {
                return Err(WorkspaceError::MetadataFailed {
                    path: path.clone(),
                    source,
                })
            }
        };

        if created_now {
            if let Err(err) = self
                .run_hook("after_create", self.hooks.after_create.as_deref(), &path)
                .await
            {
                let _ = tokio::fs::remove_dir_all(&path).await;
                return Err(err);
            }
        }

        validate_under_root(&path, &self.workspace.root)?;

        Ok(Workspace {
            path,
            workspace_key,
            created_now,
        })
    }

    /// Run the fatal `before_run` hook for an agent attempt (SPEC §9.4).
    pub async fn run_before_run(&self, ws: &Workspace) -> Result<(), WorkspaceError> {
        self.run_hook("before_run", self.hooks.before_run.as_deref(), &ws.path)
            .await
    }

    /// Run the best-effort `after_run` hook for an agent attempt (SPEC §9.4).
    pub async fn run_after_run(&self, ws: &Workspace) {
        if let Err(err) = self
            .run_hook("after_run", self.hooks.after_run.as_deref(), &ws.path)
            .await
        {
            warn!(error = %err, hook = "after_run", cwd = %ws.path.display(), "workspace hook ignored");
        }
    }

    /// Run the best-effort `before_remove` hook, then remove the workspace tree (SPEC §9.5).
    pub async fn remove_for_issue(&self, identifier: &str) -> Result<(), WorkspaceError> {
        let path = self.workspace_path(identifier);

        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => {
                if let Err(err) = self
                    .run_hook("before_remove", self.hooks.before_remove.as_deref(), &path)
                    .await
                {
                    warn!(error = %err, hook = "before_remove", cwd = %path.display(), "workspace hook ignored");
                }

                tokio::fs::remove_dir_all(&path).await.map_err(|source| {
                    WorkspaceError::RemoveFailed {
                        path: path.clone(),
                        source,
                    }
                })
            }
            Ok(_) => Err(WorkspaceError::NotADirectory { path }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(WorkspaceError::MetadataFailed { path, source }),
        }
    }

    async fn run_hook(
        &self,
        hook: &'static str,
        script: Option<&str>,
        cwd: &Path,
    ) -> Result<(), WorkspaceError> {
        let Some(script) = script else {
            return Ok(());
        };

        debug!(hook, cwd = %cwd.display(), "starting workspace hook");

        let mut command = Command::new("bash");
        command
            .arg("-lc")
            .arg(script)
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = command
            .spawn()
            .map_err(|source| WorkspaceError::HookSpawnFailed {
                hook,
                cwd: cwd.to_path_buf(),
                source,
            })?;

        let timeout_ms = self.hooks.timeout_ms;
        match time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
            Ok(Ok(output)) if output.status.success() => Ok(()),
            Ok(Ok(output)) => {
                let stdout = truncate_log(&String::from_utf8_lossy(&output.stdout));
                let stderr = truncate_log(&String::from_utf8_lossy(&output.stderr));
                let status = output.status.to_string();
                warn!(
                    hook,
                    cwd = %cwd.display(),
                    %status,
                    stdout = %stdout,
                    stderr = %stderr,
                    "workspace hook failed"
                );
                Err(WorkspaceError::HookFailed {
                    hook,
                    cwd: cwd.to_path_buf(),
                    status,
                    stdout,
                    stderr,
                })
            }
            Ok(Err(source)) => Err(WorkspaceError::HookSpawnFailed {
                hook,
                cwd: cwd.to_path_buf(),
                source,
            }),
            Err(_) => {
                warn!(
                    hook,
                    cwd = %cwd.display(),
                    timeout_ms,
                    "workspace hook timed out"
                );
                Err(WorkspaceError::HookTimeout {
                    hook,
                    cwd: cwd.to_path_buf(),
                    timeout_ms,
                })
            }
        }
    }
}

/// Validate that an agent workspace cwd is component-wise under the configured root
/// (SPEC §15.2).
pub fn validate_under_root(workspace_path: &Path, root: &Path) -> Result<(), WorkspaceError> {
    let workspace_path = normalize_absolute(workspace_path);
    let root = normalize_absolute(root);

    if workspace_path.starts_with(&root) {
        Ok(())
    } else {
        Err(WorkspaceError::OutsideRoot {
            workspace_path,
            root,
        })
    }
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };

    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn truncate_log(s: &str) -> String {
    const MAX_CHARS: usize = 2_000;
    let mut out: String = s.chars().take(MAX_CHARS).collect();
    if s.chars().count() > MAX_CHARS {
        out.push_str("…<truncated>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn hooks() -> HooksConfig {
        HooksConfig {
            after_create: None,
            before_run: None,
            after_run: None,
            before_remove: None,
            timeout_ms: 5_000,
        }
    }

    fn manager(root: PathBuf, hooks: HooksConfig) -> WorkspaceManager {
        WorkspaceManager::new(WorkspaceConfig { root }, hooks)
    }

    #[test]
    fn sanitizes_and_builds_deterministic_workspace_path() {
        let temp = TempDir::new().unwrap();
        let manager = manager(temp.path().to_path_buf(), hooks());

        assert_eq!(WorkspaceManager::sanitize_key("ABC-123"), "ABC-123");
        assert_eq!(WorkspaceManager::sanitize_key("weird/key:1"), "weird_key_1");
        assert_eq!(
            manager.workspace_path("weird/key:1"),
            temp.path().join("weird_key_1")
        );
        assert_eq!(
            manager.workspace_path("weird/key:1"),
            manager.workspace_path("weird/key:1")
        );
    }

    #[tokio::test]
    async fn create_for_issue_creates_missing_dir_and_reuses_existing_dir() {
        let temp = TempDir::new().unwrap();
        let manager = manager(temp.path().to_path_buf(), hooks());

        let first = manager.create_for_issue("ABC-123").await.unwrap();
        assert!(first.created_now);
        assert!(first.path.is_dir());
        assert_eq!(first.workspace_key, "ABC-123");

        let second = manager.create_for_issue("ABC-123").await.unwrap();
        assert!(!second.created_now);
        assert_eq!(first.path, second.path);
    }

    #[tokio::test]
    async fn after_create_runs_only_for_new_workspace() {
        let temp = TempDir::new().unwrap();
        let mut hooks = hooks();
        hooks.after_create = Some("printf x >> after_create_marker".to_string());
        let manager = manager(temp.path().to_path_buf(), hooks);

        let ws = manager.create_for_issue("ABC-123").await.unwrap();
        assert_eq!(
            tokio::fs::read_to_string(ws.path.join("after_create_marker"))
                .await
                .unwrap(),
            "x"
        );

        let ws = manager.create_for_issue("ABC-123").await.unwrap();
        assert!(!ws.created_now);
        assert_eq!(
            tokio::fs::read_to_string(ws.path.join("after_create_marker"))
                .await
                .unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn failing_after_create_aborts_creation() {
        let temp = TempDir::new().unwrap();
        let mut hooks = hooks();
        hooks.after_create = Some("exit 1".to_string());
        let manager = manager(temp.path().to_path_buf(), hooks);

        let err = manager.create_for_issue("ABC-123").await.unwrap_err();
        assert!(matches!(
            err,
            WorkspaceError::HookFailed {
                hook: "after_create",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn before_run_failure_aborts_and_after_run_failure_is_swallowed() {
        let temp = TempDir::new().unwrap();
        let base_manager = manager(temp.path().to_path_buf(), hooks());
        let ws = base_manager.create_for_issue("ABC-123").await.unwrap();

        let mut failing_before = hooks();
        failing_before.before_run = Some("exit 1".to_string());
        let before_manager = manager(temp.path().to_path_buf(), failing_before);
        let err = before_manager.run_before_run(&ws).await.unwrap_err();
        assert!(matches!(
            err,
            WorkspaceError::HookFailed {
                hook: "before_run",
                ..
            }
        ));

        let mut failing_after = hooks();
        failing_after.after_run = Some("exit 1".to_string());
        let after_manager = manager(temp.path().to_path_buf(), failing_after);
        after_manager.run_after_run(&ws).await;
    }

    #[test]
    fn validate_under_root_accepts_in_root_and_rejects_escape() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        let in_root = root.join("ABC-123");
        let escape = root.join("../escape");

        assert!(validate_under_root(&in_root, &root).is_ok());
        let err = validate_under_root(&escape, &root).unwrap_err();
        assert!(matches!(err, WorkspaceError::OutsideRoot { .. }));
        assert!(err.to_string().contains("invalid_workspace_cwd"));
    }

    #[tokio::test]
    async fn before_remove_runs_best_effort_then_removes_workspace() {
        let temp = TempDir::new().unwrap();
        let mut hooks = hooks();
        hooks.before_remove = Some("touch remove_marker; exit 1".to_string());
        let manager = manager(temp.path().to_path_buf(), hooks);

        let ws = manager.create_for_issue("ABC-123").await.unwrap();
        manager.remove_for_issue("ABC-123").await.unwrap();

        assert!(!ws.path.exists());
    }

    #[tokio::test]
    async fn existing_non_directory_workspace_path_fails_safely() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("ABC-123");
        tokio::fs::write(&path, "not a dir").await.unwrap();
        let manager = manager(temp.path().to_path_buf(), hooks());

        let err = manager.create_for_issue("ABC-123").await.unwrap_err();
        assert!(matches!(err, WorkspaceError::NotADirectory { .. }));
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "not a dir");
    }
}
