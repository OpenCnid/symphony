//! Prompt construction (SPEC.md sections 5.4 and 12).
//!
//! Templates are rendered with Liquid semantics in strict mode: unknown variables, unknown object
//! members and unknown filters all fail rendering instead of silently producing an empty string.

use liquid::model::{KString, Object as LiquidObject, Value as LiquidValue};
use serde_json::Value as Json;

use crate::error::WorkflowError;
use crate::model::Issue;

/// Continuation guidance sent on turns after the first inside one worker session.
///
/// SPEC.md section 7.1 requires continuation turns to avoid resending the original task prompt,
/// which is already present in the live thread's history.
pub const CONTINUATION_PROMPT: &str = concat!(
    "Continue working on the same issue in this workspace. The original task prompt is already in ",
    "this thread's history -- do not restate it. Review what you have completed so far, then take ",
    "the next concrete step. If the work is finished, say so explicitly and stop."
);

/// Render the per-issue prompt template.
///
/// `attempt` is `None` on the first run and `Some(n >= 1)` on retries and continuations. It is
/// always bound (as nil when absent) so strict mode does not reject a template that references it.
pub fn render_prompt(
    template: &str,
    issue: &Issue,
    attempt: Option<u32>,
) -> Result<String, WorkflowError> {
    let parser = liquid::ParserBuilder::with_stdlib().build().map_err(|e| {
        WorkflowError::TemplateParseError {
            message: format!("could not build template parser: {e}"),
        }
    })?;

    let compiled = parser
        .parse(template)
        .map_err(|e| WorkflowError::TemplateParseError {
            message: e.to_string(),
        })?;

    let globals = template_globals(issue, attempt)?;

    compiled
        .render(&globals)
        .map_err(|e| WorkflowError::TemplateRenderError {
            message: e.to_string(),
        })
}

/// Build the template input object described in SPEC.md section 5.4.
fn template_globals(issue: &Issue, attempt: Option<u32>) -> Result<LiquidObject, WorkflowError> {
    let issue_json =
        serde_json::to_value(issue).map_err(|e| WorkflowError::TemplateRenderError {
            message: format!("issue could not be prepared for rendering: {e}"),
        })?;

    let mut globals = LiquidObject::new();
    globals.insert(KString::from_static("issue"), json_to_liquid(&issue_json));
    globals.insert(
        KString::from_static("attempt"),
        match attempt {
            Some(n) => LiquidValue::scalar(n as i64),
            None => LiquidValue::Nil,
        },
    );
    Ok(globals)
}

/// Convert JSON into Liquid values, preserving nested arrays and maps so templates can iterate.
fn json_to_liquid(value: &Json) -> LiquidValue {
    match value {
        Json::Null => LiquidValue::Nil,
        Json::Bool(b) => LiquidValue::scalar(*b),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                LiquidValue::scalar(i)
            } else if let Some(f) = n.as_f64() {
                LiquidValue::scalar(f)
            } else {
                LiquidValue::Nil
            }
        }
        Json::String(s) => LiquidValue::scalar(s.to_owned()),
        Json::Array(items) => LiquidValue::Array(items.iter().map(json_to_liquid).collect()),
        Json::Object(map) => {
            let mut object = LiquidObject::new();
            for (key, item) in map {
                object.insert(KString::from_string(key.clone()), json_to_liquid(item));
            }
            LiquidValue::Object(object)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::normalize_labels;

    fn issue() -> Issue {
        Issue {
            id: "abc123".into(),
            native_ref: Some(serde_json::json!({"ticket_id": "T-9"})),
            identifier: "MT-649".into(),
            title: "Fix the flaky test".into(),
            description: Some("It fails on CI.".into()),
            priority: Some(2),
            state: "In Progress".into(),
            branch_name: Some("mt-649-fix".into()),
            url: Some("https://tracker.example/MT-649".into()),
            assignee_id: Some("u1".into()),
            labels: normalize_labels(vec!["Ready", "auto"]),
            blocked_by: vec![],
            dispatchable: true,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn renders_issue_fields_and_attempt() {
        let out = render_prompt(
            "{{ issue.identifier }}: {{ issue.title }} (attempt {{ attempt }})",
            &issue(),
            Some(3),
        )
        .unwrap();
        assert_eq!(out, "MT-649: Fix the flaky test (attempt 3)");
    }

    #[test]
    fn first_attempt_binds_nil_rather_than_failing() {
        let out = render_prompt("[{{ attempt }}]", &issue(), None).unwrap();
        assert_eq!(out, "[]");
        let out = render_prompt(
            "{% if attempt %}retry{% else %}first{% endif %}",
            &issue(),
            None,
        )
        .unwrap();
        assert_eq!(out, "first");
    }

    #[test]
    fn iterates_nested_collections_and_native_ref() {
        let out = render_prompt(
            "{% for l in issue.labels %}{{ l }},{% endfor %}{{ issue.native_ref.ticket_id }}",
            &issue(),
            None,
        )
        .unwrap();
        assert_eq!(out, "ready,auto,T-9");
    }

    #[test]
    fn unknown_variable_fails_rendering() {
        let err = render_prompt("{{ nope }}", &issue(), None).unwrap_err();
        assert_eq!(err.category(), "template_render_error");
    }

    #[test]
    fn unknown_issue_field_fails_rendering() {
        let err = render_prompt("{{ issue.not_a_field }}", &issue(), None).unwrap_err();
        assert_eq!(err.category(), "template_render_error");
    }

    #[test]
    fn unknown_filter_fails_parsing() {
        let err = render_prompt("{{ issue.title | not_a_filter }}", &issue(), None).unwrap_err();
        assert_eq!(err.category(), "template_parse_error");
    }
}
