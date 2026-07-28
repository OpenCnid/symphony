//! Linear tracker adapter (`tracker.kind: linear`).
//!
//! Reads issues over Linear's GraphQL API and exposes three provider-native agent tools so the
//! coding agent can comment and move tickets without ever seeing the API key.
//!
//! The full adapter profile is in `docs/adapters/linear.md`.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Map as JsonMap, Value as Json};

use crate::error::TrackerError;
use crate::model::{BlockerRef, Issue};
use crate::tracker::{
    normalize, provider_string_opt, RawIssue, ToolContext, ToolResult, ToolSpec, TrackerAdapter,
    TrackerCapabilities,
};
use crate::util::json_path;

/// `tracker.kind` value this adapter answers to.
pub const KIND: &str = "linear";

/// Default GraphQL endpoint.
pub const DEFAULT_ENDPOINT: &str = "https://api.linear.app/graphql";
/// Environment variable consulted when `tracker.provider.api_key` is omitted.
pub const API_KEY_ENV: &str = "LINEAR_API_KEY";
/// Default page size for paginated reads.
const DEFAULT_PAGE_SIZE: u32 = 50;
/// Linear rejects `first` above 250.
const MAX_PAGE_SIZE: u32 = 250;
/// Hard ceiling on pages fetched for one call, so a broken cursor cannot loop forever.
const MAX_PAGES: usize = 200;
/// Default per-request timeout.
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 15_000;

/// Adapter-documented default active/terminal states.
pub fn default_states() -> (Vec<String>, Vec<String>) {
    (
        vec!["Todo".into(), "In Progress".into()],
        vec!["Done".into(), "Canceled".into(), "Duplicate".into()],
    )
}

/// GraphQL fields requested for every issue.
const ISSUE_FIELDS: &str = r#"
  id
  identifier
  title
  description
  priority
  branchName
  url
  createdAt
  updatedAt
  state { id name type }
  team { id key }
  assignee { id }
  labels(first: 50) { nodes { name } }
  inverseRelations(first: 25) { nodes { type issue { id identifier state { name } } } }
"#;

/// Reads issues from Linear and executes provider-native agent tools host-side.
#[derive(Debug, Clone)]
pub struct LinearAdapter {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    team_key: Option<String>,
    project_id: Option<String>,
    page_size: u32,
    require_assignee: bool,
}

impl LinearAdapter {
    /// Build the adapter from `tracker.provider`.
    ///
    /// Keys: `api_key` (secret, falls back to `$LINEAR_API_KEY`), `endpoint`, `team_key`,
    /// `project_id`, `page_size`, `require_assignee`, `request_timeout_ms`.
    pub fn from_provider(provider: &JsonMap<String, Json>) -> Result<Self, TrackerError> {
        // The config layer already resolved `$VAR` references; an omitted key falls back to the
        // adapter-documented host-side environment name.
        let api_key = match provider_string_opt(provider, KIND, "api_key")? {
            Some(key) => key,
            None => std::env::var(API_KEY_ENV).unwrap_or_default(),
        };
        if api_key.trim().is_empty() {
            return Err(TrackerError::MissingTrackerSecret {
                message: format!(
                    "`tracker.provider.api_key` resolved to an empty value and ${API_KEY_ENV} is not set"
                ),
            });
        }

        let endpoint = provider_string_opt(provider, KIND, "endpoint")?
            .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
        let team_key = provider_string_opt(provider, KIND, "team_key")?;
        let project_id = provider_string_opt(provider, KIND, "project_id")?;

        let page_size = match provider.get("page_size") {
            None | Some(Json::Null) => DEFAULT_PAGE_SIZE,
            Some(value) => {
                let n = value
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= MAX_PAGE_SIZE as u64)
                    .ok_or_else(|| TrackerError::InvalidTrackerConfig {
                        message: format!(
                            "`tracker.provider.page_size` must be an integer in 1..={MAX_PAGE_SIZE}"
                        ),
                    })?;
                n as u32
            }
        };

        let require_assignee = match provider.get("require_assignee") {
            None | Some(Json::Null) => false,
            Some(Json::Bool(b)) => *b,
            Some(_) => {
                return Err(TrackerError::InvalidTrackerConfig {
                    message: "`tracker.provider.require_assignee` must be a boolean".into(),
                })
            }
        };

