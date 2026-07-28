//! Claude Code backend (extension).
//!
//! Drives the Claude Code CLI in headless mode:
//!
//! ```text
//! claude -p --output-format stream-json --input-format stream-json --verbose
//! ```
//!
//! That gives the same shape the Codex app-server provides and SPEC.md section 10 assumes: one
//! long-lived subprocess rooted in the per-issue workspace, a stable thread identity, and turns
//! driven one at a time over stdio. Each turn is a user message written to stdin; the process
//! streams newline-delimited JSON back and ends the turn with a `result` event, keeping its
//! conversation state for the next continuation turn.
//!
//! Two deliberate differences from the Codex backend:
//!
//! * `claude.command` is a program, not a shell command line -- Symphony builds the argument list,
//!   so there is no shell quoting to get wrong and killing the session kills the agent directly.
//! * Claude Code reports **per-turn** usage, while the Codex protocol reports cumulative thread
//!   totals. This backend accumulates locally and emits absolute totals, so the orchestrator's
//!   delta accounting (SPEC.md section 13.5) works unchanged for both.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use crate::agent::bridge::{ToolBridge, BRIDGE_TOKEN_ENV, BRIDGE_URL_ENV};
use crate::agent::events::{AgentEvent, AgentEventKind, TokenUsage};
use crate::agent::{AgentSession, SessionOptions, TurnOutcome};
use crate::error::AgentError;
use crate::model::{session_id, Issue, TokenCounts};
use crate::util::{single_line, truncate_for_log, Cancel};
use crate::workspace;

/// RECOMMENDED buffering ceiling for one protocol line (SPEC.md section 10.1).
const MAX_LINE_BYTES: usize = 10 * 1024 * 1024;
/// Name the tracker MCP server is registered under.
const TRACKER_MCP_SERVER: &str = "symphony-tracker";

/// A live Claude Code session.
pub struct ClaudeCodeSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    pid: Option<String>,
    /// Session identity Symphony assigned via `--session-id`, reused by every turn.
    thread_id: String,
    latest_session_id: Option<String>,
    turn_count: u32,
    /// Running absolute totals, so events match the cumulative contract the orchestrator expects.
    totals: TokenCounts,
    /// Cumulative USD spend reported by the CLI.
    cost_usd: f64,
    options: SessionOptions,
    /// Kept alive for the session; dropping it stops the loopback tool endpoint.
    bridge: Option<ToolBridge>,
}

impl std::fmt::Debug for ClaudeCodeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeCodeSession")
            .field("pid", &self.pid)
            .field("thread_id", &self.thread_id)
            .field("turn_count", &self.turn_count)
            .field("workspace_path", &self.options.workspace_path)
            .finish_non_exhaustive()
    }
}

impl ClaudeCodeSession {
    /// Launch Claude Code in the per-issue workspace.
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

        let claude = options.config.claude.clone();

        // Symphony owns the thread identity, so it is known before the first turn rather than
        // being discovered from the first `system/init` event.
        let thread_id = uuid::Uuid::new_v4().to_string();

        // Start the tool bridge before the agent, so the MCP server can reach it immediately.
        let bridge = if claude.expose_tracker_tools
            && !options.adapter.agent_tool_specs().is_empty()
        {
            match ToolBridge::start(Arc::clone(&options.adapter), options.issue.clone()).await {
                Ok(bridge) => Some(bridge),
                Err(e) => {
                    // A missing tool bridge degrades capability but must not block the run.
                    tracing::warn!(
                        outcome = "degraded",
                        reason = %e,
                        "tracker tool bridge unavailable; continuing without provider-native tools"
                    );
                    None
                }
            }
        } else {
            None
        };

        let mut command = Command::new(&claude.command);
        command
            .arg("-p")
            .args(["--output-format", "stream-json"])
            .args(["--input-format", "stream-json"])
            .arg("--verbose")
            .args(["--session-id", &thread_id])
            .args(["--permission-mode", &claude.permission_mode])
            .current_dir(&workspace_path);

        if let Some(model) = &claude.model {
            command.args(["--model", model]);
        }
        if let Some(effort) = &claude.effort {
            command.args(["--effort", effort]);
        }
        if let Some(tools) = &claude.tools {
            // An empty list is meaningful: `--tools ""` disables the built-in tool set.
            command.args(["--tools", &tools.join(",")]);
        }
        if !claude.allowed_tools.is_empty() {
            command.arg("--allowedTools").args(&claude.allowed_tools);
        }
        if !claude.disallowed_tools.is_empty() {
            command
                .arg("--disallowedTools")
                .args(&claude.disallowed_tools);
        }
        if let Some(prompt) = &claude.append_system_prompt {
            command.args(["--append-system-prompt", prompt]);
        }
        for dir in &claude.add_dirs {
            command.args(["--add-dir", dir]);
        }
        if let Some(settings) = &claude.settings {
            command.args(["--settings", settings]);
        }
        if let Some(budget) = claude.max_budget_usd {
            command.args(["--max-budget-usd", &budget.to_string()]);
        }

