//! Claude Code backend conformance (extension).
//!
//! Drives the real backend against `symphony-mock-claude`, which replays the wire format captured
//! from `claude` v2.1.214. `conformance_app_server.rs` covers the same behaviours for the default
//! Codex backend; the point of this file is that both satisfy one contract, so everything above the
//! execution layer is backend-agnostic.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value as Json};

use symphony::agent::events::{AgentEvent, AgentEventKind};
use symphony::agent::{start_session, SessionOptions};
use symphony::config::ServiceConfig;
use symphony::error::TrackerError;
use symphony::model::{normalize_labels, Issue};
use symphony::tracker::{ToolSpec, TrackerAdapter};
use symphony::util::never_cancelled;
use symphony::workflow;

use common::{mcp_tracker_path, mock_claude_path, yaml_quote, Fixture};

/// Adapter advertising one tool, so bridge wiring can be observed.
struct ToolAdapter;

#[async_trait]
impl TrackerAdapter for ToolAdapter {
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
        vec![ToolSpec {
            name: "test_tool".into(),
            description: "A tool advertised by the test adapter.".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
        }]
    }
    fn secret_environment_names(&self) -> Vec<String> {
        vec!["LINEAR_API_KEY".into()]
    }
}

fn issue() -> Issue {
    Issue {
        id: "id-MT-1".into(),
        native_ref: None,
        identifier: "MT-1".into(),
        title: "Fix the flaky test".into(),
        description: None,
        priority: Some(2),
        state: "In Progress".into(),
        branch_name: None,
        url: None,
        assignee_id: None,
        labels: normalize_labels(vec!["ready"]),
        blocked_by: vec![],
        dispatchable: true,
        created_at: None,
        updated_at: None,
    }
}

struct Harness {
    fixture: Fixture,
    workspace_root: PathBuf,
    workspace_path: PathBuf,
    transcript: PathBuf,
    events: Arc<Mutex<Vec<AgentEvent>>>,
}

impl Harness {
    fn new() -> Self {
        // Point the backend at the tracker MCP server `cargo` just built. Without this the
        // lookup falls back to `PATH`, which cargo augments with the target directory on Windows
        // but not on Linux -- so the bridge would be wired on one platform and silently absent on
        // the other. Every test wants the same value, so setting it process-wide is race-free.
        static TRACKER: std::sync::Once = std::sync::Once::new();
        TRACKER.call_once(|| std::env::set_var("SYMPHONY_MCP_TRACKER", mcp_tracker_path()));

        let fixture = Fixture::new();
        let workspace_root = fixture.path("workspaces");
        let workspace_path = workspace_root.join("MT-1");
        std::fs::create_dir_all(&workspace_path).unwrap();
        let transcript = fixture.path("claude-transcript.jsonl");
        Self {
            fixture,
            workspace_root,
            workspace_path,
            transcript,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Build a config selecting the Claude Code backend and the simulator.
    ///
    /// The scenario travels through `claude.extra_args`, not the environment, so tests running in
    /// parallel inside one process cannot clobber each other.
    fn config(&self, behavior: &str, extra_claude: &str) -> Arc<ServiceConfig> {
        self.config_with_command(
            &mock_claude_path().display().to_string(),
            behavior,
            extra_claude,
        )
    }

    fn config_with_command(
        &self,
        command: &str,
        behavior: &str,
        extra_claude: &str,
    ) -> Arc<ServiceConfig> {
        let front = format!(
            "tracker:\n  \
               kind: file\n  \
               provider:\n    path: {issues}\n\
             agent:\n  kind: claude_code\n  max_turns: 4\n\
             workspace:\n  root: {root}\n\
             claude:\n  \
               command: {cmd}\n  \
               extra_args: [\"--mock-behavior\", {behavior}, \"--mock-transcript\", {transcript}]\n\
             {extra}",
            issues = yaml_quote(&self.fixture.issues_path().display().to_string()),
            root = yaml_quote(&self.workspace_root.display().to_string()),
            cmd = yaml_quote(command),
            behavior = yaml_quote(behavior),
            transcript = yaml_quote(&self.transcript.display().to_string()),
            extra = extra_claude,
        );
        let definition = workflow::parse(&format!("---\n{front}\n---\nbody\n")).unwrap();
        Arc::new(ServiceConfig::from_workflow(&definition).unwrap())
    }

    fn options(&self, config: Arc<ServiceConfig>) -> SessionOptions {
        let events = Arc::clone(&self.events);
        SessionOptions {
            config,
            workspace_path: self.workspace_path.clone(),
            workspace_root: self.workspace_root.clone(),
            adapter: Arc::new(ToolAdapter),
            issue: issue(),
            on_event: Arc::new(move |event| events.lock().unwrap().push(event)),
        }
    }

    fn kinds(&self) -> Vec<AgentEventKind> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.event)
            .collect()
    }

