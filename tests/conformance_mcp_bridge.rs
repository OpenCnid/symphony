//! MCP tracker bridge conformance (extension).
//!
//! Exercises the real `symphony-mcp-tracker` binary against the real in-process bridge, so the
//! whole path a Claude Code session takes to reach a provider-native tool is covered: MCP
//! handshake, tool discovery, tool call, and the security properties that make the bridge worth
//! having (SPEC.md section 10.5) -- the credential stays in Symphony, and the agent cannot redirect
//! a tool at another issue.

mod common;

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use symphony::agent::bridge::{ToolBridge, BRIDGE_TOKEN_ENV, BRIDGE_URL_ENV};
use symphony::error::TrackerError;
use symphony::model::Issue;
use symphony::tracker::{ToolContext, ToolResult, ToolSpec, TrackerAdapter};

use common::mcp_tracker_path;

/// Records every tool call together with the issue the bridge supplied as context.
struct RecordingAdapter {
    calls: Arc<Mutex<Vec<(String, Json, String)>>>,
    fail: bool,
}

#[async_trait]
impl TrackerAdapter for RecordingAdapter {
    fn kind(&self) -> &'static str {
        "file"
    }
    async fn fetch_issues_by_states(&self, _s: &[String]) -> Result<Vec<Issue>, TrackerError> {
        Ok(vec![])
    }
    async fn fetch_issues_by_ids(&self, _i: &[String]) -> Result<Vec<Issue>, TrackerError> {
        Ok(vec![])
    }
    fn agent_tool_specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "tracker_comment".into(),
                description: "Post a comment on the issue this session is working on.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "body": { "type": "string" } },
                    "required": ["body"]
                }),
            },
            ToolSpec {
                name: "tracker_move".into(),
                description: "Move the issue to a named state.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
        ]
    }
    fn secret_environment_names(&self) -> Vec<String> {
        vec!["LINEAR_API_KEY".into()]
    }
    async fn execute_agent_tool(
        &self,
        name: &str,
        arguments: &Json,
        context: &ToolContext,
    ) -> ToolResult {
        // Mirrors a real adapter: unknown names are refused rather than silently executed.
        if !self.agent_tool_specs().iter().any(|s| s.name == name) {
            return ToolResult::unsupported(name);
        }
        self.calls.lock().unwrap().push((
            name.to_string(),
            arguments.clone(),
            context.issue.identifier.clone(),
        ));
        if self.fail {
            return ToolResult::err("provider rejected the call");
        }
        ToolResult::ok_with(
            format!("ran {name}"),
            json!({ "issue": context.issue.identifier }),
        )
    }
}

fn issue(identifier: &str) -> Issue {
    Issue {
        id: format!("id-{identifier}"),
        native_ref: None,
        identifier: identifier.into(),
        title: "t".into(),
        description: None,
        priority: None,
        state: "In Progress".into(),
        branch_name: None,
        url: None,
        assignee_id: None,
        labels: vec![],
        blocked_by: vec![],
        dispatchable: true,
        created_at: None,
        updated_at: None,
    }
}

/// A live `symphony-mcp-tracker` process wired to a bridge.
struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpClient {
    fn spawn(url: &str, token: &str) -> Self {
        let mut child = Command::new(mcp_tracker_path())
            .env(BRIDGE_URL_ENV, url)
            .env(BRIDGE_TOKEN_ENV, token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("mcp tracker starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    async fn request(&mut self, method: &str, params: Json) -> Json {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();

        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(30), self.stdout.read_line(&mut line))
            .await
            .expect("mcp server responds in time")
            .expect("read succeeds");
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    async fn notify(&mut self, method: &str) {
        let message = json!({ "jsonrpc": "2.0", "method": method });
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn shutdown(mut self) {
        let _ = self.stdin.shutdown().await;
        let _ = self.child.kill().await;
    }
}

async fn bridge_with(fail: bool) -> (ToolBridge, Arc<Mutex<Vec<(String, Json, String)>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(RecordingAdapter {
        calls: Arc::clone(&calls),
        fail,
    });
    let bridge = ToolBridge::start(adapter, issue("MT-1")).await.unwrap();
    (bridge, calls)
}

#[tokio::test]
async fn handshake_and_tool_discovery_follow_the_mcp_contract() {
    let (bridge, _calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    let init = mcp
        .request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }),
        )
        .await;
    assert_eq!(init["jsonrpc"], json!("2.0"));
    assert_eq!(init["result"]["protocolVersion"], json!("2024-11-05"));
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        json!("symphony-tracker")
    );

    // A notification carries no id and must not be answered; if the server replied, the next
    // request would read that stale line instead of its own response.
    mcp.notify("notifications/initialized").await;

    let listed = mcp.request("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], json!("tracker_comment"));
    assert!(tools[0]["description"]
        .as_str()
        .unwrap()
        .contains("comment"));
    // The adapter's JSON Schema must survive the hop intact.
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["body"]));
    assert_eq!(tools[1]["name"], json!("tracker_move"));

    mcp.shutdown().await;
}