        let mcp_configs = build_mcp_configs(&claude.mcp_config, bridge.as_ref());
        for config in &mcp_configs {
            command.args(["--mcp-config", config]);
        }
        if claude.strict_mcp_config {
            command.arg("--strict-mcp-config");
        }
        if claude.no_session_persistence {
            command.arg("--no-session-persistence");
        }
        if claude.bare {
            command.arg("--bare");
        }
        for arg in &claude.extra_args {
            command.arg(arg);
        }

        // Adapter secrets never reach the agent: the bridge executes tracker tools host-side.
        for name in options.adapter.secret_environment_names() {
            command.env_remove(name);
        }
        for name in inherited_session_vars() {
            command.env_remove(name);
        }
        for (key, value) in &claude.env {
            command.env(key, value);
        }
        if let Some(bridge) = &bridge {
            command.env(BRIDGE_URL_ENV, bridge.url());
            command.env(BRIDGE_TOKEN_ENV, &bridge.token);
        }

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
            message: format!("could not launch `{}`: {e}", claude.command),
        })?;

        let pid = child.id().map(|id| id.to_string());
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::CodexNotFound {
                message: "claude stdin was not available".into(),
            })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::CodexNotFound {
                message: "claude stdout was not available".into(),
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
                        agent_pid = pid_for_log.as_deref().unwrap_or("unknown"),
                        "claude stderr: {}",
                        truncate_for_log(&line, 500)
                    );
                }
            });
        }

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::with_capacity(64 * 1024, stdout),
            pid,
            thread_id,
            latest_session_id: None,
            turn_count: 0,
            totals: TokenCounts::default(),
            cost_usd: 0.0,
            options,
            bridge,
        })
    }

    /// Send one user message and consume the stream until the turn's `result` event.
    async fn start_turn(
        &mut self,
        prompt: &str,
        issue: &Issue,
        cancel: &mut Cancel,
    ) -> Result<TurnOutcome, AgentError> {
        // Tool calls act on the snapshot the worker most recently observed.
        if let Some(bridge) = &self.bridge {
            bridge.set_issue(issue.clone()).await;
        }

        self.turn_count += 1;
        let turn_id = format!("turn-{}", self.turn_count);
        let sid = session_id(&self.thread_id, &turn_id);
        self.latest_session_id = Some(sid.clone());

        let message = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{ "type": "text", "text": prompt }],
            }
        });
        self.send(&message).await?;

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

        self.stream_turn(cancel).await?;

        Ok(TurnOutcome {
            turn_id,
            session_id: sid,
        })
    }

    /// Consume events until the turn terminates.
    async fn stream_turn(&mut self, cancel: &mut Cancel) -> Result<(), AgentError> {
        let turn_timeout = Duration::from_millis(self.options.config.claude.turn_timeout_ms);

        loop {
            // Each output resets the silence window, so the timeout wraps a single read.
            let message = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(AgentError::Cancelled {
                        message: "run cancelled by the orchestrator".into(),
                    });
                }
                read = self.read_message(turn_timeout) => read?,
            };

            let kind = message
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();

            match kind.as_str() {
                "result" => return self.finish_turn(&message),

                "rate_limit_event" => {
                    let rate_limits = message.get("rate_limit_info").cloned();
                    let mut event = AgentEvent::message(
                        AgentEventKind::Notification,
                        self.pid.clone(),
                        self.latest_session_id.clone(),
                        "rate limit update",
                    );
                    event.rate_limits = rate_limits;
                    self.emit(event);
                }

                "system" => {
                    // `system/init` echoes the session id Symphony assigned; anything else is
                    // progress information.
                    self.emit(AgentEvent::message(
                        AgentEventKind::Notification,
                        self.pid.clone(),
                        self.latest_session_id.clone(),
                        describe_system(&message),
                    ));
                }

                "assistant" | "user" => {
                    self.emit(AgentEvent::message(
                        message_event_kind(&message),
                        self.pid.clone(),
                        self.latest_session_id.clone(),
                        describe_message(&message),
                    ));
                }

                "" => self.emit(AgentEvent::message(
                    AgentEventKind::OtherMessage,
                    self.pid.clone(),
                    self.latest_session_id.clone(),
                    truncate_for_log(&single_line(&message.to_string()), 200),
                )),

                other => self.emit(AgentEvent::message(
                    AgentEventKind::Notification,
                    self.pid.clone(),
                    self.latest_session_id.clone(),
                    other.to_string(),
                )),
            }
        }
    }

    /// Convert a `result` event into a turn outcome, folding in usage and cost.
    fn finish_turn(&mut self, message: &Json) -> Result<(), AgentError> {
        let subtype = message
            .get("subtype")
            .and_then(|s| s.as_str())
            .unwrap_or_default();
        let is_error = message
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Per-turn usage is folded into a running total so downstream delta accounting -- which
        // assumes cumulative thread totals -- stays correct.
        if let Some(usage) = message.get("usage") {
            let turn = usage_from_result(usage);
            self.totals.input_tokens += turn.input_tokens;
            self.totals.output_tokens += turn.output_tokens;
            self.totals.total_tokens += turn.total_tokens;
        }
        if let Some(cost) = message.get("total_cost_usd").and_then(|v| v.as_f64()) {
            // The CLI reports cumulative session cost, not a per-turn delta.
            self.cost_usd = cost;
        }

        let denials = message
            .get("permission_denials")
            .and_then(|v| v.as_array())
            .map(|d| d.len())
            .unwrap_or(0);
        if denials > 0 {
            // Not fatal: in headless mode a denied tool is recorded and the agent works around it.
            // Surfacing it keeps the loss of authority visible to operators.
            self.emit(AgentEvent::message(
                AgentEventKind::ApprovalRequired,
                self.pid.clone(),
                self.latest_session_id.clone(),
                format!("{denials} tool call(s) denied by the permission policy"),
            ));
        }

        let mut event = AgentEvent::message(
            if is_error || subtype != "success" {
                AgentEventKind::TurnFailed
            } else {
                AgentEventKind::TurnCompleted
            },
            self.pid.clone(),
            self.latest_session_id.clone(),
            describe_result(message),
        );
        event.usage = Some(TokenUsage {
            input_tokens: Some(self.totals.input_tokens),
            output_tokens: Some(self.totals.output_tokens),
            total_tokens: Some(self.totals.total_tokens),
        });
        event.cost_usd = Some(self.cost_usd);
        self.emit(event);

        if is_error || subtype != "success" {
            return Err(AgentError::TurnFailed {
                message: format!(
                    "claude turn ended with subtype `{subtype}`: {}",
                    describe_result(message)
                ),
            });
        }
        Ok(())
    }

    /// Read one JSON message, skipping lines that are not valid JSON.
    async fn read_message(&mut self, silence_timeout: Duration) -> Result<Json, AgentError> {
        loop {
            let mut line = String::new();
            let read = timeout(silence_timeout, self.stdout.read_line(&mut line)).await;

            let bytes = match read {
                Err(_) => {
                    return Err(AgentError::TurnTimeout {
                        message: format!("no claude output for {}ms", silence_timeout.as_millis()),
                    })
                }
                Ok(Err(e)) => {
                    return Err(AgentError::PortExit {
                        message: format!("claude stdout read failed: {e}"),
                    })
                }
                Ok(Ok(bytes)) => bytes,
            };

            if bytes == 0 {
                let status = self.child.try_wait().ok().flatten();
                return Err(AgentError::PortExit {
                    message: match status {
                        Some(status) => format!("claude exited with {status}"),
                        None => "claude closed stdout".into(),
                    },
                });
            }

            if bytes > MAX_LINE_BYTES {
                return Err(AgentError::ResponseError {
                    message: format!("claude line exceeded {MAX_LINE_BYTES} bytes"),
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

    /// Write one newline-delimited JSON message to the agent.
    async fn send(&mut self, message: &Json) -> Result<(), AgentError> {
        let mut line = serde_json::to_string(message).map_err(|e| AgentError::ResponseError {
            message: format!("could not encode outgoing message: {e}"),
        })?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| AgentError::PortExit {
                message: format!("could not write to claude stdin: {e}"),
            })?;
        self.stdin.flush().await.map_err(|e| AgentError::PortExit {
            message: format!("could not flush claude stdin: {e}"),
        })
    }

    fn emit(&self, event: AgentEvent) {
        (self.options.on_event)(event);
    }
}

#[async_trait::async_trait]
impl AgentSession for ClaudeCodeSession {
    fn thread_id(&self) -> &str {
        &self.thread_id
    }

    fn turn_count(&self) -> u32 {
        self.turn_count
    }

    fn pid(&self) -> Option<String> {
        self.pid.clone()
    }

    async fn run_turn(
        &mut self,
        prompt: &str,
        issue: &Issue,
        cancel: &mut Cancel,
    ) -> Result<TurnOutcome, AgentError> {
        self.start_turn(prompt, issue, cancel).await
    }

    async fn stop(mut self: Box<Self>) {
        if let Some(bridge) = &self.bridge {
            bridge.shutdown();
        }
        // Closing stdin is the documented way to end a headless session; the process exits 0.
        let _ = self.stdin.shutdown().await;
        let _ = timeout(Duration::from_secs(10), self.child.wait()).await;
        crate::shell::kill_tree(&mut self.child).await;
    }
}

/// Build the `--mcp-config` values: operator-provided entries plus the Symphony tracker bridge.
fn build_mcp_configs(operator: &[Json], bridge: Option<&ToolBridge>) -> Vec<String> {
    let mut out: Vec<String> = operator
        .iter()
        .map(|entry| match entry {
            // A bare string is a path to an MCP config file; anything else is inline JSON.
            Json::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect();

    if let Some(bridge) = bridge {
        match mcp_server_path() {
            Ok(exe) => out.push(
                json!({
                    "mcpServers": {
                        TRACKER_MCP_SERVER: {
                            "command": exe,
                            "args": [],
                            "env": {
                                BRIDGE_URL_ENV: bridge.url(),
                                BRIDGE_TOKEN_ENV: bridge.token,
                            }
                        }
                    }
                })
                .to_string(),
            ),
            // Losing the tracker tools is a real capability loss, and the only symptom otherwise
            // is an agent that never updates a ticket. Say so rather than degrading in silence.
            Err(e) => tracing::warn!(
                outcome = "degraded",
                reason = %e,
                "tracker MCP server not found; the agent will run without provider-native tools"
            ),
        }
    }
    out
}

/// Environment variables that describe *another* Claude Code session, which the agent must not
/// inherit.
///
/// When Symphony is started from inside a Claude Code session -- a terminal the app opened, an
/// agent shell, a hook -- its environment carries that session's identity: `CLAUDECODE=1` marks the
/// process as running under Claude Code, and `CLAUDE_CODE_SESSION_ID` / `CLAUDE_CODE_HOST_SESSION_ID`
/// name the session itself. A child that inherits them does not start a fresh session; it presents
/// as the *same* one, and two processes then drive a single session identity concurrently. That is
/// the mechanism behind an interactive session destabilising when Symphony runs beside it.
///
/// Auth is deliberately left alone. `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` and the
/// `ANTHROPIC_*` endpoint settings are how an operator authenticates a headless agent, so they pass
/// through; only session identity and nesting markers are removed. Anything stripped here can be
/// put back deliberately with `claude.env`, which is applied afterwards.
fn inherited_session_vars() -> Vec<String> {
    /// Names that never carry auth and always describe the surrounding session or its config.
    const EXACT: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_PID",
        "CLAUDE_EFFORT",
        "CLAUDE_AGENT_SDK_VERSION",
        "CLAUDE_CONFIG_DIR",
    ];
    /// `CLAUDE_CODE_*` is the session and runtime namespace, minus the credentials it also holds.
    const KEEP: &[&str] = &[
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ];

    let mut names: Vec<String> = EXACT.iter().map(|s| s.to_string()).collect();
    // Match by prefix rather than a fixed list: the set of `CLAUDE_CODE_*` runtime variables grows
    // with the CLI, and inheriting an unrecognised one is exactly the failure this prevents.
    names.extend(
        std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| key.starts_with("CLAUDE_CODE_") && !KEEP.contains(&key.as_str())),
    );
    names.sort();
    names.dedup();
    names
}

/// Locate `symphony-mcp-tracker`, which ships next to the `symphony` binary.
fn mcp_server_path() -> std::io::Result<String> {
    let name = if cfg!(windows) {
        "symphony-mcp-tracker.exe"
    } else {
        "symphony-mcp-tracker"
    };

    if let Ok(explicit) = std::env::var("SYMPHONY_MCP_TRACKER") {
        if !explicit.trim().is_empty() {
            return Ok(explicit);
        }
    }

    let exe = std::env::current_exe()?;
    let candidate = exe.with_file_name(name);
    if candidate.is_file() {
        return Ok(candidate.display().to_string());
    }

    crate::shell::find_executable("symphony-mcp-tracker")
        .map(|p| p.display().to_string())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "symphony-mcp-tracker not found next to the symphony binary or on PATH",
            )
        })
}

