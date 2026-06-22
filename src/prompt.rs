//! Strict prompt rendering (SPEC §5.4 / §12).
//!
//! The Markdown body of `WORKFLOW.md` is the per-issue prompt template. It is rendered
//! with the `liquid` engine, which is strict by default: unknown filters fail at parse
//! time and unknown variables fail at render time, satisfying the spec's strict-mode
//! requirement.
//!
//! Template input variables (SPEC §12):
//! * `issue` — the full normalized issue object (including `labels` and `blocked_by`).
//! * `attempt` — `nil` on the first attempt, an integer on retry/continuation runs.

use crate::domain::Issue;

/// Minimal default prompt used only when the workflow prompt body is empty (SPEC §5.4,
/// adapted from Linear to GitHub).
pub const DEFAULT_PROMPT: &str = "You are working on an issue from GitHub.";

/// Errors raised while parsing or rendering a prompt template (SPEC §5.5 / §12.3).
#[derive(Debug, thiserror::Error)]
pub enum PromptError {
    /// The template could not be parsed (includes unknown-filter errors).
    #[error("template_parse_error: {0}")]
    TemplateParse(String),
    /// The template failed to render (includes unknown-variable / invalid interpolation).
    #[error("template_render_error: {0}")]
    TemplateRender(String),
}

/// Render `template` for `issue` and `attempt` using strict Liquid semantics.
///
/// If `template` is empty (after the loader has already trimmed it), the minimal
/// [`DEFAULT_PROMPT`] is used instead (SPEC §5.4). Workflow file read/parse failures are
/// configuration errors handled upstream and never reach this function.
pub fn render(template: &str, issue: &Issue, attempt: Option<u32>) -> Result<String, PromptError> {
    let source = if template.trim().is_empty() {
        DEFAULT_PROMPT
    } else {
        template
    };

    let parser = liquid::ParserBuilder::with_stdlib()
        .build()
        .map_err(|e| PromptError::TemplateParse(e.to_string()))?;

    let tmpl = parser
        .parse(source)
        .map_err(|e| PromptError::TemplateParse(e.to_string()))?;

    let issue_value =
        liquid::model::to_value(issue).map_err(|e| PromptError::TemplateRender(e.to_string()))?;

    let attempt_value = match attempt {
        Some(a) => liquid::model::Value::scalar(a as i64),
        None => liquid::model::Value::Nil,
    };

    let mut globals = liquid::Object::new();
    globals.insert("issue".into(), issue_value);
    globals.insert("attempt".into(), attempt_value);

    tmpl.render(&globals)
        .map_err(|e| PromptError::TemplateRender(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{BlockerRef, Issue};

    fn sample_issue() -> Issue {
        Issue {
            id: "node-1".to_string(),
            identifier: "acme/web#42".to_string(),
            title: "Fix the bug".to_string(),
            description: Some("Details here".to_string()),
            priority: Some(2),
            state: "In Progress".to_string(),
            branch_name: None,
            url: Some("https://github.com/acme/web/issues/42".to_string()),
            labels: vec!["bug".to_string(), "backend".to_string()],
            blocked_by: vec![BlockerRef {
                id: Some("node-9".to_string()),
                identifier: Some("acme/web#9".to_string()),
                state: Some("Todo".to_string()),
            }],
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn renders_issue_fields() {
        let out = render(
            "Title: {{ issue.title }} ({{ issue.identifier }})",
            &sample_issue(),
            None,
        )
        .unwrap();
        assert_eq!(out, "Title: Fix the bug (acme/web#42)");
    }

    #[test]
    fn renders_labels_and_blockers_iteration() {
        let tmpl = "Labels:{% for l in issue.labels %} {{ l }}{% endfor %} \
                    Blockers:{% for b in issue.blocked_by %} {{ b.identifier }}{% endfor %}";
        let out = render(tmpl, &sample_issue(), None).unwrap();
        assert_eq!(out, "Labels: bug backend Blockers: acme/web#9");
    }

    #[test]
    fn renders_attempt_when_present_and_absent() {
        let tmpl = "{% if attempt %}retry {{ attempt }}{% else %}first{% endif %}";
        assert_eq!(render(tmpl, &sample_issue(), Some(3)).unwrap(), "retry 3");
        assert_eq!(render(tmpl, &sample_issue(), None).unwrap(), "first");
    }

    #[test]
    fn unknown_variable_fails_render() {
        let err = render("{{ nope }}", &sample_issue(), None).unwrap_err();
        assert!(matches!(err, PromptError::TemplateRender(_)));
    }

    #[test]
    fn unknown_filter_fails_parse() {
        let err = render("{{ issue.title | bogus }}", &sample_issue(), None).unwrap_err();
        assert!(matches!(err, PromptError::TemplateParse(_)));
    }

    #[test]
    fn empty_template_uses_default_prompt() {
        assert_eq!(render("", &sample_issue(), None).unwrap(), DEFAULT_PROMPT);
        assert_eq!(
            render("   \n  ", &sample_issue(), None).unwrap(),
            DEFAULT_PROMPT
        );
    }
}
