//! Parsed `WORKFLOW.md` payload (SPEC §4.1.2 / §5.2).

use serde::{Deserialize, Serialize};

/// Parsed `WORKFLOW.md`: YAML front-matter root object plus the trimmed Markdown body
/// used as the per-issue prompt template (SPEC §5.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    /// Front-matter root object (not nested under a `config` key). Empty map when no
    /// front matter is present.
    pub config: serde_yaml::Value,
    /// Trimmed Markdown body after the front matter.
    pub prompt_template: String,
}

impl WorkflowDefinition {
    pub fn new(config: serde_yaml::Value, prompt_template: String) -> Self {
        Self {
            config,
            prompt_template,
        }
    }

    /// An empty-mapping config value, used when front matter is absent.
    pub fn empty_config() -> serde_yaml::Value {
        serde_yaml::Value::Mapping(serde_yaml::Mapping::new())
    }
}