/// Sum the token fields Claude Code reports for one turn.
///
/// Cache reads and writes are included in the input total: they are tokens the model processed, and
/// leaving them out would under-report usage by an order of magnitude on cached prompts.
fn usage_from_result(usage: &Json) -> TokenCounts {
    let field = |name: &str| usage.get(name).and_then(|v| v.as_u64()).unwrap_or(0);
    let input = field("input_tokens")
        + field("cache_creation_input_tokens")
        + field("cache_read_input_tokens");
    let output = field("output_tokens");
    TokenCounts {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
    }
}

/// Classify an `assistant` / `user` stream message.
fn message_event_kind(message: &Json) -> AgentEventKind {
    let blocks = message
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array());

    let Some(blocks) = blocks else {
        return AgentEventKind::Notification;
    };

    for block in blocks {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("tool_use") => return AgentEventKind::ToolCallCompleted,
            Some("tool_result") => {
                return if block
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    AgentEventKind::ToolCallFailed
                } else {
                    AgentEventKind::ToolCallCompleted
                }
            }
            _ => {}
        }
    }
    AgentEventKind::Notification
}

/// One-line summary of an `assistant` / `user` stream message.
fn describe_message(message: &Json) -> String {
    let blocks = message
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array());

    let Some(blocks) = blocks else {
        return truncate_for_log(&single_line(&message.to_string()), 200);
    };

    for block in blocks {
        match block.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    if !text.trim().is_empty() {
                        return truncate_for_log(&single_line(text), 300);
                    }
                }
            }
            Some("tool_use") => {
                let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                return format!("tool: {name}");
            }
            Some("tool_result") => return "tool result".to_string(),
            _ => {}
        }
    }
    truncate_for_log(&single_line(&message.to_string()), 200)
}

