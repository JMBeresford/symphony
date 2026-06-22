//! Reconciliation decision logic (SPEC §8.5). Pure and unit-tested (SPEC §17.4).

use crate::config::ServiceConfig;

/// What reconciliation should do with a running issue given its freshly-refreshed
/// tracker state (SPEC §8.5 Part B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Tracker state is terminal: terminate the worker and clean the workspace.
    TerminateAndClean,
    /// Tracker state is still active: update the in-memory issue snapshot.
    UpdateSnapshot,
    /// Tracker state is neither active nor terminal: terminate without workspace cleanup.
    TerminateNoClean,
}

/// Classify the reconciliation action for a refreshed tracker state.
pub fn classify(state: &str, config: &ServiceConfig) -> ReconcileAction {
    if config.tracker.is_terminal_state(state) {
        ReconcileAction::TerminateAndClean
    } else if config.tracker.is_active_state(state) {
        ReconcileAction::UpdateSnapshot
    } else {
        ReconcileAction::TerminateNoClean
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ServiceConfig {
        let env = |k: &str| if k == "GITHUB_TOKEN" { Some("t".into()) } else { None };
        let v: serde_yaml::Value =
            serde_yaml::from_str("tracker:\n  kind: github\n  owner: a\n  project_number: 1").unwrap();
        let wf = crate::domain::WorkflowDefinition::new(v, String::new());
        ServiceConfig::from_workflow_with_env(&wf, std::path::Path::new("/r"), &env).unwrap()
    }

    #[test]
    fn terminal_state_terminates_and_cleans() {
        assert_eq!(classify("Done", &cfg()), ReconcileAction::TerminateAndClean);
        assert_eq!(classify("cancelled", &cfg()), ReconcileAction::TerminateAndClean);
    }

    #[test]
    fn active_state_updates_snapshot() {
        assert_eq!(classify("In Progress", &cfg()), ReconcileAction::UpdateSnapshot);
        assert_eq!(classify("todo", &cfg()), ReconcileAction::UpdateSnapshot);
    }

    #[test]
    fn other_state_terminates_without_clean() {
        assert_eq!(classify("Backlog", &cfg()), ReconcileAction::TerminateNoClean);
    }
}
