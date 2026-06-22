//! Workflow loader (SPEC §5): discover `WORKFLOW.md`, split YAML front matter from the
//! Markdown prompt body, and return a [`WorkflowDefinition`].

use std::path::{Path, PathBuf};

use crate::domain::WorkflowDefinition;

/// Default workflow filename resolved relative to the process working directory when no
/// explicit path is supplied (SPEC §5.1).
pub const DEFAULT_WORKFLOW_FILENAME: &str = "WORKFLOW.md";

/// Errors raised while loading and parsing `WORKFLOW.md` (SPEC §5.5).
#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    /// The workflow file could not be read.
    #[error("missing_workflow_file: cannot read workflow file '{path}': {source}")]
    MissingWorkflowFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The YAML front matter failed to parse.
    #[error("workflow_parse_error: invalid YAML front matter in '{path}': {source}")]
    WorkflowParseError {
        path: PathBuf,
        #[source]
        source: serde_yaml::Error,
    },
    /// The YAML front matter parsed but did not decode to a map/object.
    #[error("workflow_front_matter_not_a_map: front matter in '{path}' must be a mapping")]
    WorkflowFrontMatterNotAMap { path: PathBuf },
}

/// Resolve the workflow file path using the precedence in SPEC §5.1: an explicit
/// runtime path takes priority, otherwise `WORKFLOW.md` in the current working directory.
pub fn resolve_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(DEFAULT_WORKFLOW_FILENAME),
    }
}

/// Load and parse a `WORKFLOW.md` file from disk.
pub fn load(path: &Path) -> Result<WorkflowDefinition, WorkflowError> {
    let contents =
        std::fs::read_to_string(path).map_err(|source| WorkflowError::MissingWorkflowFile {
            path: path.to_path_buf(),
            source,
        })?;
    parse(&contents, path)
}

/// Parse raw `WORKFLOW.md` contents into a [`WorkflowDefinition`] (SPEC §5.2).
///
/// Parsing rules:
/// * If the file starts with `---`, lines until the next `---` are YAML front matter.
/// * Remaining lines become the prompt body (trimmed).
/// * If front matter is absent, the entire file is the body with an empty config map.
/// * YAML front matter MUST decode to a mapping; non-map YAML is an error.
pub fn parse(contents: &str, path: &Path) -> Result<WorkflowDefinition, WorkflowError> {
    if let Some((front_matter, body)) = split_front_matter(contents) {
        let value: serde_yaml::Value = serde_yaml::from_str(front_matter).map_err(|source| {
            WorkflowError::WorkflowParseError {
                path: path.to_path_buf(),
                source,
            }
        })?;

        // An empty front-matter block decodes to YAML null; treat it as an empty map.
        let config = match value {
            serde_yaml::Value::Null => WorkflowDefinition::empty_config(),
            serde_yaml::Value::Mapping(_) => value,
            _ => {
                return Err(WorkflowError::WorkflowFrontMatterNotAMap {
                    path: path.to_path_buf(),
                })
            }
        };

        Ok(WorkflowDefinition::new(config, body.trim().to_string()))
    } else {
        Ok(WorkflowDefinition::new(
            WorkflowDefinition::empty_config(),
            contents.trim().to_string(),
        ))
    }
}

/// Split leading YAML front matter delimited by `---` fences from the remaining body.
///
/// Returns `Some((front_matter, body))` when the content begins with a `---` fence and a
/// closing `---` fence is found; otherwise `None` (the whole file is the body).
fn split_front_matter(contents: &str) -> Option<(&str, &str)> {
    // The opening fence must be the very first line of the file.
    let rest = contents.strip_prefix("---\n").or_else(|| {
        contents
            .strip_prefix("---\r\n")
            .or_else(|| if contents == "---" { Some("") } else { None })
    })?;

    // Find the closing fence: a line consisting solely of `---`.
    let mut search_start = 0;
    let bytes = rest.as_bytes();
    loop {
        // Identify the next line boundary.
        let line_end = rest[search_start..]
            .find('\n')
            .map(|i| search_start + i)
            .unwrap_or(rest.len());
        let line = rest[search_start..line_end].trim_end_matches('\r');

        if line == "---" {
            let front_matter = &rest[..search_start];
            let body_start = if line_end < rest.len() {
                line_end + 1
            } else {
                rest.len()
            };
            return Some((front_matter, &rest[body_start..]));
        }

        if line_end >= bytes.len() {
            // No closing fence found.
            return None;
        }
        search_start = line_end + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> PathBuf {
        PathBuf::from("WORKFLOW.md")
    }

    #[test]
    fn resolves_explicit_path() {
        let explicit = PathBuf::from("/tmp/custom.md");
        assert_eq!(resolve_path(Some(&explicit)), explicit);
    }

    #[test]
    fn resolves_default_path() {
        assert_eq!(resolve_path(None), PathBuf::from("WORKFLOW.md"));
    }

    #[test]
    fn parses_front_matter_and_body() {
        let src = "---\ntracker:\n  kind: github\n---\nDo the work.\n";
        let wf = parse(src, &p()).unwrap();
        assert_eq!(wf.prompt_template, "Do the work.");
        let tracker = wf.config.get("tracker").unwrap();
        assert_eq!(tracker.get("kind").unwrap().as_str(), Some("github"));
    }

    #[test]
    fn absent_front_matter_uses_whole_body_and_empty_config() {
        let src = "Just a prompt body.\n";
        let wf = parse(src, &p()).unwrap();
        assert_eq!(wf.prompt_template, "Just a prompt body.");
        assert!(wf.config.as_mapping().unwrap().is_empty());
    }

    #[test]
    fn empty_front_matter_is_empty_map() {
        let src = "---\n---\nBody";
        let wf = parse(src, &p()).unwrap();
        assert_eq!(wf.prompt_template, "Body");
        assert!(wf.config.as_mapping().unwrap().is_empty());
    }

    #[test]
    fn non_map_front_matter_is_error() {
        let src = "---\n- a\n- b\n---\nBody";
        let err = parse(src, &p()).unwrap_err();
        assert!(matches!(
            err,
            WorkflowError::WorkflowFrontMatterNotAMap { .. }
        ));
    }

    #[test]
    fn invalid_yaml_front_matter_is_parse_error() {
        let src = "---\n: : :\nbad\n---\nBody";
        let err = parse(src, &p()).unwrap_err();
        assert!(matches!(err, WorkflowError::WorkflowParseError { .. }));
    }

    #[test]
    fn body_is_trimmed() {
        let src = "---\ntracker:\n  kind: github\n---\n\n\n  Trim me  \n\n";
        let wf = parse(src, &p()).unwrap();
        assert_eq!(wf.prompt_template, "Trim me");
    }

    #[test]
    fn missing_file_is_error() {
        let err = load(Path::new("/nonexistent/WORKFLOW.md")).unwrap_err();
        assert!(matches!(err, WorkflowError::MissingWorkflowFile { .. }));
    }
}
