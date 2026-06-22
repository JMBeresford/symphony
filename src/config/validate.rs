//! Dispatch preflight validation (SPEC §6.3).

use super::{ConfigError, ServiceConfig};

/// Validate the configuration needed to poll and launch workers (SPEC §6.3).
///
/// This is a scheduler preflight, not a full audit. It checks:
/// * `tracker.kind` is present and supported (`github`).
/// * `tracker.token` is present after `$VAR` resolution.
/// * `tracker.owner` and `tracker.project_number` are present (the `project_slug`
///   analog) when `tracker.kind == github`.
/// * `copilot.command` is present and non-empty.
pub fn validate_for_dispatch(config: &ServiceConfig) -> Result<(), ConfigError> {
    let kind = config
        .tracker
        .kind
        .as_deref()
        .ok_or(ConfigError::MissingTrackerKind)?;

    if kind != "github" {
        return Err(ConfigError::UnsupportedTrackerKind(kind.to_string()));
    }

    if config.tracker.token.is_empty() {
        return Err(ConfigError::MissingTrackerToken);
    }

    if config.tracker.owner.as_deref().unwrap_or("").is_empty() {
        return Err(ConfigError::MissingTrackerOwner);
    }

    if config.tracker.project_number.is_none() {
        return Err(ConfigError::MissingTrackerProjectNumber);
    }

    if config.copilot.command.trim().is_empty() {
        return Err(ConfigError::MissingAgentCommand);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EnvLookup;
    use crate::domain::WorkflowDefinition;
    use std::collections::HashMap;
    use std::path::Path;

    fn env_from(pairs: &[(&str, &str)]) -> Box<EnvLookup> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |k: &str| map.get(k).cloned())
    }

    fn config_from(yaml: &str, env: &EnvLookup) -> ServiceConfig {
        let cfg: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let wf = WorkflowDefinition::new(cfg, String::new());
        ServiceConfig::from_workflow_with_env(&wf, Path::new("/repo"), env).unwrap()
    }

    #[test]
    fn valid_config_passes() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let cfg = config_from(
            "tracker:\n  kind: github\n  owner: acme\n  project_number: 7",
            &env,
        );
        assert!(cfg.validate_for_dispatch().is_ok());
    }

    #[test]
    fn missing_kind_fails() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let cfg = config_from("tracker:\n  owner: acme\n  project_number: 7", &env);
        assert_eq!(
            cfg.validate_for_dispatch(),
            Err(ConfigError::MissingTrackerKind)
        );
    }

    #[test]
    fn unsupported_kind_fails() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let cfg = config_from(
            "tracker:\n  kind: linear\n  owner: a\n  project_number: 7",
            &env,
        );
        assert!(matches!(
            cfg.validate_for_dispatch(),
            Err(ConfigError::UnsupportedTrackerKind(_))
        ));
    }

    #[test]
    fn missing_token_fails() {
        let env = env_from(&[]); // no GITHUB_TOKEN
        let cfg = config_from(
            "tracker:\n  kind: github\n  owner: a\n  project_number: 7",
            &env,
        );
        assert_eq!(
            cfg.validate_for_dispatch(),
            Err(ConfigError::MissingTrackerToken)
        );
    }

    #[test]
    fn missing_owner_fails() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let cfg = config_from("tracker:\n  kind: github\n  project_number: 7", &env);
        assert_eq!(
            cfg.validate_for_dispatch(),
            Err(ConfigError::MissingTrackerOwner)
        );
    }

    #[test]
    fn missing_project_number_fails() {
        let env = env_from(&[("GITHUB_TOKEN", "tok")]);
        let cfg = config_from("tracker:\n  kind: github\n  owner: acme", &env);
        assert_eq!(
            cfg.validate_for_dispatch(),
            Err(ConfigError::MissingTrackerProjectNumber)
        );
    }
}
