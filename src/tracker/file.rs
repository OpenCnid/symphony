//! JSON-file tracker adapter (`tracker.kind: file`).
//!
//! A dependency-free tracker backed by a JSON document on disk. It exists so Symphony can be run,
//! demoed and conformance-tested without provider credentials or network access, and so operators
//! can drive the orchestrator from a checked-in work queue.
//!
//! The full adapter profile is in `docs/adapters/file.md`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as Json};

use crate::error::TrackerError;
use crate::model::{normalize_state, BlockerRef, Issue};
use crate::tracker::{
    normalize, provider_string_required, RawIssue, ToolContext, ToolResult, ToolSpec,
    TrackerAdapter, TrackerCapabilities,
};

/// `tracker.kind` value this adapter answers to.
pub const KIND: &str = "file";

/// Adapter-documented default active/terminal states.
pub fn default_states() -> (Vec<String>, Vec<String>) {
    (
        vec!["Todo".into(), "In Progress".into()],
        vec!["Done".into(), "Canceled".into()],
    )
}

/// Reads normalized issues from a JSON document.
#[derive(Debug, Clone)]
pub struct FileAdapter {
    path: PathBuf,
}

impl FileAdapter {
    /// Build the adapter from `tracker.provider`.
    ///
    /// Required keys: `path`. `~` is expanded, and a relative path resolves against the directory
    /// containing `WORKFLOW.md` -- the same rule `workspace.root` uses -- so a repo-owned workflow
    /// stays valid no matter which directory the service was started from.
    pub fn from_provider(
        provider: &JsonMap<String, Json>,
        base_dir: Option<&Path>,
    ) -> Result<Self, TrackerError> {
        let raw = provider_string_required(provider, KIND, "path")?;
        let expanded = expand_home(&raw);

        let path = if expanded.is_absolute() {
            expanded
        } else {
            match base_dir {
                Some(dir) => dir.join(expanded),
                None => std::env::current_dir()
                    .map(|cwd| cwd.join(&expanded))
                    .unwrap_or(expanded),
            }
        };

        Ok(Self {
            path: crate::config::normalize_path(&path),
        })
    }

    /// Adapter constructed directly from a path, used by tests and tooling.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Apply `edit` to the record with `issue_id` and write the document back.
    ///
    /// The document is re-read, edited as raw JSON and rewritten, so fields this adapter does not
    /// model -- an operator's own bookkeeping -- survive a tool call untouched. The write goes to a
    /// sibling temporary file first and is then renamed, so a crash mid-write cannot leave the work
    /// queue truncated. Errors are returned as strings because the caller turns them into a tool
    /// result the agent reads, not into a run failure.
    fn mutate_record(
        &self,
        issue_id: &str,
        edit: impl FnOnce(&mut JsonMap<String, Json>) -> Result<(), String>,
    ) -> Result<(), String> {
        self.edit_document(|records| {
            let record = records
                .iter_mut()
                .filter_map(Json::as_object_mut)
                .find(|record| record_id(record) == Some(issue_id))
                .ok_or_else(|| format!("issue `{issue_id}` is not in this document"))?;
            edit(record)
        })
    }

    /// Delete the record with `issue_id` from the document.
    fn remove_record(&self, issue_id: &str) -> Result<(), String> {
        self.edit_document(|records| {
            let before = records.len();
            records.retain(|record| {
                record.as_object().and_then(record_id_owned).as_deref() != Some(issue_id)
            });
            if records.len() == before {
                return Err(format!("issue `{issue_id}` is not in this document"));
            }
            Ok(())
        })
    }

    /// Read the document, hand the record list to `edit`, and write it back atomically.
    fn edit_document(
        &self,
        edit: impl FnOnce(&mut Vec<Json>) -> Result<(), String>,
    ) -> Result<(), String> {
        let contents = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("could not read {}: {e}", self.path.display()))?;
        let mut document: Json = serde_json::from_str(&contents)
            .map_err(|e| format!("{} is not valid JSON: {e}", self.path.display()))?;