    fn transcript(&self) -> Vec<Json> {
        self.fixture.read_jsonl(&self.transcript)
    }

    fn startup(&self) -> Json {
        self.transcript()
            .into_iter()
            .find(|e| e["kind"] == json!("startup"))
            .expect("startup record")
    }

    fn argv(&self) -> Vec<String> {
        self.startup()["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }
}

#[tokio::test]
async fn completes_a_turn_in_the_workspace_with_a_symphony_assigned_identity() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("complete", "")))
        .await
        .expect("session starts");

    session
        .run_turn("do the work", &issue(), &mut never_cancelled())
        .await
        .expect("turn completes");

    let thread_id = session.thread_id().to_string();
    assert_eq!(session.turn_count(), 1);
    session.stop().await;

    // Symphony assigns the thread identity up front via --session-id, rather than discovering it.
    assert_eq!(thread_id.len(), 36, "expected a UUID, got {thread_id}");
    assert_eq!(h.startup()["session_id"].as_str().unwrap(), thread_id);

    // Safety invariant 1: the agent's cwd is the per-issue workspace.
    let cwd = PathBuf::from(h.startup()["cwd"].as_str().unwrap());
    assert_eq!(
        cwd.canonicalize().unwrap(),
        h.workspace_path.canonicalize().unwrap()
    );

    let argv = h.argv();
    for expected in [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "--verbose",
    ] {
        assert!(
            argv.iter().any(|a| a == expected),
            "missing {expected} in {argv:?}"
        );
    }

    assert_eq!(h.fixture.prompts_from(&h.transcript), vec!["do the work"]);

    let kinds = h.kinds();
    assert!(kinds.contains(&AgentEventKind::SessionStarted));
    assert!(kinds.contains(&AgentEventKind::TurnCompleted));
}

#[tokio::test]
async fn continuation_turns_reuse_one_process_and_report_cumulative_usage() {
    let h = Harness::new();
    let config = h.config("complete", "");
    let mut session = start_session(h.options(config)).await.unwrap();

    for prompt in ["first", "second", "third"] {
        session
            .run_turn(prompt, &issue(), &mut never_cancelled())
            .await
            .expect("turn completes");
    }
    assert_eq!(session.turn_count(), 3);
    session.stop().await;

    // One process handled all three turns -- the spec's "same live thread" requirement.
    let startups = h
        .transcript()
        .into_iter()
        .filter(|e| e["kind"] == json!("startup"))
        .count();
    assert_eq!(startups, 1, "a turn spawned a second process");
    assert_eq!(
        h.fixture.prompts_from(&h.transcript),
        vec!["first", "second", "third"]
    );

    // Claude Code reports per-turn usage; the backend accumulates so the orchestrator's absolute
    // delta accounting (SPEC.md section 13.5) works unchanged for both backends.
    let events = h.events.lock().unwrap();
    let totals: Vec<u64> = events
        .iter()
        .filter_map(|e| e.usage.and_then(|u| u.total_tokens))
        .collect();
    // Per turn: input 2 + cache_creation 10 + cache_read 20 + output 100 = 132.
    assert_eq!(totals, vec![132, 264, 396], "totals must be cumulative");

    // Cost is cumulative session spend, reported as-is.
    let costs: Vec<f64> = events.iter().filter_map(|e| e.cost_usd).collect();
    assert_eq!(costs.len(), 3);
    assert!(
        (costs[2] - 0.03).abs() < 1e-9,
        "unexpected cost {:?}",
        costs
    );

    assert!(events.iter().any(|e| e.rate_limits.is_some()));
}

