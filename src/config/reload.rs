//! Dynamic `WORKFLOW.md` reload support (SPEC §6.2).
//!
//! Watches the workflow file and, on change, re-reads and re-parses it into a fresh
//! [`ServiceConfig`]. Reload *results* are delivered to the orchestrator, which is
//! responsible for keeping the last-known-good configuration when a reload fails
//! (SPEC §6.2: invalid reloads MUST NOT crash the service).

use std::path::{Path, PathBuf};

use notify::{Event, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use super::resolve::std_env;
use super::ServiceConfig;
use crate::domain::WorkflowDefinition;

/// The outcome of a reload attempt delivered to the orchestrator.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ConfigUpdate {
    /// A successful reload produced a fresh workflow + typed config.
    Reloaded {
        workflow: WorkflowDefinition,
        config: ServiceConfig,
    },
    /// A reload attempt failed; the message is operator-visible. The caller keeps its
    /// last-known-good configuration.
    Failed(String),
}

/// Holds the live filesystem watcher. Dropping this stops watching.
pub struct ConfigWatcher {
    _watcher: notify::RecommendedWatcher,
}

/// Load and build config for `path` once (the same logic applied on each reload).
pub fn reload_once(path: &Path) -> ConfigUpdate {
    let workflow = match crate::workflow::load(path) {
        Ok(w) => w,
        Err(e) => return ConfigUpdate::Failed(e.to_string()),
    };
    let workflow_dir = path.parent().unwrap_or_else(|| Path::new("."));
    match ServiceConfig::from_workflow_with_env(&workflow, workflow_dir, &std_env) {
        Ok(config) => ConfigUpdate::Reloaded { workflow, config },
        Err(e) => ConfigUpdate::Failed(e.to_string()),
    }
}

/// Begin watching `path` for changes. Returns the watcher handle (which must be kept
/// alive) and a receiver of [`ConfigUpdate`]s emitted on each detected change.
///
/// The watcher detects modify/create/remove events on the workflow file and triggers a
/// reload. Reload work happens on a background task so the notify callback stays cheap.
pub fn watch(path: &Path) -> notify::Result<(ConfigWatcher, mpsc::Receiver<ConfigUpdate>)> {
    let path = path.to_path_buf();
    let (ping_tx, mut ping_rx) = mpsc::unbounded_channel::<()>();
    let (update_tx, update_rx) = mpsc::channel::<ConfigUpdate>(8);

    let watch_path = path.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            if is_relevant(&event, &watch_path) {
                // Best-effort ping; ignore send errors if the receiver is gone.
                let _ = ping_tx.send(());
            }
        }
    })?;

    // Watch the containing directory so editor "replace" saves (which recreate the file)
    // are still observed.
    let watch_dir = path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;

    let reload_path = path.clone();
    tokio::spawn(async move {
        while ping_rx.recv().await.is_some() {
            // Coalesce bursts of events: drain anything already queued.
            while ping_rx.try_recv().is_ok() {}
            let update = reload_once(&reload_path);
            if update_tx.send(update).await.is_err() {
                break;
            }
        }
    });

    Ok((ConfigWatcher { _watcher: watcher }, update_rx))
}

/// Whether a filesystem event concerns the watched workflow file.
fn is_relevant(event: &Event, path: &Path) -> bool {
    use notify::EventKind;
    if !matches!(
        event.kind,
        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any
    ) {
        return false;
    }
    event.paths.iter().any(|p| p == path)
        || event
            .paths
            .iter()
            .any(|p| p.file_name() == path.file_name())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reload_once_success() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(
            f,
            "---\ntracker:\n  kind: github\n  owner: a\n  project_number: 1\n  token: t\n---\nbody"
        )
        .unwrap();
        let update = reload_once(f.path());
        match update {
            ConfigUpdate::Reloaded { config, workflow } => {
                assert_eq!(workflow.prompt_template, "body");
                assert_eq!(config.tracker.owner.as_deref(), Some("a"));
            }
            ConfigUpdate::Failed(e) => panic!("unexpected failure: {e}"),
        }
    }

    #[test]
    fn reload_once_missing_file_fails() {
        let update = reload_once(Path::new("/nonexistent/WORKFLOW.md"));
        assert!(matches!(update, ConfigUpdate::Failed(_)));
    }

    #[tokio::test]
    async fn watcher_detects_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WORKFLOW.md");
        std::fs::write(
            &path,
            "---\ntracker:\n  kind: github\n  owner: a\n  project_number: 1\n  token: t\n  active_states: [Todo]\n---\nbody",
        )
        .unwrap();

        let (_watcher, mut rx) = watch(&path).expect("start watcher");

        // Modify the file; the watcher should emit a reload result.
        std::fs::write(
            &path,
            "---\ntracker:\n  kind: github\n  owner: a\n  project_number: 1\n  token: t\n  active_states: [Todo, Doing]\n---\nbody2",
        )
        .unwrap();

        let update = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("watcher emitted an update within timeout")
            .expect("channel open");

        match update {
            ConfigUpdate::Reloaded { workflow, config } => {
                assert_eq!(workflow.prompt_template, "body2");
                assert!(config.tracker.active_states.iter().any(|s| s == "Doing"));
            }
            ConfigUpdate::Failed(e) => panic!("unexpected reload failure: {e}"),
        }
    }
}