        // Both accepted shapes are supported: a bare array, or `{ "issues": [...] }`.
        let records = match &mut document {
            Json::Array(items) => items,
            Json::Object(map) => match map.get_mut("issues").and_then(Json::as_array_mut) {
                Some(items) => items,
                None => return Err("document has no `issues` array".into()),
            },
            _ => return Err("document must be an array or an object with `issues`".into()),
        };
        edit(records)?;

        let serialized = serde_json::to_string_pretty(&document)
            .map_err(|e| format!("could not serialize the updated document: {e}"))?;
        let temp = self.path.with_extension("symphony-tmp");
        std::fs::write(&temp, serialized.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", temp.display()))?;
        std::fs::rename(&temp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            format!("could not replace {}: {e}", self.path.display())
        })
    }

    /// Read and parse the backing document.
    fn read_document(&self) -> Result<Vec<FileIssueRecord>, TrackerError> {
        let contents =
            std::fs::read_to_string(&self.path).map_err(|e| TrackerError::TrackerRequest {
                message: format!("could not read {}: {e}", self.path.display()),
            })?;

        let value: Json =
            serde_json::from_str(&contents).map_err(|e| TrackerError::TrackerResponse {
                message: format!("{} is not valid JSON: {e}", self.path.display()),
            })?;

        let records = match value {
            Json::Array(items) => items,
            Json::Object(map) => match map.get("issues") {
                Some(Json::Array(items)) => items.clone(),
                _ => {
                    return Err(TrackerError::TrackerResponse {
                        message: format!(
                            "{} must contain a top-level array or an `issues` array",
                            self.path.display()
                        ),
                    })
                }
            },
            _ => {
                return Err(TrackerError::TrackerResponse {
                    message: format!(
                        "{} must contain a top-level array or an `issues` array",
                        self.path.display()
                    ),
                })
            }
        };

        records
            .into_iter()
            .map(|item| {
                serde_json::from_value::<FileIssueRecord>(item).map_err(|e| {
                    TrackerError::TrackerResponse {
                        message: format!("issue record could not be decoded: {e}"),
                    }
                })
            })
            .collect()
    }
}