#[tokio::test]
async fn a_failed_result_fails_the_turn() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("fail", "")))
        .await
        .unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    session.stop().await;

    assert_eq!(err.category(), "turn_failed");
    assert!(h.kinds().contains(&AgentEventKind::TurnFailed));
}

#[tokio::test]
async fn permission_denials_are_surfaced_without_failing_the_turn() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("denials", "")))
        .await
        .unwrap();
    // A denied tool in headless mode is recorded and the agent works around it, so the turn still
    // completes -- but the lost authority has to stay visible to operators.
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("a denied tool does not fail the turn");
    session.stop().await;

    let kinds = h.kinds();
    assert!(kinds.contains(&AgentEventKind::ApprovalRequired));
    assert!(kinds.contains(&AgentEventKind::TurnCompleted));
}

#[tokio::test]
async fn tool_use_messages_map_to_tool_events() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("tools", "")))
        .await
        .unwrap();
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap();
    session.stop().await;
    assert!(h.kinds().contains(&AgentEventKind::ToolCallCompleted));
}

#[tokio::test]
async fn non_protocol_stdout_is_tolerated() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("garbage", "")))
        .await
        .unwrap();
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("garbage on stdout is tolerated");
    session.stop().await;
    assert!(h.kinds().contains(&AgentEventKind::Malformed));
}

#[tokio::test]
async fn subprocess_exit_maps_to_port_exit() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("exit", "")))
        .await
        .unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    session.stop().await;
    assert_eq!(err.category(), "port_exit");
}

#[tokio::test]
async fn turn_timeout_is_enforced() {
    let h = Harness::new();
    let config = h.config("stall", "  turn_timeout_ms: 400\n");
    let mut session = start_session(h.options(config)).await.unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    session.stop().await;
    assert_eq!(err.category(), "turn_timeout");
}

#[tokio::test]
async fn cancellation_stops_a_streaming_turn() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.config("stall", "")))
        .await
        .unwrap();

    let (handle, mut cancel) = symphony::util::cancel_pair();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        handle.cancel();
    });

    let err = session
        .run_turn("go", &issue(), &mut cancel)
        .await
        .unwrap_err();
    session.stop().await;
    assert_eq!(err.category(), "cancelled");
}

#[tokio::test]
async fn tracker_secrets_are_withheld_and_the_tool_bridge_is_wired() {
    std::env::set_var("LINEAR_API_KEY", "lin_api_should_not_leak");
    let h = Harness::new();
    let session = start_session(h.options(h.config("complete", "")))
        .await
        .unwrap();
    session.stop().await;
    std::env::remove_var("LINEAR_API_KEY");

    let startup = h.startup();
    // The credential stays inside Symphony; the agent gets a loopback bridge instead.
    assert_eq!(startup["linear_api_key_present"], json!(false));
    assert_eq!(startup["bridge_url_present"], json!(true));

    let argv = h.argv();
    let mcp = argv
        .iter()
        .position(|a| a == "--mcp-config")
        .and_then(|i| argv.get(i + 1))
        .expect("--mcp-config was passed");
    assert!(
        mcp.contains("symphony-tracker"),
        "unexpected mcp config: {mcp}"
    );
    // The bridge token must reach the MCP server, never the agent's own flags.
    assert!(mcp.contains("SYMPHONY_BRIDGE_TOKEN"));
}

