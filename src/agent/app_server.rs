//! Codex app-server client (SPEC.md section 10).
//!
//! The app-server is launched through the POSIX launcher shell inside the per-issue workspace and
//! speaks JSON-RPC over newline-delimited stdio. The targeted Codex app-server protocol is the
//! source of truth for message shapes; this module owns Symphony's side of the contract: workspace
//! selection, session lifecycle, continuation handling, approval policy and observability
//! extraction.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::timeout;

use crate::agent::events::{AgentEvent, AgentEventKind};
use crate::config::CodexConfig;
use crate::error::AgentError;
use crate::model::{session_id, Issue};
use crate::tracker::{ToolContext, ToolResult, ToolSpec, TrackerAdapter};
use crate::util::{single_line, truncate_for_log, Cancel};
use crate::{shell, workspace};

/// RECOMMENDED buffering ceiling for one protocol line (SPEC.md section 10.1).
const MAX_LINE_BYTES: usize = 10 * 1024 * 1024;

/// Callback used to forward runtime events to the orchestrator.
pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Everything the client needs to launch and drive one session.
pub struct SessionOptions {
    /// Effective `codex` configuration for this session.
    pub codex: CodexConfig,
    /// Absolute per-issue workspace path; also the agent's `cwd`.
    pub workspace_path: PathBuf,
    /// Workspace root, used to re-check the containment invariant before launch.
    pub workspace_root: PathBuf,
    /// Adapter bound to this session for provider-native tool execution.
    ///
    /// Bound once at startup: a workflow reload must never make an in-flight session advertise one
    /// provider and execute another (SPEC.md section 10.5).
    pub adapter: Arc<dyn TrackerAdapter>,
    /// Where runtime events are delivered.
    pub on_event: EventSink,
}

/// Result of one streamed turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    /// The turn identity assigned by the app-server.
    pub turn_id: String,
    /// `<thread_id>-<turn_id>`.
    pub session_id: String,
}

/// A live app-server subprocess with an established thread.
pub struct AppServerSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pid: Option<String>,
    thread_id: String,
    latest_session_id: Option<String>,
    next_request_id: i64,
    turn_count: u32,
    options: SessionOptions,
    tool_specs: Vec<ToolSpec>,
}

impl std::fmt::Debug for AppServerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppServerSession")
            .field("pid", &self.pid)
            .field("thread_id", &self.thread_id)
            .field("turn_count", &self.turn_count)
            .field("workspace_path", &self.options.workspace_path)
            .finish_non_exhaustive()
    }
}