#[async_trait]
impl TrackerAdapter for FileAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn fetch_issues_by_states(
        &self,
        state_names: &[String],
    ) -> Result<Vec<Issue>, TrackerError> {
        if state_names.is_empty() {
            return Ok(Vec::new());
        }
        let wanted: Vec<String> = state_names.iter().map(|s| normalize_state(s)).collect();
        let records = self.read_document()?;

        let mut out = Vec::new();
        for record in records {
            // Filter before normalizing so an unrelated malformed record cannot spam the log.
            if !record
                .state
                .as_deref()
                .map(|s| wanted.contains(&normalize_state(s)))
                .unwrap_or(false)
            {
                continue;
            }
            match normalize(record.into_raw()) {
                Ok(issue) => out.push(issue),
                Err(reason) => tracing::warn!(
                    adapter = KIND,
                    outcome = "omitted",
                    reason = %reason,
                    "malformed tracker record skipped during state-list read"
                ),
            }
        }
        Ok(out)
    }

    async fn fetch_issues_by_ids(&self, issue_ids: &[String]) -> Result<Vec<Issue>, TrackerError> {
        if issue_ids.is_empty() {
            return Ok(Vec::new());
        }
        let records = self.read_document()?;

        let mut out = Vec::new();
        for record in records {
            let Some(id) = record.id.as_deref().map(|s| s.trim().to_string()) else {
                continue;
            };
            if !issue_ids.iter().any(|wanted| wanted == &id) {
                continue;
            }
            // A requested record that cannot be normalized MUST fail the call: omission would be
            // read as "no longer visible" and would silently stop a live run.
            let issue =
                normalize(record.into_raw()).map_err(|reason| TrackerError::TrackerResponse {
                    message: format!("requested issue `{id}` is malformed: {reason}"),
                })?;
            out.push(issue);
        }
        Ok(out)
    }

    fn agent_tool_specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "file_get_issue".into(),
                description: "Read the current tracker record for the issue this session is \
                              working on."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "file_add_comment".into(),
                description: "Append a comment to the tracker record for the issue this session \
                              is working on."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "body": { "type": "string", "description": "Markdown comment body." }
                    },
                    "required": ["body"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "file_update_issue_state".into(),
                description: "Move the issue this session is working on into a named state. Use \
                              this to hand the work off when you are done."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "state_name": {
                            "type": "string",
                            "description": "Target state name, for example `Human Review`."
                        }
                    },
                    "required": ["state_name"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    async fn execute_agent_tool(
        &self,
        name: &str,
        arguments: &Json,
        context: &ToolContext,
    ) -> ToolResult {
        // The issue is server-side state: the agent supplies arguments, never a target ticket.
        let id = context.issue.id.clone();
        match name {
            "file_get_issue" => match self.fetch_issues_by_ids(std::slice::from_ref(&id)).await {
                Ok(issues) => match issues.into_iter().next() {
                    Some(issue) => ToolResult::ok_with(
                        format!("{} is in state `{}`", issue.identifier, issue.state),
                        json!({
                            "identifier": issue.identifier,
                            "title": issue.title,
                            "state": issue.state,
                            "labels": issue.labels,
                        }),
                    ),
                    None => ToolResult::err(format!("issue `{id}` is no longer in scope")),
                },
                Err(e) => ToolResult::err(e.to_string()),
            },

            "file_add_comment" => {
                let Some(body) = arguments.get("body").and_then(|v| v.as_str()) else {
                    return ToolResult::err("`body` is required and must be a string");
                };
                if body.trim().is_empty() {
                    return ToolResult::err("`body` must not be empty");
                }
                match self.mutate_record(&id, |record| {
                    let comments = record
                        .entry("comments")
                        .or_insert_with(|| Json::Array(Vec::new()));
                    match comments.as_array_mut() {
                        Some(list) => {
                            list.push(json!({ "body": body }));
                            Ok(())
                        }
                        None => Err("`comments` exists but is not an array".to_string()),
                    }
                }) {
                    Ok(()) => ToolResult::ok("comment recorded"),
                    Err(e) => ToolResult::err(e),
                }
            }

            "file_update_issue_state" => {
                let Some(state) = arguments.get("state_name").and_then(|v| v.as_str()) else {
                    return ToolResult::err("`state_name` is required and must be a string");
                };
                // Same path an operator's board drag takes, so the two can never diverge.
                match self.set_issue_state(&context.issue, state).await {
                    Ok(()) => ToolResult::ok(format!("state set to `{}`", state.trim())),
                    Err(e) => ToolResult::err(e.to_string()),
                }
            }

            other => ToolResult::unsupported(other),
        }
    }

    fn capabilities(&self) -> TrackerCapabilities {
        TrackerCapabilities {
            set_state: true,
            remove_issue: true,
        }
    }

    async fn set_issue_state(&self, issue: &Issue, state_name: &str) -> Result<(), TrackerError> {
        let state = state_name.trim();
        if state.is_empty() {
            return Err(TrackerError::InvalidTrackerConfig {
                message: "`state_name` must not be empty".into(),
            });
        }
        self.mutate_record(&issue.id, |record| {
            record.insert("state".into(), Json::String(state.to_string()));
            Ok(())
        })
        .map_err(|message| TrackerError::TrackerRequest { message })
    }

    async fn remove_issue(&self, issue: &Issue) -> Result<(), TrackerError> {
        self.remove_record(&issue.id)
            .map_err(|message| TrackerError::TrackerRequest { message })
    }
}