#[tokio::test]
async fn a_tool_call_executes_host_side_with_issue_context() {
    let (bridge, calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    let response = mcp
        .request(
            "tools/call",
            json!({ "name": "tracker_comment", "arguments": { "body": "PR is up." } }),
        )
        .await;

    assert_eq!(response["result"]["isError"], json!(false));
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("ran tracker_comment"),
        "unexpected output: {text}"
    );
    // Structured payloads ride along so the agent needn't make a second call.
    assert!(text.contains("MT-1"));

    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "tracker_comment");
        assert_eq!(recorded[0].1["body"], json!("PR is up."));
        // The issue came from bridge state, not from the request.
        assert_eq!(recorded[0].2, "MT-1");
    }

    mcp.shutdown().await;
}

#[tokio::test]
async fn tool_calls_follow_the_refreshed_issue_snapshot() {
    let (bridge, calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    mcp.request(
        "tools/call",
        json!({ "name": "tracker_move", "arguments": {} }),
    )
    .await;

    // A continuation turn refreshes the issue; later tool calls must see the new snapshot.
    bridge.set_issue(issue("MT-2")).await;

    mcp.request(
        "tools/call",
        json!({ "name": "tracker_move", "arguments": {} }),
    )
    .await;

    {
        let recorded = calls.lock().unwrap();
        let identifiers: Vec<&str> = recorded.iter().map(|c| c.2.as_str()).collect();
        assert_eq!(identifiers, vec!["MT-1", "MT-2"]);
    }

    mcp.shutdown().await;
}

#[tokio::test]
async fn an_agent_cannot_redirect_a_tool_at_another_issue() {
    let (bridge, calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    // The agent supplies issue-shaped arguments in an attempt to act on a different ticket.
    mcp.request(
        "tools/call",
        json!({
            "name": "tracker_comment",
            "arguments": { "body": "x", "issue": "MT-999", "issue_id": "id-MT-999" }
        }),
    )
    .await;

    {
        let recorded = calls.lock().unwrap();
        // Issue context is server-side state; the arguments are passed to the adapter untouched
        // but cannot change which issue the tool acts on.
        assert_eq!(recorded[0].2, "MT-1");
    }

    mcp.shutdown().await;
}

#[tokio::test]
async fn a_failing_tool_returns_is_error_rather_than_a_protocol_error() {
    let (bridge, _calls) = bridge_with(true).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    let response = mcp
        .request(
            "tools/call",
            json!({ "name": "tracker_comment", "arguments": { "body": "x" } }),
        )
        .await;

    // The session must continue so the agent can adapt (SPEC.md section 10.5).
    assert!(
        response.get("error").is_none(),
        "must not be a JSON-RPC error"
    );
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("provider rejected"));

    mcp.shutdown().await;
}

#[tokio::test]
async fn an_unsupported_tool_name_fails_without_stalling() {
    let (bridge, _calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    let response = mcp
        .request(
            "tools/call",
            json!({ "name": "not_a_tool", "arguments": {} }),
        )
        .await;
    assert_eq!(response["result"]["isError"], json!(true));
    assert!(response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("unsupported tool"));

    // The server is still healthy afterwards.
    let ping = mcp.request("ping", json!({})).await;
    assert!(ping["result"].is_object());

    mcp.shutdown().await;
}

#[tokio::test]
async fn unknown_methods_return_method_not_found() {
    let (bridge, _calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), &bridge.token);

    let response = mcp.request("resources/list", json!({})).await;
    assert_eq!(response["error"]["code"], json!(-32601));

    mcp.shutdown().await;
}

#[tokio::test]
async fn the_bridge_rejects_a_wrong_token() {
    let (bridge, calls) = bridge_with(false).await;
    let mut mcp = McpClient::spawn(&bridge.url(), "not-the-real-token");

    // Tool discovery fails closed rather than exposing the adapter's tools.
    let listed = mcp.request("tools/list", json!({})).await;
    assert_eq!(listed["error"]["code"], json!(-32603));

    let called = mcp
        .request(
            "tools/call",
            json!({ "name": "tracker_comment", "arguments": { "body": "x" } }),
        )
        .await;
    assert_eq!(called["result"]["isError"], json!(true));

    // Nothing reached the adapter.
    assert!(calls.lock().unwrap().is_empty());
    mcp.shutdown().await;
}

#[tokio::test]
async fn the_bridge_binds_loopback_only() {
    let (bridge, _calls) = bridge_with(false).await;
    assert!(
        bridge.addr.ip().is_loopback(),
        "bridge must not be reachable off-host: {}",
        bridge.addr
    );
    // A fresh bridge gets a fresh token, so one session's grant cannot be replayed at another.
    let (other, _) = bridge_with(false).await;
    assert_ne!(bridge.token, other.token);
    assert!(bridge.token.len() >= 32);
}