impl AppServerSession {
    /// Launch the app-server and create a thread rooted at the workspace.
    ///
    /// Enforces both safety invariants from SPEC.md section 9.5 before any process is spawned.
    pub async fn start(options: SessionOptions) -> Result<Self, AgentError> {
        let workspace_path = options.workspace_path.clone();

        // Invariant 2: the workspace must be inside the configured root.
        workspace::assert_inside_root(&options.workspace_root, &workspace_path).map_err(|e| {
            AgentError::InvalidWorkspaceCwd {
                message: e.to_string(),
            }
        })?;
        if !workspace_path.is_dir() {
            return Err(AgentError::InvalidWorkspaceCwd {
                message: format!(
                    "workspace {} does not exist or is not a directory",
                    workspace_path.display()
                ),
            });
        }

        let launcher = shell::resolve().ok_or_else(|| AgentError::CodexNotFound {
            message: "no launcher shell (bash/sh) is available on this host".into(),
        })?;

        let secret_env = options.adapter.secret_environment_names();
        let mut command = shell::command(
            &launcher,
            &options.codex.command,
            &workspace_path,
            &secret_env,
        );
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Invariant 1: the agent's cwd is the per-issue workspace path.
        let requested_cwd = command
            .as_std()
            .get_current_dir()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        workspace::assert_cwd_is_workspace(&workspace_path, &requested_cwd).map_err(|e| {
            AgentError::InvalidWorkspaceCwd {
                message: e.to_string(),
            }
        })?;

        let mut child = command.spawn().map_err(|e| AgentError::CodexNotFound {
            message: format!(
                "could not launch `{}` via {}: {e}",
                options.codex.command,
                launcher.describe()
            ),
        })?;

        let pid = child.id().map(|id| id.to_string());
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::CodexNotFound {
                message: "app-server stdin was not available".into(),
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::CodexNotFound {
                message: "app-server stdout was not available".into(),
            })?;

        // Diagnostics stay strictly separate from the protocol stream (SPEC.md section 10.3).
        if let Some(stderr) = child.stderr.take() {
            let pid_for_log = pid.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    tracing::debug!(
                        codex_app_server_pid = pid_for_log.as_deref().unwrap_or("unknown"),
                        "codex stderr: {}",
                        truncate_for_log(&line, 500)
                    );
                }
            });
        }

        let tool_specs = options.adapter.agent_tool_specs();

        let mut session = Self {
            child,
            stdin,
            stdout: BufReader::with_capacity(64 * 1024, stdout),
            pid,
            thread_id: String::new(),
            latest_session_id: None,
            next_request_id: 1,
            turn_count: 0,
            options,
            tool_specs,
        };

        match session.handshake().await {
            Ok(thread_id) => {
                session.thread_id = thread_id;
                Ok(session)
            }
            Err(e) => {
                session.emit(AgentEvent::message(
                    AgentEventKind::StartupFailed,
                    session.pid.clone(),
                    None,
                    e.to_string(),
                ));
                shell::kill_tree(&mut session.child).await;
                Err(e)
            }
        }
    }

    /// `initialize` -> `initialized` -> `thread/start`.
    async fn handshake(&mut self) -> Result<String, AgentError> {
        let initialize_id = self.take_request_id();
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": initialize_id,
            "method": "initialize",
            "params": {
                "capabilities": { "experimentalApi": true },
                "clientInfo": {
                    "name": crate::CLIENT_NAME,
                    "title": crate::CLIENT_TITLE,
                    "version": crate::CLIENT_VERSION
                }
            }
        }))
        .await?;
        self.await_response(initialize_id).await?;

        self.send(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))
            .await?;

        let thread_id = self.take_request_id();
        let mut params = json!({
            "cwd": self.options.workspace_path.to_string_lossy(),
            "approvalPolicy": self.options.codex.approval_policy,
            "sandbox": self.options.codex.thread_sandbox,
        });
        if !self.tool_specs.is_empty() {
            params["dynamicTools"] = serde_json::to_value(&self.tool_specs).unwrap_or(Json::Null);
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": thread_id,
            "method": "thread/start",
            "params": params
        }))
        .await?;

        let result = self.await_response(thread_id).await?;
        extract_id(&result, "thread").ok_or_else(|| AgentError::ResponseError {
            message: format!(
                "thread/start returned no thread id: {}",
                truncate_for_log(&result.to_string(), 300)
            ),
        })
    }

    /// Opaque thread identity reused by every continuation turn in this session.
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// Number of turns started within this worker lifetime.
    pub fn turn_count(&self) -> u32 {
        self.turn_count
    }

    /// OS process ID of the app-server subprocess, when known.
    pub fn pid(&self) -> Option<&str> {
        self.pid.as_deref()
    }

    /// Start a turn and stream it to completion.
    ///
    /// The first turn carries the rendered issue prompt; continuation turns send only continuation
    /// guidance on the same live thread (SPEC.md sections 7.1 and 10.2).
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        issue: &Issue,
        cancel: &mut Cancel,
    ) -> Result<TurnOutcome, AgentError> {
        let request_id = self.take_request_id();
        let mut params = json!({
            "threadId": self.thread_id,
            "cwd": self.options.workspace_path.to_string_lossy(),
            "input": [{ "type": "text", "text": prompt }],
            "title": format!("{}: {}", issue.identifier, issue.title),
            "approvalPolicy": self.options.codex.approval_policy,
        });
        if let Some(policy) = &self.options.codex.turn_sandbox_policy {
            params["sandboxPolicy"] = policy.clone();
        }

        self.send(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "turn/start",
            "params": params
        }))
        .await?;

        let result = self.await_response(request_id).await?;
        let turn_id = extract_id(&result, "turn").ok_or_else(|| AgentError::ResponseError {
            message: format!(
                "turn/start returned no turn id: {}",
                truncate_for_log(&result.to_string(), 300)
            ),
        })?;

        self.turn_count += 1;
        let sid = session_id(&self.thread_id, &turn_id);
        self.latest_session_id = Some(sid.clone());

        let kind = if self.turn_count == 1 {
            AgentEventKind::SessionStarted
        } else {
            AgentEventKind::TurnStarted
        };
        self.emit(AgentEvent::message(
            kind,
            self.pid.clone(),
            Some(sid.clone()),
            format!("turn {} started for {}", self.turn_count, issue.identifier),
        ));

        self.stream_turn(issue, cancel).await?;

        Ok(TurnOutcome {
            turn_id,
            session_id: sid,
        })
    }

    /// Consume app-server messages until the active turn terminates.
    async fn stream_turn(&mut self, issue: &Issue, cancel: &mut Cancel) -> Result<(), AgentError> {
        let turn_timeout = Duration::from_millis(self.options.codex.turn_timeout_ms);

        loop {
            // Each app-server output resets the silence window, so the timeout wraps one read.
            let message = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(AgentError::Cancelled {
                        message: "run cancelled by the orchestrator".into(),
                    });
                }
                read = self.read_message(turn_timeout) => read?,
            };

            let method = message
                .get("method")
                .and_then(|m| m.as_str())
                .unwrap_or_default()
                .to_string();

            match method.as_str() {
                "turn/completed" => {
                    self.emit_payload(AgentEventKind::TurnCompleted, &message);
                    return Ok(());
                }
                "turn/failed" => {
                    self.emit_payload(AgentEventKind::TurnFailed, &message);
                    return Err(AgentError::TurnFailed {
                        message: describe(&message),
                    });
                }
                "turn/cancelled" => {
                    self.emit_payload(AgentEventKind::TurnCancelled, &message);
                    return Err(AgentError::TurnCancelled {
                        message: describe(&message),
                    });
                }
                _ => {}
            }

            if let Some(outcome) = self.handle_inbound(&method, &message, issue).await? {
                return Err(outcome);
            }
        }
    }

    /// Handle a non-terminal app-server message.
    ///
    /// Returns `Ok(Some(err))` when the message ends the turn, `Ok(None)` to keep streaming.
    async fn handle_inbound(
        &mut self,
        method: &str,
        message: &Json,
        issue: &Issue,
    ) -> Result<Option<AgentError>, AgentError> {
        let request_id = message.get("id").cloned().filter(|v| !v.is_null());

        match method {
            // Command execution and file-change approvals. The decision token differs between
            // app-server generations, so each method carries the one it expects.
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                self.answer_approval(request_id, message, "acceptForSession")
                    .await
            }
            "execCommandApproval" | "applyPatchApproval" => {
                self.answer_approval(request_id, message, "approved_for_session")
                    .await
            }

            "item/tool/call" => {
                self.execute_tool_call(request_id, message, issue).await?;
                Ok(None)
            }

            "item/tool/requestUserInput" => self.answer_user_input(request_id, message).await,

            _ => {
                if needs_input(method, message) {
                    self.emit_payload(AgentEventKind::TurnInputRequired, message);
                    return Ok(Some(AgentError::TurnInputRequired {
                        message: describe(message),
                    }));
                }
                let kind = if method.is_empty() {
                    AgentEventKind::OtherMessage
                } else {
                    AgentEventKind::Notification
                };
                self.emit_payload(kind, message);
                Ok(None)
            }
        }
    }

    /// Auto-approve or fail an approval request according to the documented policy.
    async fn answer_approval(
        &mut self,
        request_id: Option<Json>,
        message: &Json,
        decision: &str,
    ) -> Result<Option<AgentError>, AgentError> {
        if !self.options.codex.auto_approve {
            // A run must never stall waiting for an operator (SPEC.md section 10.5), so an
            // approval request fails the turn loudly instead.
            self.emit_payload(AgentEventKind::ApprovalRequired, message);
            return Ok(Some(AgentError::TurnFailed {
                message: format!(
                    "the agent requested approval but `codex.auto_approve` is disabled: {}",
                    describe(message)
                ),
            }));
        }

        if let Some(id) = request_id {
            self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": { "decision": decision } }))
                .await?;
        }
        self.emit_payload(AgentEventKind::ApprovalAutoApproved, message);
        Ok(None)
    }

    /// Answer an approval-shaped user-input request, or fail the turn.
    async fn answer_user_input(
        &mut self,
        request_id: Option<Json>,
        message: &Json,
    ) -> Result<Option<AgentError>, AgentError> {
        let answers = self
            .options
            .codex
            .auto_approve
            .then(|| approval_answers(message))
            .flatten();

        match (answers, request_id) {
            (Some(answers), Some(id)) => {
                self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": { "answers": answers } }))
                    .await?;
                self.emit_payload(AgentEventKind::ApprovalAutoApproved, message);
                Ok(None)
            }
            _ => {
                self.emit_payload(AgentEventKind::TurnInputRequired, message);
                Ok(Some(AgentError::TurnInputRequired {
                    message: describe(message),
                }))
            }
        }
    }

    /// Execute a dynamic tool call host-side and answer the app-server.
    ///
    /// Unsupported names still get a structured failure so the session never stalls.
    async fn execute_tool_call(
        &mut self,
        request_id: Option<Json>,
        message: &Json,
        issue: &Issue,
    ) -> Result<(), AgentError> {
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        let name = ["name", "toolName", "tool"]
            .iter()
            .find_map(|k| params.get(*k).and_then(|v| v.as_str()))
            .unwrap_or_default()
            .to_string();
        let arguments = ["arguments", "input", "args"]
            .iter()
            .find_map(|k| params.get(*k))
            .cloned()
            .map(parse_arguments)
            .unwrap_or_else(|| json!({}));

        let advertised = self.tool_specs.iter().any(|spec| spec.name == name);
        let result = if name.is_empty() || !advertised {
            ToolResult::unsupported(if name.is_empty() { "<unnamed>" } else { &name })
        } else {
            let context = ToolContext {
                issue: issue.clone(),
            };
            self.options
                .adapter
                .execute_agent_tool(&name, &arguments, &context)
                .await
        };

        if let Some(id) = request_id {
            let mut payload = json!({
                "success": result.success,
                "output": result.output,
                "contentItems": [{ "type": "inputText", "text": result.output }],
            });
            if let Some(data) = &result.data {
                payload["data"] = data.clone();
            }
            self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": payload }))
                .await?;
        }

        let kind = match (result.success, advertised) {
            (true, _) => AgentEventKind::ToolCallCompleted,
            (false, false) => AgentEventKind::UnsupportedToolCall,
            (false, true) => AgentEventKind::ToolCallFailed,
        };
        self.emit(AgentEvent::message(
            kind,
            self.pid.clone(),
            self.latest_session_id.clone(),
            format!("tool `{name}`: {}", result.output),
        ));
        Ok(())
    }

    /// Wait for the response to `request_id`, forwarding anything else as an event.
    async fn await_response(&mut self, request_id: i64) -> Result<Json, AgentError> {
        let read_timeout = Duration::from_millis(self.options.codex.read_timeout_ms);
        loop {
            let message = self.read_message(read_timeout).await.map_err(|e| match e {
                AgentError::TurnTimeout { .. } => AgentError::ResponseTimeout {
                    message: format!(
                        "no response to request {request_id} within {}ms",
                        self.options.codex.read_timeout_ms
                    ),
                },
                other => other,
            })?;

            let matches = message
                .get("id")
                .and_then(|id| id.as_i64())
                .map(|id| id == request_id)
                .unwrap_or(false);

            if !matches {
                let method = message.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let kind = if method.is_empty() {
                    AgentEventKind::OtherMessage
                } else {
                    AgentEventKind::Notification
                };
                self.emit_payload(kind, &message);
                continue;
            }

            if let Some(error) = message.get("error").filter(|e| !e.is_null()) {
                return Err(AgentError::ResponseError {
                    message: truncate_for_log(&single_line(&error.to_string()), 300),
                });
            }
            return Ok(message.get("result").cloned().unwrap_or(Json::Null));
        }
    }

    /// Read one JSON message, skipping lines that are not valid JSON.
    async fn read_message(&mut self, silence_timeout: Duration) -> Result<Json, AgentError> {
        loop {
            let mut line = String::new();
            let read = timeout(silence_timeout, self.stdout.read_line(&mut line)).await;

            let bytes = match read {
                Err(_) => {
                    return Err(AgentError::TurnTimeout {
                        message: format!(
                            "no app-server output for {}ms",
                            silence_timeout.as_millis()
                        ),
                    })
                }
                Ok(Err(e)) => {
                    return Err(AgentError::PortExit {
                        message: format!("app-server stdout read failed: {e}"),
                    })
                }
                Ok(Ok(bytes)) => bytes,
            };

            if bytes == 0 {
                let status = self.child.try_wait().ok().flatten();
                return Err(AgentError::PortExit {
                    message: match status {
                        Some(status) => format!("app-server exited with {status}"),
                        None => "app-server closed stdout".into(),
                    },
                });
            }

            if bytes > MAX_LINE_BYTES {
                return Err(AgentError::ResponseError {
                    message: format!("app-server line exceeded {MAX_LINE_BYTES} bytes"),
                });
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            match serde_json::from_str::<Json>(trimmed) {
                Ok(value) => return Ok(value),
                Err(_) => {
                    // Non-protocol chatter on stdout is reported but must not kill the session.
                    self.emit(AgentEvent::message(
                        AgentEventKind::Malformed,
                        self.pid.clone(),
                        self.latest_session_id.clone(),
                        truncate_for_log(trimmed, 200),
                    ));
                }
            }
        }
    }

    /// Write one newline-delimited JSON message to the app-server.
    async fn send(&mut self, message: &Json) -> Result<(), AgentError> {
        let mut line = serde_json::to_string(message).map_err(|e| AgentError::ResponseError {
            message: format!("could not encode outgoing message: {e}"),
        })?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| AgentError::PortExit {
                message: format!("could not write to app-server stdin: {e}"),
            })?;
        self.stdin.flush().await.map_err(|e| AgentError::PortExit {
            message: format!("could not flush app-server stdin: {e}"),
        })
    }

    /// Terminate the subprocess and everything it spawned. Safe to call more than once.
    pub async fn stop(mut self) {
        let _ = self.stdin.shutdown().await;
        shell::kill_tree(&mut self.child).await;
    }

    fn take_request_id(&mut self) -> i64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn emit(&self, event: AgentEvent) {
        (self.options.on_event)(event);
    }

    fn emit_payload(&self, kind: AgentEventKind, payload: &Json) {
        self.emit(AgentEvent::from_payload(
            kind,
            self.pid.clone(),
            self.latest_session_id.clone(),
            Some(payload),
        ));
    }
}