/// One record in the backing JSON document.
#[derive(Debug, Clone, Deserialize)]
struct FileIssueRecord {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    state: Option<String>,
    /// Defaults to `true`: a hand-maintained queue is dispatchable unless it says otherwise.
    #[serde(default = "default_dispatchable")]
    dispatchable: Option<bool>,
    #[serde(default)]
    native_ref: Option<Json>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    branch_name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    assignee_id: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    blocked_by: Vec<BlockerRef>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

fn default_dispatchable() -> Option<bool> {
    Some(true)
}

/// Trimmed `id` of a raw record, borrowed.
fn record_id(record: &JsonMap<String, Json>) -> Option<&str> {
    record.get("id").and_then(Json::as_str).map(str::trim)
}

/// Trimmed `id` of a raw record, owned -- for use where a borrow would outlive the closure.
fn record_id_owned(record: &JsonMap<String, Json>) -> Option<String> {
    record_id(record).map(str::to_string)
}

impl FileIssueRecord {
    fn into_raw(self) -> RawIssue {
        RawIssue {
            id: self.id,
            identifier: self.identifier,
            title: self.title,
            state: self.state,
            dispatchable: self.dispatchable,
            native_ref: self.native_ref,
            description: self.description,
            priority: self.priority,
            branch_name: self.branch_name,
            url: self.url,
            assignee_id: self.assignee_id,
            labels: self.labels,
            blocked_by: self.blocked_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Expand a leading `~` in a configured path.
fn expand_home(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(trimmed));
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if let Some(home) = dirs::home_dir() {
                return home.join(rest);
            }
        }
    }
    PathBuf::from(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_doc(body: &str) -> (tempfile::TempDir, FileAdapter) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("issues.json");
        std::fs::write(&path, body).unwrap();
        let adapter = FileAdapter::new(path);
        (dir, adapter)
    }

    const DOC: &str = r#"{
      "issues": [
        {"id": "1", "identifier": "MT-1", "title": "One", "state": "Todo", "labels": ["Ready"], "priority": 2},
        {"id": "2", "identifier": "MT-2", "title": "Two", "state": "In Progress", "dispatchable": false},
        {"id": "3", "identifier": "MT-3", "title": "Three", "state": "Done"},
        {"id": "4", "title": "No identifier", "state": "Todo"}
      ]
    }"#;

    fn context(id: &str, identifier: &str) -> ToolContext {
        ToolContext {
            issue: Issue {
                id: id.into(),
                identifier: identifier.into(),
                title: "Test issue".into(),
                state: "Todo".into(),
                native_ref: None,
                description: None,
                priority: None,
                branch_name: None,
                url: None,
                assignee_id: None,
                labels: Vec::new(),
                blocked_by: Vec::new(),
                dispatchable: true,
                created_at: None,
                updated_at: None,
            },
        }
    }