/// One-line summary of a `system` stream message.
fn describe_system(message: &Json) -> String {
    let subtype = message
        .get("subtype")
        .and_then(|s| s.as_str())
        .unwrap_or("system");
    match subtype {
        "init" => {
            let model = message
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            format!("session initialized (model {model})")
        }
        other => other.to_string(),
    }
}

/// One-line summary of a `result` event.
fn describe_result(message: &Json) -> String {
    if let Some(text) = message.get("result").and_then(|r| r.as_str()) {
        if !text.trim().is_empty() {
            return truncate_for_log(&single_line(text), 300);
        }
    }
    message
        .get("subtype")
        .and_then(|s| s.as_str())
        .unwrap_or("result")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_includes_cache_tokens_in_the_input_total() {
        let usage = json!({
            "input_tokens": 10,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 1000,
            "output_tokens": 7
        });
        let counts = usage_from_result(&usage);
        assert_eq!(counts.input_tokens, 1110);
        assert_eq!(counts.output_tokens, 7);
        assert_eq!(counts.total_tokens, 1117);
    }

    #[test]
    fn missing_usage_fields_default_to_zero() {
        let counts = usage_from_result(&json!({ "output_tokens": 3 }));
        assert_eq!(counts.input_tokens, 0);
        assert_eq!(counts.total_tokens, 3);
    }

    #[test]
    fn classifies_stream_messages() {
        let text = json!({"message": {"content": [{"type": "text", "text": "working"}]}});
        assert_eq!(message_event_kind(&text), AgentEventKind::Notification);
        assert_eq!(describe_message(&text), "working");

        let tool = json!({"message": {"content": [{"type": "tool_use", "name": "Write"}]}});
        assert_eq!(message_event_kind(&tool), AgentEventKind::ToolCallCompleted);
        assert_eq!(describe_message(&tool), "tool: Write");

        let failed = json!({"message": {"content": [{"type": "tool_result", "is_error": true}]}});
        assert_eq!(message_event_kind(&failed), AgentEventKind::ToolCallFailed);
    }

    #[test]
    fn describes_system_and_result_events() {
        assert_eq!(
            describe_system(&json!({"subtype": "init", "model": "claude-opus-5"})),
            "session initialized (model claude-opus-5)"
        );
        assert_eq!(describe_result(&json!({"result": "  done  "})), "done");
        assert_eq!(
            describe_result(&json!({"subtype": "error_max_turns"})),
            "error_max_turns"
        );
    }

    #[test]
    fn operator_mcp_entries_are_passed_through_verbatim() {
        let configs = build_mcp_configs(
            &[
                Json::String("./mcp.json".into()),
                json!({"mcpServers": {"x": {"command": "y"}}}),
            ],
            None,
        );
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0], "./mcp.json");
        assert!(configs[1].contains("\"mcpServers\""));
    }
}