/// Pull `{"<key>": {"id": ...}}` or a bare `{"<key>Id": ...}` out of a response result.
fn extract_id(result: &Json, key: &str) -> Option<String> {
    if let Some(id) = result
        .get(key)
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_str())
    {
        return Some(id.to_string());
    }
    for candidate in [format!("{key}Id"), format!("{key}_id"), "id".to_string()] {
        if let Some(id) = result.get(&candidate).and_then(|v| v.as_str()) {
            return Some(id.to_string());
        }
    }
    None
}

/// Tool arguments arrive either as an object or as a JSON-encoded string.
fn parse_arguments(value: Json) -> Json {
    match value {
        Json::String(s) => serde_json::from_str(&s).unwrap_or(Json::String(s)),
        other => other,
    }
}

/// Short description of a protocol payload for error messages.
fn describe(message: &Json) -> String {
    let params = message.get("params").unwrap_or(message);
    truncate_for_log(&single_line(&params.to_string()), 300)
}

/// Whether a message means the agent is blocked on operator input.
pub fn needs_input(method: &str, payload: &Json) -> bool {
    if method == "mcpServer/elicitation/request" {
        return true;
    }
    if !method.starts_with("turn/") {
        return false;
    }
    const INPUT_METHODS: &[&str] = &[
        "turn/input_required",
        "turn/needs_input",
        "turn/need_input",
        "turn/request_input",
        "turn/request_response",
        "turn/provide_input",
        "turn/approval_required",
    ];
    if INPUT_METHODS.contains(&method) {
        return true;
    }
    [Some(payload), payload.get("params")]
        .into_iter()
        .flatten()
        .any(has_input_required_flag)
}