    fn state_of(adapter: &FileAdapter, id: &str) -> String {
        let document: Json =
            serde_json::from_str(&std::fs::read_to_string(&adapter.path).unwrap()).unwrap();
        document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["id"] == json!(id))
            .unwrap()["state"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn the_state_tool_moves_the_issue_so_a_local_run_can_hand_off() {
        // Without a write path nothing can move a ticket out of an active state, so every local
        // run ends in the continuation guard rather than a handoff.
        let (_dir, adapter) = write_doc(DOC);
        let result = adapter
            .execute_agent_tool(
                "file_update_issue_state",
                &json!({ "state_name": "Human Review" }),
                &context("1", "MT-1"),
            )
            .await;
        assert!(result.success, "{}", result.output);
        assert_eq!(state_of(&adapter, "1"), "Human Review");
        // Only the addressed record changes.
        assert_eq!(state_of(&adapter, "2"), "In Progress");
    }

    #[tokio::test]
    async fn tools_act_only_on_the_session_issue() {
        // Issue identity is server-side state. An argument that looks like a different ticket is
        // just an unknown argument, not a way to reach one.
        let (_dir, adapter) = write_doc(DOC);
        let result = adapter
            .execute_agent_tool(
                "file_update_issue_state",
                &json!({ "state_name": "Done", "id": "2", "identifier": "MT-2" }),
                &context("1", "MT-1"),
            )
            .await;
        assert!(result.success, "{}", result.output);
        assert_eq!(state_of(&adapter, "1"), "Done");
        assert_eq!(state_of(&adapter, "2"), "In Progress");
    }

    #[tokio::test]
    async fn a_comment_is_appended_and_unmodelled_fields_survive() {
        let (_dir, adapter) = write_doc(
            r#"{"issues": [{"id": "1", "identifier": "MT-1", "title": "One", "state": "Todo",
                            "operator_notes": {"keep": "me"}}]}"#,
        );
        let result = adapter
            .execute_agent_tool(
                "file_add_comment",
                &json!({ "body": "opened a PR" }),
                &context("1", "MT-1"),
            )
            .await;
        assert!(result.success, "{}", result.output);

        let document: Json =
            serde_json::from_str(&std::fs::read_to_string(&adapter.path).unwrap()).unwrap();
        let record = &document["issues"][0];
        assert_eq!(record["comments"][0]["body"], json!("opened a PR"));
        // The document is rewritten wholesale, so anything this adapter does not model must
        // survive the round trip.
        assert_eq!(record["operator_notes"]["keep"], json!("me"));
    }

    #[tokio::test]
    async fn tool_failures_are_reported_without_touching_the_document() {
        let (_dir, adapter) = write_doc(DOC);
        let before = std::fs::read_to_string(&adapter.path).unwrap();

        for (name, args) in [
            ("file_update_issue_state", json!({ "state_name": "  " })),
            ("file_add_comment", json!({})),
            ("file_nonexistent_tool", json!({})),
        ] {
            let result = adapter
                .execute_agent_tool(name, &args, &context("1", "MT-1"))
                .await;
            assert!(!result.success, "{name} unexpectedly succeeded");
        }

        // An unknown issue fails too, rather than creating a record.
        let missing = adapter
            .execute_agent_tool(
                "file_update_issue_state",
                &json!({ "state_name": "Done" }),
                &context("nope", "MT-9"),
            )
            .await;
        assert!(!missing.success);
        assert_eq!(std::fs::read_to_string(&adapter.path).unwrap(), before);
    }

    #[tokio::test]
    async fn operator_writes_and_the_agent_tool_share_one_path() {
        // The console and the agent must not be able to disagree about what "move this issue"
        // means, so the tool delegates to the same method the HTTP control endpoint calls.
        let (_dir, adapter) = write_doc(DOC);
        assert_eq!(
            adapter.capabilities(),
            TrackerCapabilities {
                set_state: true,
                remove_issue: true
            }
        );

        adapter
            .set_issue_state(&context("1", "MT-1").issue, "Human Review")
            .await
            .unwrap();
        assert_eq!(state_of(&adapter, "1"), "Human Review");

        // A blank target is rejected identically through either entry point.
        let direct = adapter
            .set_issue_state(&context("1", "MT-1").issue, "   ")
            .await;
        assert!(direct.is_err());
        let viaduct = adapter
            .execute_agent_tool(
                "file_update_issue_state",
                &json!({ "state_name": "   " }),
                &context("1", "MT-1"),
            )
            .await;
        assert!(!viaduct.success);
        assert_eq!(state_of(&adapter, "1"), "Human Review");
    }

    #[tokio::test]
    async fn removing_an_issue_deletes_only_that_record() {
        let (_dir, adapter) = write_doc(DOC);
        adapter
            .remove_issue(&context("2", "MT-2").issue)
            .await
            .unwrap();

        let document: Json =
            serde_json::from_str(&std::fs::read_to_string(&adapter.path).unwrap()).unwrap();
        let ids: Vec<&str> = document["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|record| record["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["1", "3", "4"]);

        // Removing something that is already gone is an error, not a silent success.
        assert!(adapter
            .remove_issue(&context("2", "MT-2").issue)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn the_get_tool_reads_the_current_record() {
        let (_dir, adapter) = write_doc(DOC);
        let result = adapter
            .execute_agent_tool("file_get_issue", &json!({}), &context("1", "MT-1"))
            .await;
        assert!(result.success, "{}", result.output);
        let data = result.data.unwrap();
        assert_eq!(data["identifier"], json!("MT-1"));
        // State keeps its provider-native spelling; only labels are normalized.
        assert_eq!(data["state"], json!("Todo"));
        assert_eq!(data["labels"], json!(["ready"]));
    }

    #[tokio::test]
    async fn empty_state_list_short_circuits() {
        let dir = tempfile::tempdir().unwrap();
        // Path does not exist: a provider request would fail, proving no read happened.
        let adapter = FileAdapter::new(dir.path().join("missing.json"));
        assert!(adapter
            .fetch_issues_by_states(&[])
            .await
            .unwrap()
            .is_empty());
        assert!(adapter.fetch_issues_by_ids(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn state_list_filters_and_normalizes() {
        let (_dir, adapter) = write_doc(DOC);
        let issues = adapter
            .fetch_issues_by_states(&["todo".into(), "IN PROGRESS".into()])
            .await
            .unwrap();
        let ids: Vec<&str> = issues.iter().map(|i| i.id.as_str()).collect();
        // MT-3 is Done, and the malformed record 4 is omitted.
        assert_eq!(ids, vec!["1", "2"]);
        assert_eq!(issues[0].labels, vec!["ready"]);
        assert!(issues[0].dispatchable);
        assert!(!issues[1].dispatchable);
    }

    #[tokio::test]
    async fn id_refresh_returns_full_snapshots_and_omits_invisible_ids() {
        let (_dir, adapter) = write_doc(DOC);
        let issues = adapter
            .fetch_issues_by_ids(&["1".into(), "999".into()])
            .await
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].identifier, "MT-1");
        assert_eq!(issues[0].title, "One");
        assert_eq!(issues[0].priority, Some(2));
    }

    #[tokio::test]
    async fn id_refresh_fails_on_a_malformed_requested_record() {
        let (_dir, adapter) = write_doc(DOC);
        let err = adapter
            .fetch_issues_by_ids(&["4".into()])
            .await
            .unwrap_err();
        assert_eq!(err.category(), "tracker_response");
    }

    #[tokio::test]
    async fn missing_file_is_a_transport_error() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = FileAdapter::new(dir.path().join("nope.json"));
        let err = adapter
            .fetch_issues_by_states(&["Todo".into()])
            .await
            .unwrap_err();
        assert_eq!(err.category(), "tracker_request");
    }

    #[tokio::test]
    async fn invalid_json_is_a_response_error() {
        let (_dir, adapter) = write_doc("{not json");
        let err = adapter
            .fetch_issues_by_states(&["Todo".into()])
            .await
            .unwrap_err();
        assert_eq!(err.category(), "tracker_response");
    }

    #[test]
    fn provider_requires_path() {
        let err = FileAdapter::from_provider(&JsonMap::new(), None).unwrap_err();
        assert_eq!(err.category(), "invalid_tracker_config");
    }

    #[test]
    fn relative_paths_resolve_against_the_workflow_directory() {
        let dir = tempfile::tempdir().unwrap();
        let provider: JsonMap<String, Json> =
            [("path".to_string(), Json::String("./issues.json".into()))]
                .into_iter()
                .collect();
        let adapter = FileAdapter::from_provider(&provider, Some(dir.path())).unwrap();
        assert_eq!(adapter.path, dir.path().join("issues.json"));
    }
}
