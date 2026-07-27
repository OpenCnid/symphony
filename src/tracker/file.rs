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
use serde_json::{Map as JsonMap, Value as Json};

use crate::error::TrackerError;
use crate::model::{normalize_state, BlockerRef, Issue};
use crate::tracker::{normalize, provider_string_required, RawIssue, TrackerAdapter};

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