        let timeout_ms = match provider.get("request_timeout_ms") {
            None | Some(Json::Null) => DEFAULT_REQUEST_TIMEOUT_MS,
            Some(value) => value.as_u64().filter(|n| *n > 0).ok_or_else(|| {
                TrackerError::InvalidTrackerConfig {
                    message: "`tracker.provider.request_timeout_ms` must be a positive integer"
                        .into(),
                }
            })?,
        };

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .user_agent(concat!("symphony/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| TrackerError::InvalidTrackerConfig {
                message: format!("could not build HTTP client: {e}"),
            })?;

        Ok(Self {
            client,
            endpoint,
            api_key,
            team_key,
            project_id,
            page_size,
            require_assignee,
        })
    }

    /// Execute one GraphQL request and return the `data` object.
    async fn graphql(&self, query: &str, variables: Json) -> Result<Json, TrackerError> {
        let response = self
            .client
            .post(&self.endpoint)
            .header("Authorization", &self.api_key)
            .header("Content-Type", "application/json")
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await
            .map_err(|e| TrackerError::TrackerRequest {
                message: format!("request to {} failed: {e}", self.endpoint),
            })?;

        let status = response.status();
        if status.as_u16() == 429 {
            let retry_after_ms = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|seconds| seconds * 1000);
            return Err(TrackerError::TrackerRateLimited {
                message: "Linear returned HTTP 429".into(),
                retry_after_ms,
            });
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(TrackerError::TrackerStatus {
                message: format!(
                    "Linear returned HTTP {}: {}",
                    status.as_u16(),
                    crate::util::truncate_for_log(&body, 300)
                ),
                status: Some(status.as_u16()),
            });
        }

        let body: Json = response
            .json()
            .await
            .map_err(|e| TrackerError::TrackerResponse {
                message: format!("Linear response was not valid JSON: {e}"),
            })?;

        if let Some(errors) = body.get("errors").and_then(|e| e.as_array()) {
            if !errors.is_empty() {
                let message = errors
                    .iter()
                    .filter_map(|e| e.get("message").and_then(|m| m.as_str()))
                    .collect::<Vec<_>>()
                    .join("; ");
                // Linear signals throttling through the GraphQL error channel as well.
                if message.to_lowercase().contains("rate limit") {
                    return Err(TrackerError::TrackerRateLimited {
                        message,
                        retry_after_ms: None,
                    });
                }
                return Err(TrackerError::TrackerResponse {
                    message: format!("Linear GraphQL error: {message}"),
                });
            }
        }

        body.get("data")
            .cloned()
            .filter(|d| !d.is_null())
            .ok_or_else(|| TrackerError::TrackerResponse {
                message: "Linear response contained no `data`".into(),
            })
    }

    /// Page through `issues(filter:)` accumulating nodes in provider order.
    async fn fetch_paginated(&self, filter: Json) -> Result<Vec<Json>, TrackerError> {
        let query = format!(
            "query SymphonyIssues($filter: IssueFilter, $first: Int!, $after: String) {{\n  issues(filter: $filter, first: $first, after: $after) {{\n    pageInfo {{ hasNextPage endCursor }}\n    nodes {{{ISSUE_FIELDS}}}\n  }}\n}}"
        );

        let mut nodes = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: Vec<String> = Vec::new();

        for page in 0..MAX_PAGES {
            let data = self
                .graphql(
                    &query,
                    json!({
                        "filter": filter,
                        "first": self.page_size,
                        "after": cursor,
                    }),
                )
                .await?;

            let connection = data
                .get("issues")
                .ok_or_else(|| TrackerError::TrackerResponse {
                    message: "Linear response is missing `issues`".into(),
                })?;

            match connection.get("nodes") {
                Some(Json::Array(items)) => nodes.extend(items.iter().cloned()),
                _ => {
                    return Err(TrackerError::TrackerResponse {
                        message: "Linear `issues.nodes` is missing or not a list".into(),
                    })
                }
            }

            let has_next = json_path(connection, &["pageInfo", "hasNextPage"])
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !has_next {
                return Ok(nodes);
            }

            let end_cursor = json_path(connection, &["pageInfo", "endCursor"])
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .ok_or_else(|| TrackerError::TrackerPagination {
                    message: format!("page {page} reported hasNextPage without an endCursor"),
                })?;

            if seen_cursors.contains(&end_cursor) {
                return Err(TrackerError::TrackerPagination {
                    message: "Linear returned a repeated pagination cursor".into(),
                });
            }
            seen_cursors.push(end_cursor.clone());
            cursor = Some(end_cursor);
        }

        Err(TrackerError::TrackerPagination {
            message: format!("pagination exceeded {MAX_PAGES} pages"),
        })
    }

    /// Combine the configured scope selectors into an `IssueFilter`.
    fn scope_filter(&self, extra: Vec<(&str, Json)>) -> Json {
        let mut filter = JsonMap::new();
        if let Some(team_key) = &self.team_key {
            filter.insert("team".into(), json!({ "key": { "eq": team_key } }));
        }
        if let Some(project_id) = &self.project_id {
            filter.insert("project".into(), json!({ "id": { "eq": project_id } }));
        }
        for (key, value) in extra {
            filter.insert(key.to_string(), value);
        }
        Json::Object(filter)
    }

    /// Map one GraphQL node into a normalized [`Issue`].
    fn node_to_issue(&self, node: &Json) -> Result<Issue, String> {
        let state_name = json_path(node, &["state", "name"])
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let labels = json_path(node, &["labels", "nodes"])
            .and_then(|v| v.as_array())
            .map(|nodes| {
                nodes
                    .iter()
                    .filter_map(|n| n.get("name").and_then(|v| v.as_str()).map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let blocked_by = blockers_from_node(node);
        let assignee_id = json_path(node, &["assignee", "id"])
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        // Provider-specific routing rules become an explicit `dispatchable`, so the generic
        // scheduler never has to reconstruct them from `native_ref`.
        let has_open_blocker = blocked_by.iter().any(|b| {
            b.state
                .as_deref()
                .map(|s| !is_finished_state_name(s))
                .unwrap_or(true)
        });
        let assignee_ok = !self.require_assignee || assignee_id.is_some();
        let dispatchable = assignee_ok && !has_open_blocker;

        let id = node.get("id").and_then(|v| v.as_str()).map(str::to_owned);
        let identifier = node
            .get("identifier")
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let mut native = JsonMap::new();
        if let Some(id) = &id {
            native.insert("issue_id".into(), json!(id));
        }
        if let Some(identifier) = &identifier {
            native.insert("issue_identifier".into(), json!(identifier));
        }
        if let Some(team_id) = json_path(node, &["team", "id"]).and_then(|v| v.as_str()) {
            native.insert("team_id".into(), json!(team_id));
        }
        if let Some(team_key) = json_path(node, &["team", "key"]).and_then(|v| v.as_str()) {
            native.insert("team_key".into(), json!(team_key));
        }
        if let Some(state_id) = json_path(node, &["state", "id"]).and_then(|v| v.as_str()) {
            native.insert("state_id".into(), json!(state_id));
        }

        normalize(RawIssue {
            id,
            identifier,
            title: node
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            state: state_name,
            dispatchable: Some(dispatchable),
            native_ref: Some(Json::Object(native)),
            description: node
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            priority: node.get("priority").and_then(|v| v.as_i64()),
            branch_name: node
                .get("branchName")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            url: node.get("url").and_then(|v| v.as_str()).map(str::to_owned),
            assignee_id,
            labels,
            blocked_by,
            created_at: node
                .get("createdAt")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            updated_at: node
                .get("updatedAt")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
        })
    }

    /// Resolve the Linear workflow state ID matching `state_name` within the issue's team.
    async fn resolve_state_id(
        &self,
        team_id: &str,
        state_name: &str,
    ) -> Result<Option<String>, TrackerError> {
        let data = self
            .graphql(
                "query SymphonyStates($teamId: String!) { team(id: $teamId) { states(first: 100) { nodes { id name } } } }",
                json!({ "teamId": team_id }),
            )
            .await?;

        let wanted = state_name.trim().to_lowercase();
        Ok(json_path(&data, &["team", "states", "nodes"])
            .and_then(|v| v.as_array())
            .and_then(|nodes| {
                nodes.iter().find_map(|n| {
                    let name = n.get("name")?.as_str()?;
                    (name.trim().to_lowercase() == wanted)
                        .then(|| n.get("id")?.as_str().map(str::to_owned))
                        .flatten()
                })
            }))
    }

    /// Read the opaque Linear issue ID for the issue a tool call is scoped to.
    fn tool_issue_id(context: &ToolContext) -> String {
        context
            .issue
            .native_ref
            .as_ref()
            .and_then(|r| r.get("issue_id"))
            .and_then(|v| v.as_str())
            .unwrap_or(&context.issue.id)
            .to_string()
    }
}

#[async_trait]
impl TrackerAdapter for LinearAdapter {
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
        let filter = self.scope_filter(vec![("state", json!({ "name": { "in": state_names } }))]);
        let nodes = self.fetch_paginated(filter).await?;

        let mut out = Vec::with_capacity(nodes.len());
        for node in &nodes {
            match self.node_to_issue(node) {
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
        // Scope selectors stay applied: an issue that moved out of scope must read as invisible.
        let filter = self.scope_filter(vec![("id", json!({ "in": issue_ids }))]);
        let nodes = self.fetch_paginated(filter).await?;

        let mut out = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let issue =
                self.node_to_issue(node)
                    .map_err(|reason| TrackerError::TrackerResponse {
                        message: format!("requested issue is malformed: {reason}"),
                    })?;
            out.push(issue);
        }
        Ok(out)
    }

    fn agent_tool_specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "linear_get_issue".into(),
                description:
                    "Read the current Linear snapshot of the issue this session is working on."
                        .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "linear_add_comment".into(),
                description: "Post a comment on the Linear issue this session is working on."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "body": {
                            "type": "string",
                            "description": "Markdown comment body."
                        }
                    },
                    "required": ["body"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "linear_update_issue_state".into(),
                description:
                    "Move the Linear issue this session is working on into a named workflow state."
                        .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "state_name": {
                            "type": "string",
                            "description": "Target workflow state name, for example `Human Review`."
                        }
                    },
                    "required": ["state_name"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    fn secret_environment_names(&self) -> Vec<String> {
        vec![API_KEY_ENV.to_string()]
    }

    async fn execute_agent_tool(
        &self,
        name: &str,
        arguments: &Json,
        context: &ToolContext,
    ) -> ToolResult {
        let issue_id = Self::tool_issue_id(context);

        match name {
            "linear_get_issue" => match self
                .fetch_issues_by_ids(std::slice::from_ref(&issue_id))
                .await
            {
                Ok(issues) => match issues.into_iter().next() {
                    Some(issue) => match serde_json::to_value(&issue) {
                        Ok(data) => ToolResult::ok_with(
                            format!("{} is in state `{}`", issue.identifier, issue.state),
                            data,
                        ),
                        Err(e) => ToolResult::err(format!("could not serialize issue: {e}")),
                    },
                    None => ToolResult::err(format!(
                        "issue `{issue_id}` is no longer visible in the configured scope"
                    )),
                },
                Err(e) => ToolResult::err(e.to_string()),
            },

            "linear_add_comment" => {
                let Some(body) = arguments.get("body").and_then(|v| v.as_str()) else {
                    return ToolResult::err("`body` is required and must be a string");
                };
                if body.trim().is_empty() {
                    return ToolResult::err("`body` must not be empty");
                }
                let result = self
                    .graphql(
                        "mutation SymphonyComment($issueId: String!, $body: String!) { commentCreate(input: { issueId: $issueId, body: $body }) { success comment { id url } } }",
                        json!({ "issueId": issue_id, "body": body }),
                    )
                    .await;
                match result {
                    Ok(data) => {
                        let ok = json_path(&data, &["commentCreate", "success"])
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if ok {
                            ToolResult::ok_with(
                                format!("comment posted on {}", context.issue.identifier),
                                data,
                            )
                        } else {
                            ToolResult::err("Linear reported the comment was not created")
                        }
                    }
                    Err(e) => ToolResult::err(e.to_string()),
                }
            }

            "linear_update_issue_state" => {
                let Some(state_name) = arguments.get("state_name").and_then(|v| v.as_str()) else {
                    return ToolResult::err("`state_name` is required and must be a string");
                };
                // Same path an operator's board drag takes, so the two can never diverge.
                match self.set_issue_state(&context.issue, state_name).await {
                    Ok(()) => ToolResult::ok(format!(
                        "{} moved to `{state_name}`",
                        context.issue.identifier
                    )),
                    Err(e) => ToolResult::err(e.to_string()),
                }
            }

            other => ToolResult::unsupported(other),
        }
    }

    fn capabilities(&self) -> TrackerCapabilities {
        TrackerCapabilities {
            set_state: true,
            // Linear tickets are shared, durable records. Deleting one from an unattended console
            // is not a recoverable mistake, so the adapter does not offer it -- move the issue to
            // `Canceled` instead.
            remove_issue: false,
        }
    }

    async fn set_issue_state(&self, issue: &Issue, state_name: &str) -> Result<(), TrackerError> {
        let state_name = state_name.trim();
        if state_name.is_empty() {
            return Err(TrackerError::InvalidTrackerConfig {
                message: "`state_name` must not be empty".into(),
            });
        }
        let issue_id = issue
            .native_ref
            .as_ref()
            .and_then(|r| r.get("issue_id"))
            .and_then(|v| v.as_str())
            .unwrap_or(issue.id.as_str());
        let team_id = issue
            .native_ref
            .as_ref()
            .and_then(|r| r.get("team_id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| TrackerError::TrackerResponse {
                message:
                    "the issue has no known Linear team, so its workflow states cannot be resolved"
                        .into(),
            })?;

        let state_id = self
            .resolve_state_id(team_id, state_name)
            .await?
            .ok_or_else(|| TrackerError::TrackerResponse {
                message: format!("no workflow state named `{state_name}` exists on this team"),
            })?;

        let data = self
            .graphql(
                "mutation SymphonyMove($issueId: String!, $stateId: String!) { issueUpdate(id: $issueId, input: { stateId: $stateId }) { success issue { id state { name } } } }",
                json!({ "issueId": issue_id, "stateId": state_id }),
            )
            .await?;

        if json_path(&data, &["issueUpdate", "success"])
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            Ok(())
        } else {
            Err(TrackerError::TrackerResponse {
                message: "Linear reported the state change was not applied".into(),
            })
        }
    }
}

/// Extract blocker refs from `inverseRelations` nodes typed `blocks`.
fn blockers_from_node(node: &Json) -> Vec<BlockerRef> {
    let Some(nodes) = json_path(node, &["inverseRelations", "nodes"]).and_then(|v| v.as_array())
    else {
        return Vec::new();
    };

    nodes
        .iter()
        .filter(|relation| {
            relation
                .get("type")
                .and_then(|v| v.as_str())
                .map(|t| t.eq_ignore_ascii_case("blocks"))
                .unwrap_or(false)
        })
        .map(|relation| BlockerRef {
            id: json_path(relation, &["issue", "id"])
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            identifier: json_path(relation, &["issue", "identifier"])
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            state: json_path(relation, &["issue", "state", "name"])
                .and_then(|v| v.as_str())
                .map(str::to_owned),
        })
        .filter(|b| !b.is_empty())
        .collect()
}

/// Whether a blocker's state name means it no longer blocks.
///
/// Linear teams rename states freely, so this matches the conventional finished names and treats
/// anything unrecognized as still blocking.
fn is_finished_state_name(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "done" | "completed" | "canceled" | "cancelled" | "duplicate" | "merged" | "released"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(pairs: &[(&str, Json)]) -> JsonMap<String, Json> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    fn adapter() -> LinearAdapter {
        LinearAdapter::from_provider(&provider(&[
            ("api_key", json!("lin_api_test")),
            ("team_key", json!("MT")),
        ]))
        .unwrap()
    }

    #[test]
    fn empty_api_key_is_a_missing_secret() {
        // The config layer resolves an unset `$VAR` to "", which must read as missing.
        let err = LinearAdapter::from_provider(&provider(&[("api_key", json!(""))])).unwrap_err();
        assert_eq!(err.category(), "missing_tracker_secret");
    }

    #[test]
    fn invalid_page_size_is_rejected() {
        let err = LinearAdapter::from_provider(&provider(&[
            ("api_key", json!("k")),
            ("page_size", json!(1000)),
        ]))
        .unwrap_err();
        assert_eq!(err.category(), "invalid_tracker_config");
    }

    #[test]
    fn scope_filter_combines_selectors() {
        let filter = adapter().scope_filter(vec![("state", json!({"name": {"in": ["Todo"]}}))]);
        assert_eq!(filter["team"]["key"]["eq"], json!("MT"));
        assert_eq!(filter["state"]["name"]["in"], json!(["Todo"]));
    }

    fn node() -> Json {
        json!({
            "id": "uuid-1",
            "identifier": "MT-649",
            "title": "Fix the flaky test",
            "description": "It fails on CI.",
            "priority": 2,
            "branchName": "mt-649-fix",
            "url": "https://linear.app/x/issue/MT-649",
            "createdAt": "2026-02-24T20:10:12.000Z",
            "updatedAt": "2026-02-24T20:14:59.000Z",
            "state": {"id": "state-1", "name": "In Progress", "type": "started"},
            "team": {"id": "team-1", "key": "MT"},
            "assignee": {"id": "user-1"},
            "labels": {"nodes": [{"name": "Ready"}, {"name": "auto"}]},
            "inverseRelations": {"nodes": []}
        })
    }

    #[test]
    fn maps_a_node_into_a_normalized_issue() {
        let issue = adapter().node_to_issue(&node()).unwrap();
        assert_eq!(issue.id, "uuid-1");
        assert_eq!(issue.identifier, "MT-649");
        assert_eq!(issue.state, "In Progress");
        assert_eq!(issue.labels, vec!["ready", "auto"]);
        assert_eq!(issue.priority, Some(2));
        assert!(issue.dispatchable);
        assert!(issue.created_at.is_some());
        let native = issue.native_ref.unwrap();
        assert_eq!(native["team_id"], json!("team-1"));
        assert_eq!(native["state_id"], json!("state-1"));
    }

    #[test]
    fn open_blockers_make_an_issue_undispatchable() {
        let mut n = node();
        n["inverseRelations"]["nodes"] = json!([{
            "type": "blocks",
            "issue": {"id": "uuid-0", "identifier": "MT-1", "state": {"name": "In Progress"}}
        }]);
        let issue = adapter().node_to_issue(&n).unwrap();
        assert!(!issue.dispatchable);
        assert_eq!(issue.blocked_by.len(), 1);
        assert_eq!(issue.blocked_by[0].identifier.as_deref(), Some("MT-1"));
    }

    #[test]
    fn finished_blockers_do_not_block() {
        let mut n = node();
        n["inverseRelations"]["nodes"] = json!([{
            "type": "blocks",
            "issue": {"id": "uuid-0", "identifier": "MT-1", "state": {"name": "Done"}}
        }]);
        let issue = adapter().node_to_issue(&n).unwrap();
        assert!(issue.dispatchable);
    }

    #[test]
    fn require_assignee_gates_dispatchability() {
        let strict = LinearAdapter::from_provider(&provider(&[
            ("api_key", json!("k")),
            ("require_assignee", json!(true)),
        ]))
        .unwrap();
        let mut n = node();
        n["assignee"] = Json::Null;
        assert!(!strict.node_to_issue(&n).unwrap().dispatchable);
        assert!(strict.node_to_issue(&node()).unwrap().dispatchable);
    }

    #[test]
    fn missing_required_field_makes_a_record_malformed() {
        let mut n = node();
        n["state"] = Json::Null;
        assert!(adapter().node_to_issue(&n).is_err());
    }

    #[tokio::test]
    async fn empty_inputs_short_circuit_without_a_request() {
        // The endpoint is unroutable, so any real request would fail.
        let adapter = LinearAdapter::from_provider(&provider(&[
            ("api_key", json!("k")),
            ("endpoint", json!("http://127.0.0.1:1/graphql")),
        ]))
        .unwrap();
        assert!(adapter
            .fetch_issues_by_states(&[])
            .await
            .unwrap()
            .is_empty());
        assert!(adapter.fetch_issues_by_ids(&[]).await.unwrap().is_empty());
    }

    #[test]
    fn advertises_scoped_tools_and_declares_its_secret() {
        let a = adapter();
        let names: Vec<String> = a.agent_tool_specs().into_iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            vec![
                "linear_get_issue",
                "linear_add_comment",
                "linear_update_issue_state"
            ]
        );
        assert_eq!(a.secret_environment_names(), vec![API_KEY_ENV.to_string()]);
    }
}