#[tokio::test]
async fn another_sessions_identity_is_not_inherited_by_the_agent() {
    // Symphony is often started from inside a Claude Code session -- a terminal the app opened, an
    // agent shell, a hook. That environment names the *surrounding* session, and a child that
    // inherits it does not start a fresh session, it presents as the same one. Two processes then
    // drive one session identity, which is how an interactive session gets destabilised.
    for (key, value) in [
        ("CLAUDECODE", "1"),
        ("CLAUDE_CODE_SESSION_ID", "host-session"),
        ("CLAUDE_CODE_HOST_SESSION_ID", "host-session"),
        ("CLAUDE_CODE_ENTRYPOINT", "cli"),
        ("CLAUDE_PID", "4242"),
    ] {
        std::env::set_var(key, value);
    }
    // Auth is not session identity: stripping it would break a headless agent.
    std::env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "token-should-survive");

    let h = Harness::new();
    let session = start_session(h.options(h.config("complete", "")))
        .await
        .unwrap();
    session.stop().await;

    let inherited = h.startup()["inherited_claude_vars"].clone();
    assert_eq!(
        inherited,
        json!(["CLAUDE_CODE_OAUTH_TOKEN"]),
        "the agent inherited another session's identity"
    );

    for key in [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_HOST_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_PID",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        std::env::remove_var(key);
    }
}

#[tokio::test]
async fn tracker_tools_can_be_disabled() {
    let h = Harness::new();
    let config = h.config("complete", "  expose_tracker_tools: false\n");
    let session = start_session(h.options(config)).await.unwrap();
    session.stop().await;

    assert_eq!(h.startup()["bridge_url_present"], json!(false));
    assert!(!h.argv().iter().any(|a| a == "--mcp-config"));
}

#[tokio::test]
async fn configured_flags_reach_the_agent() {
    let h = Harness::new();
    let config = h.config(
        "complete",
        "  model: opus\n  effort: high\n  permission_mode: acceptEdits\n  max_budget_usd: 2.5\n  disallowed_tools: [\"Bash\"]\n",
    );
    let session = start_session(h.options(config)).await.unwrap();
    session.stop().await;

    let argv = h.argv();
    let pair = |flag: &str| {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    assert_eq!(pair("--model").as_deref(), Some("opus"));
    assert_eq!(pair("--effort").as_deref(), Some("high"));
    assert_eq!(pair("--permission-mode").as_deref(), Some("acceptEdits"));
    assert_eq!(pair("--max-budget-usd").as_deref(), Some("2.5"));
    assert_eq!(pair("--disallowedTools").as_deref(), Some("Bash"));
}

#[tokio::test]
async fn workspace_outside_the_root_is_refused_before_launch() {
    let h = Harness::new();
    let mut options = h.options(h.config("complete", ""));
    options.workspace_path = h.fixture.path("elsewhere");
    std::fs::create_dir_all(&options.workspace_path).unwrap();

    let err = match start_session(options).await {
        Err(e) => e,
        Ok(_) => panic!("out-of-root workspace must be rejected"),
    };
    assert_eq!(err.category(), "invalid_workspace_cwd");
}

#[tokio::test]
async fn a_missing_executable_is_reported_at_launch() {
    let h = Harness::new();
    let config = h.config_with_command("definitely-not-a-real-claude-9f3a", "complete", "");
    let err = match start_session(h.options(config)).await {
        Err(e) => e,
        Ok(_) => panic!("launch must fail"),
    };
    assert_eq!(err.category(), "codex_not_found");
}

#[test]
fn the_default_backend_is_still_codex() {
    // Core conformance (SPEC.md section 18.1) targets the Codex app-server, so an unset
    // `agent.kind` must not silently move to the extension backend.
    let definition = workflow::parse("---\nagent: {}\n---\nbody\n").unwrap();
    let config = ServiceConfig::from_workflow(&definition).unwrap();
    assert_eq!(config.agent.kind.as_str(), "codex");
    assert_eq!(config.claude.permission_mode, "bypassPermissions");
    assert_eq!(config.claude.command, "claude");
    assert!(config.claude.expose_tracker_tools);
}
