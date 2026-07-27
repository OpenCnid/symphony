//! `WORKFLOW.md` discovery, parsing and the repository contract (SPEC.md section 5).

use std::path::{Path, PathBuf};

use serde_json::{Map as JsonMap, Value as Json};

use crate::error::WorkflowError;

/// Default workflow file name looked up in the process working directory.
pub const DEFAULT_WORKFLOW_FILE: &str = "WORKFLOW.md";

/// Fallback prompt used when the workflow body is empty (SPEC.md section 5.4).
pub const DEFAULT_PROMPT: &str = "You are working on an issue from the configured tracker.";

/// Parsed `WORKFLOW.md` payload (SPEC.md section 4.1.2).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowDefinition {
    /// YAML front matter root object, converted to JSON for typed access.
    pub config: JsonMap<String, Json>,
    /// Markdown body after the front matter, trimmed.
    pub prompt_template: String,
    /// Absolute path the definition was loaded from, when it came from disk.
    pub source_path: Option<PathBuf>,
}

impl WorkflowDefinition {
    /// Prompt body, substituting the minimal default when the body is empty.
    pub fn effective_prompt(&self) -> &str {
        if self.prompt_template.is_empty() {
            DEFAULT_PROMPT
        } else {
            &self.prompt_template
        }
    }

    /// Directory containing the workflow file; relative `workspace.root` resolves against it.
    pub fn base_dir(&self) -> Option<&Path> {
        self.source_path.as_deref().and_then(|p| p.parent())
    }
}

/// Resolve the workflow file path (SPEC.md section 5.1).
///
/// An explicit runtime path wins; otherwise `WORKFLOW.md` in the process working directory is used.
pub fn resolve_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(DEFAULT_WORKFLOW_FILE),
    }
}

/// Read and parse a workflow file from disk.
pub fn load(path: &Path) -> Result<WorkflowDefinition, WorkflowError> {
    let contents =
        std::fs::read_to_string(path).map_err(|source| WorkflowError::MissingWorkflowFile {
            path: path.to_path_buf(),
            source,
        })?;

    let mut definition = parse(&contents)?;
    // Canonicalize so `base_dir` is stable regardless of how the CLI was invoked. Falling back to
    // the raw path keeps behavior sane on hosts where canonicalization is unavailable.
    definition.source_path = Some(
        std::fs::canonicalize(path)
            .map(strip_extended_length_prefix)
            .unwrap_or_else(|_| path.to_path_buf()),
    );
    Ok(definition)
}

/// Parse workflow file contents (SPEC.md section 5.2).
///
/// A leading `---` line opens YAML front matter that runs until the next `---` line; everything
/// after is the prompt body. Without front matter the whole file is the body and the config is an
/// empty map. The body is trimmed.
pub fn parse(contents: &str) -> Result<WorkflowDefinition, WorkflowError> {
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);

    let Some(rest) = strip_front_matter_open(contents) else {
        return Ok(WorkflowDefinition {
            config: JsonMap::new(),
            prompt_template: contents.trim().to_string(),
            source_path: None,
        });
    };

    let Some((front_matter, body)) = split_at_front_matter_close(rest) else {
        return Err(WorkflowError::WorkflowParseError {
            message: "front matter opened with `---` but no closing `---` line was found".into(),
        });
    };

    let yaml: serde_yaml::Value =
        serde_yaml::from_str(front_matter).map_err(|e| WorkflowError::WorkflowParseError {
            message: format!("invalid YAML front matter: {e}"),
        })?;

    let config = match yaml {
        // An empty front matter block carries no configuration; treat it as `{}` rather than an
        // error so `---\n---\n` stays usable.
        serde_yaml::Value::Null => JsonMap::new(),
        serde_yaml::Value::Mapping(map) => yaml_mapping_to_json(map)?,
        other => {
            return Err(WorkflowError::WorkflowFrontMatterNotAMap {
                found: yaml_kind(&other),
            })
        }
    };

    Ok(WorkflowDefinition {
        config,
        prompt_template: body.trim().to_string(),
        source_path: None,
    })
}

/// Consume a leading `---` delimiter line, returning the remainder.
fn strip_front_matter_open(contents: &str) -> Option<&str> {
    let (first, rest) = split_line(contents);
    if is_delimiter(first) {
        Some(rest)
    } else {
        None
    }
}

/// Split the front matter body from the prompt body at the next `---` delimiter line.
fn split_at_front_matter_close(rest: &str) -> Option<(&str, &str)> {
    let mut cursor = rest;
    let mut consumed = 0usize;
    loop {
        if cursor.is_empty() {
            return None;
        }
        let (line, next) = split_line(cursor);
        if is_delimiter(line) {
            return Some((&rest[..consumed], next));
        }
        consumed += cursor.len() - next.len();
        cursor = next;
    }
}

/// Split off the first line, returning `(line_without_terminator, remainder)`.
fn split_line(input: &str) -> (&str, &str) {
    match input.find('\n') {
        Some(idx) => (&input[..idx], &input[idx + 1..]),
        None => (input, ""),
    }
}