fn has_input_required_flag(value: &Json) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    for key in [
        "requiresInput",
        "needsInput",
        "input_required",
        "inputRequired",
    ] {
        if map.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
            return true;
        }
    }
    matches!(
        map.get("type").and_then(|v| v.as_str()),
        Some("input_required") | Some("needs_input")
    )
}

/// Build auto-answers for an approval-shaped `item/tool/requestUserInput` payload.
///
/// Only questions the app-server marks as tool-call approvals are answered; anything else is a
/// genuine request for operator input and must fail the turn.
fn approval_answers(message: &Json) -> Option<Json> {
    let questions = message
        .get("params")
        .and_then(|p| p.get("questions"))
        .and_then(|q| q.as_array())?;

    let mut answers = serde_json::Map::new();
    for question in questions {
        let id = question.get("id").and_then(|v| v.as_str())?;
        if !id.starts_with("mcp_tool_call_approval_") {
            return None;
        }
        let options = question.get("options").and_then(|v| v.as_array())?;
        let label = pick_approval_label(options)?;
        answers.insert(id.to_string(), json!({ "answers": [label] }));
    }

    (!answers.is_empty()).then_some(Json::Object(answers))
}

/// Choose the most session-scoped approval option available.
fn pick_approval_label(options: &[Json]) -> Option<String> {
    let labels: Vec<&str> = options
        .iter()
        .filter_map(|o| o.get("label").and_then(|v| v.as_str()))
        .collect();

    labels
        .iter()
        .find(|l| **l == "Approve this Session")
        .or_else(|| labels.iter().find(|l| **l == "Approve Once"))
        .or_else(|| {
            labels.iter().find(|l| {
                let normalized = l.trim().to_lowercase();
                normalized.starts_with("approve") || normalized.starts_with("allow")
            })
        })
        .map(|l| (*l).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_thread_and_turn_ids_from_several_shapes() {
        assert_eq!(
            extract_id(&json!({"thread": {"id": "t1"}}), "thread").as_deref(),
            Some("t1")
        );
        assert_eq!(
            extract_id(&json!({"turnId": "u2"}), "turn").as_deref(),
            Some("u2")
        );
        assert_eq!(
            extract_id(&json!({"id": "u3"}), "turn").as_deref(),
            Some("u3")
        );
        assert!(extract_id(&json!({"other": 1}), "turn").is_none());
    }

    #[test]
    fn detects_input_required_methods_and_flags() {
        assert!(needs_input("mcpServer/elicitation/request", &json!({})));
        assert!(needs_input("turn/needs_input", &json!({})));
        assert!(needs_input(
            "turn/anything",
            &json!({"params": {"requiresInput": true}})
        ));
        assert!(needs_input(
            "turn/anything",
            &json!({"type": "input_required"})
        ));
        assert!(!needs_input("turn/completed", &json!({})));
        assert!(!needs_input(
            "item/updated",
            &json!({"params": {"requiresInput": true}})
        ));
    }

    #[test]
    fn approval_answers_only_cover_tool_call_approvals() {
        let approval = json!({"params": {"questions": [{
            "id": "mcp_tool_call_approval_1",
            "options": [{"label": "Reject"}, {"label": "Approve this Session"}]
        }]}});
        let answers = approval_answers(&approval).unwrap();
        assert_eq!(
            answers["mcp_tool_call_approval_1"]["answers"][0],
            json!("Approve this Session")
        );

        let genuine = json!({"params": {"questions": [{
            "id": "which_database",
            "options": [{"label": "postgres"}]
        }]}});
        assert!(approval_answers(&genuine).is_none());
    }

    #[test]
    fn approval_label_falls_back_through_preference_order() {
        assert_eq!(
            pick_approval_label(&[json!({"label": "Approve Once"}), json!({"label": "No"})])
                .as_deref(),
            Some("Approve Once")
        );
        assert_eq!(
            pick_approval_label(&[json!({"label": "Allow always"})]).as_deref(),
            Some("Allow always")
        );
        assert!(pick_approval_label(&[json!({"label": "Deny"})]).is_none());
    }

    #[test]
    fn tool_arguments_accept_objects_and_encoded_strings() {
        assert_eq!(parse_arguments(json!({"body": "hi"}))["body"], json!("hi"));
        assert_eq!(
            parse_arguments(json!("{\"body\":\"hi\"}"))["body"],
            json!("hi")
        );
    }
}