/// True for a YAML document delimiter line, tolerating CRLF and trailing whitespace.
fn is_delimiter(line: &str) -> bool {
    line.trim_end() == "---"
}

/// Human-readable YAML kind used in `workflow_front_matter_not_a_map` errors.
fn yaml_kind(value: &serde_yaml::Value) -> &'static str {
    match value {
        serde_yaml::Value::Null => "null",
        serde_yaml::Value::Bool(_) => "a boolean",
        serde_yaml::Value::Number(_) => "a number",
        serde_yaml::Value::String(_) => "a string",
        serde_yaml::Value::Sequence(_) => "a sequence",
        serde_yaml::Value::Mapping(_) => "a mapping",
        serde_yaml::Value::Tagged(_) => "a tagged value",
    }
}

/// Convert a YAML mapping to a JSON object, stringifying scalar keys.
fn yaml_mapping_to_json(map: serde_yaml::Mapping) -> Result<JsonMap<String, Json>, WorkflowError> {
    let mut out = JsonMap::new();
    for (key, value) in map {
        let key = yaml_key_to_string(&key)?;
        out.insert(key, yaml_to_json(value)?);
    }
    Ok(out)
}

/// Render a YAML mapping key as a string; non-scalar keys are unsupported.
fn yaml_key_to_string(key: &serde_yaml::Value) -> Result<String, WorkflowError> {
    match key {
        serde_yaml::Value::String(s) => Ok(s.clone()),
        serde_yaml::Value::Bool(b) => Ok(b.to_string()),
        serde_yaml::Value::Number(n) => Ok(n.to_string()),
        serde_yaml::Value::Null => Ok("null".to_string()),
        other => Err(WorkflowError::WorkflowParseError {
            message: format!(
                "front matter keys must be scalars, found {}",
                yaml_kind(other)
            ),
        }),
    }
}

/// Convert an arbitrary YAML value to JSON so the config layer and templates share one shape.
fn yaml_to_json(value: serde_yaml::Value) -> Result<Json, WorkflowError> {
    Ok(match value {
        serde_yaml::Value::Null => Json::Null,
        serde_yaml::Value::Bool(b) => Json::Bool(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Json::from(i)
            } else if let Some(u) = n.as_u64() {
                Json::from(u)
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(Json::Number)
                    .unwrap_or(Json::Null)
            } else {
                Json::Null
            }
        }
        serde_yaml::Value::String(s) => Json::String(s),
        serde_yaml::Value::Sequence(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item)?);
            }
            Json::Array(out)
        }
        serde_yaml::Value::Mapping(map) => Json::Object(yaml_mapping_to_json(map)?),
        serde_yaml::Value::Tagged(tagged) => yaml_to_json(tagged.value)?,
    })
}

/// Drop the Windows `\\?\` extended-length prefix that `canonicalize` adds.
///
/// The prefix is valid but leaks into logs, hook `cwd` values and shell commands where tools
/// frequently mishandle it.
fn strip_extended_length_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_front_matter_and_body() {
        let wf =
            parse("---\npolling:\n  interval_ms: 5000\n---\n\n# Do the work\n\nBody.\n").unwrap();
        assert_eq!(wf.config["polling"]["interval_ms"], serde_json::json!(5000));
        assert_eq!(wf.prompt_template, "# Do the work\n\nBody.");
    }

    #[test]
    fn handles_crlf_delimiters() {
        let wf = parse("---\r\nagent:\r\n  max_turns: 3\r\n---\r\nHello\r\n").unwrap();
        assert_eq!(wf.config["agent"]["max_turns"], serde_json::json!(3));
        assert_eq!(wf.prompt_template, "Hello");
    }

    #[test]
    fn missing_front_matter_makes_whole_file_the_body() {
        let wf = parse("just a prompt\n").unwrap();
        assert!(wf.config.is_empty());
        assert_eq!(wf.prompt_template, "just a prompt");
    }

    #[test]
    fn unterminated_front_matter_is_a_parse_error() {
        let err = parse("---\nfoo: bar\n").unwrap_err();
        assert_eq!(err.category(), "workflow_parse_error");
    }

    #[test]
    fn non_map_front_matter_is_rejected() {
        let err = parse("---\n- a\n- b\n---\nbody\n").unwrap_err();
        assert_eq!(err.category(), "workflow_front_matter_not_a_map");
    }

    #[test]
    fn invalid_yaml_is_a_parse_error() {
        let err = parse("---\nfoo: [unclosed\n---\nbody\n").unwrap_err();
        assert_eq!(err.category(), "workflow_parse_error");
    }

    #[test]
    fn empty_body_falls_back_to_default_prompt() {
        let wf = parse("---\nagent: {}\n---\n\n").unwrap();
        assert_eq!(wf.effective_prompt(), DEFAULT_PROMPT);
    }
}
