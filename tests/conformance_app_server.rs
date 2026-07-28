//! Coding-agent app-server client conformance (SPEC.md section 17.5).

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
use symphony::tracker::{ToolContext, ToolResult, ToolSpec, TrackerAdapter};
use symphony::util::never_cancelled;
use symphony::workflow;

use common::{mock_command, Fixture};

/// Adapter that advertises one tool and records how it was called.
struct ToolAdapter {
    calls: Arc<Mutex<Vec<(String, Json)>>>,
    result: ToolResult,
}

#[async_trait]
impl TrackerAdapter for ToolAdapter {
    fn kind(&self) -> &'static str {
        "file"
    }

    async fn fetch_issues_by_states(&self, _states: &[String]) -> Result<Vec<Issue>, TrackerError> {
        Ok(vec![])
    }

    async fn fetch_issues_by_ids(&self, _ids: &[String]) -> Result<Vec<Issue>, TrackerError> {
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

    async fn execute_agent_tool(
        &self,
        name: &str,
        arguments: &Json,
        _context: &ToolContext,
    ) -> ToolResult {
        self.calls
            .lock()
            .unwrap()
            .push((name.to_string(), arguments.clone()));
        self.result.clone()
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

/// Build a `ServiceConfig` selecting the Codex backend with the given launch command.
///
/// Overrides arrive as extra `codex:` front-matter lines so each test can bound a timeout without
/// mutating a shared struct.
fn codex_service_config(
    workspace_root: &std::path::Path,
    command: &str,
    auto_approve: bool,
    extra_codex: &str,
) -> Arc<ServiceConfig> {
    let front = format!(
        "workspace:\n  root: {root}\n\
         codex:\n  \
           command: {cmd}\n  \
           auto_approve: {auto}\n  \
           stall_timeout_ms: 0\n\
         {extra}",
        root = common::yaml_quote(&workspace_root.display().to_string()),
        cmd = common::yaml_quote(command),
        auto = auto_approve,
        extra = extra_codex,
    );
    let definition = workflow::parse(&format!("---\n{front}\n---\nbody\n")).unwrap();
    Arc::new(ServiceConfig::from_workflow(&definition).unwrap())
}

struct Harness {
    fixture: Fixture,
    workspace_root: PathBuf,
    workspace_path: PathBuf,
    events: Arc<Mutex<Vec<AgentEvent>>>,
}

impl Harness {
    fn new() -> Self {
        let fixture = Fixture::new();
        let workspace_root = fixture.path("workspaces");
        let workspace_path = workspace_root.join("MT-1");
        std::fs::create_dir_all(&workspace_path).unwrap();
        Self {
            fixture,
            workspace_root,
            workspace_path,
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn command(&self, behavior: &str, env: &[(&str, &str)]) -> String {
        let transcript = self.fixture.transcript_path().display().to_string();
        let mut all = vec![("MOCK_CODEX_TRANSCRIPT", transcript.as_str())];
        all.extend_from_slice(env);
        mock_command(behavior, &all)
    }

    fn options(
        &self,
        command: String,
        auto_approve: bool,
        adapter: Arc<dyn TrackerAdapter>,
    ) -> SessionOptions {
        self.options_with(command, auto_approve, "", adapter)
    }

    fn options_with(
        &self,
        command: String,
        auto_approve: bool,
        extra_codex: &str,
        adapter: Arc<dyn TrackerAdapter>,
    ) -> SessionOptions {
        let events = Arc::clone(&self.events);
        SessionOptions {
            config: codex_service_config(&self.workspace_root, &command, auto_approve, extra_codex),
            workspace_path: self.workspace_path.clone(),
            workspace_root: self.workspace_root.clone(),
            adapter,
            issue: issue(),
            on_event: Arc::new(move |event| events.lock().unwrap().push(event)),
        }
    }

    fn event_kinds(&self) -> Vec<AgentEventKind> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.event)
            .collect()
    }
}

fn plain_adapter() -> Arc<dyn TrackerAdapter> {
    Arc::new(ToolAdapter {
        calls: Arc::new(Mutex::new(Vec::new())),
        result: ToolResult::ok("ok"),
    })
}

#[tokio::test]
async fn launches_in_the_workspace_and_completes_a_turn() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.command("complete", &[]), false, plain_adapter()))
        .await
        .expect("session start");

    let outcome = session
        .run_turn("do the work", &issue(), &mut never_cancelled())
        .await
        .expect("turn completes");

    assert_eq!(session.thread_id(), "mock-thread-1");
    assert_eq!(outcome.turn_id, "mock-turn-1");
    assert_eq!(outcome.session_id, "mock-thread-1-mock-turn-1");
    assert_eq!(session.turn_count(), 1);
    session.stop().await;

    // The agent's cwd must be the per-issue workspace path (safety invariant 1).
    let startup = h
        .fixture
        .transcript()
        .into_iter()
        .find(|e| e["kind"] == json!("startup"))
        .expect("startup record");
    let cwd = PathBuf::from(startup["cwd"].as_str().unwrap());
    assert_eq!(
        cwd.canonicalize().unwrap(),
        h.workspace_path.canonicalize().unwrap()
    );

    assert_eq!(h.fixture.prompts(), vec!["do the work".to_string()]);

    let kinds = h.event_kinds();
    assert!(kinds.contains(&AgentEventKind::SessionStarted));
    assert!(kinds.contains(&AgentEventKind::TurnCompleted));
}

#[tokio::test]
async fn extracts_absolute_usage_and_rate_limits_without_double_counting() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.command("complete", &[]), false, plain_adapter()))
        .await
        .unwrap();
    session
        .run_turn("first", &issue(), &mut never_cancelled())
        .await
        .unwrap();
    session
        .run_turn("second", &issue(), &mut never_cancelled())
        .await
        .unwrap();
    session.stop().await;

    let events = h.events.lock().unwrap();
    let usages: Vec<_> = events.iter().filter_map(|e| e.usage).collect();
    assert_eq!(usages.len(), 2, "one absolute update per turn");
    // Absolute totals grow; the delta-style `last_token_usage` sibling must be ignored.
    assert_eq!(usages[0].total_tokens, Some(100));
    assert_eq!(usages[1].total_tokens, Some(200));

    assert!(events.iter().any(|e| e.rate_limits.is_some()));
}

#[tokio::test]
async fn turn_failure_and_cancellation_map_to_distinct_categories() {
    for (behavior, expected) in [("fail", "turn_failed"), ("cancel", "turn_cancelled")] {
        let h = Harness::new();
        let mut session =
            start_session(h.options(h.command(behavior, &[]), false, plain_adapter()))
                .await
                .unwrap();
        let err = session
            .run_turn("go", &issue(), &mut never_cancelled())
            .await
            .unwrap_err();
        assert_eq!(err.category(), expected, "behavior {behavior}");
        session.stop().await;
    }
}

#[tokio::test]
async fn user_input_requests_fail_the_turn_instead_of_stalling() {
    let h = Harness::new();
    let mut session =
        start_session(h.options(h.command("input_required", &[]), true, plain_adapter()))
            .await
            .unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    assert_eq!(err.category(), "turn_input_required");
    session.stop().await;
    assert!(h.event_kinds().contains(&AgentEventKind::TurnInputRequired));
}

#[tokio::test]
async fn approvals_are_refused_by_default_and_granted_when_enabled() {
    // Default posture: an approval request fails the run loudly.
    let strict = Harness::new();
    let mut session =
        start_session(strict.options(strict.command("approval", &[]), false, plain_adapter()))
            .await
            .unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    assert_eq!(err.category(), "turn_failed");
    session.stop().await;
    assert!(strict
        .event_kinds()
        .contains(&AgentEventKind::ApprovalRequired));

    // Opted-in high-trust posture: the approval is granted for the session and the turn finishes.
    let trusting = Harness::new();
    let mut session =
        start_session(trusting.options(trusting.command("approval", &[]), true, plain_adapter()))
            .await
            .unwrap();
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("turn completes after auto-approval");
    session.stop().await;

    assert!(trusting
        .event_kinds()
        .contains(&AgentEventKind::ApprovalAutoApproved));
    let reply = trusting
        .fixture
        .transcript()
        .into_iter()
        .find(|e| e["kind"] == json!("approval_reply"))
        .expect("approval reply recorded");
    assert!(reply["line"].as_str().unwrap().contains("acceptForSession"));
}

#[tokio::test]
async fn advertised_tools_execute_host_side_with_adapter_context() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let adapter: Arc<dyn TrackerAdapter> = Arc::new(ToolAdapter {
        calls: Arc::clone(&calls),
        result: ToolResult::ok("comment posted"),
    });

    let h = Harness::new();
    let command = h.command(
        "tool_call",
        &[
            ("MOCK_CODEX_TOOL", "test_tool"),
            ("MOCK_CODEX_TOOL_ARGS", "{}"),
        ],
    );
    // The simulator's arguments are passed literally, so re-inject a real JSON object.
    let command = command.replace(
        "MOCK_CODEX_TOOL_ARGS='{}'",
        "MOCK_CODEX_TOOL_ARGS='{\"body\":\"hi\"}'",
    );

    let mut session = start_session(h.options(command, false, adapter))
        .await
        .unwrap();
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("turn completes after the tool call");
    session.stop().await;

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "test_tool");
    assert_eq!(recorded[0].1["body"], json!("hi"));
    assert!(h.event_kinds().contains(&AgentEventKind::ToolCallCompleted));
}

#[tokio::test]
async fn unsupported_tool_names_fail_without_stalling_the_session() {
    let h = Harness::new();
    let command = h.command("tool_call", &[("MOCK_CODEX_TOOL", "not_a_real_tool")]);
    let mut session = start_session(h.options(command, false, plain_adapter()))
        .await
        .unwrap();
    // The turn still completes: an unsupported call is answered with a structured failure.
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("session continues past an unsupported tool");
    session.stop().await;

    assert!(h
        .event_kinds()
        .contains(&AgentEventKind::UnsupportedToolCall));
    let reply = h
        .fixture
        .transcript()
        .into_iter()
        .find(|e| e["kind"] == json!("tool_reply"))
        .expect("tool reply recorded");
    assert!(reply["line"]
        .as_str()
        .unwrap()
        .contains("\"success\":false"));
}

#[tokio::test]
async fn tracker_secrets_are_not_inherited_by_the_child() {
    std::env::set_var("LINEAR_API_KEY", "lin_api_should_not_leak");
    let h = Harness::new();
    let session = start_session(h.options(h.command("complete", &[]), false, plain_adapter()))
        .await
        .unwrap();
    session.stop().await;
    std::env::remove_var("LINEAR_API_KEY");

    let startup = h
        .fixture
        .transcript()
        .into_iter()
        .find(|e| e["kind"] == json!("startup"))
        .expect("startup record");
    assert_eq!(startup["linear_api_key_present"], json!(false));
}

#[tokio::test]
async fn non_protocol_stdout_is_reported_without_killing_the_session() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.command("garbage", &[]), false, plain_adapter()))
        .await
        .unwrap();
    session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .expect("garbage on stdout is tolerated");
    session.stop().await;
    assert!(h.event_kinds().contains(&AgentEventKind::Malformed));
}

#[tokio::test]
async fn subprocess_exit_maps_to_port_exit() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.command("exit", &[]), false, plain_adapter()))
        .await
        .expect("thread starts before the mock exits");
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    assert_eq!(err.category(), "port_exit");
    session.stop().await;
}

#[tokio::test]
async fn startup_errors_map_to_response_error() {
    let h = Harness::new();
    let err = match start_session(h.options(h.command("startup_fail", &[]), false, plain_adapter()))
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("initialize was rejected"),
    };
    assert_eq!(err.category(), "response_error");
    assert!(h.event_kinds().contains(&AgentEventKind::StartupFailed));
}

#[tokio::test]
async fn read_timeout_is_enforced_during_startup() {
    let h = Harness::new();
    // `sleep` never speaks the protocol, so `initialize` can never be answered.
    let options = h.options_with(
        "sleep 30".into(),
        false,
        "  read_timeout_ms: 300
",
        plain_adapter(),
    );

    let err = match start_session(options).await {
        Err(e) => e,
        Ok(_) => panic!("startup times out"),
    };
    assert_eq!(err.category(), "response_timeout");
}

#[tokio::test]
async fn turn_timeout_is_enforced_while_streaming() {
    let h = Harness::new();
    let options = h.options_with(
        h.command("stall", &[]),
        false,
        "  turn_timeout_ms: 500
",
        plain_adapter(),
    );

    let mut session = start_session(options).await.unwrap();
    let err = session
        .run_turn("go", &issue(), &mut never_cancelled())
        .await
        .unwrap_err();
    assert_eq!(err.category(), "turn_timeout");
    session.stop().await;
}

#[tokio::test]
async fn cancellation_stops_a_streaming_turn() {
    let h = Harness::new();
    let mut session = start_session(h.options(h.command("stall", &[]), false, plain_adapter()))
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
    assert_eq!(err.category(), "cancelled");
    session.stop().await;
}

#[tokio::test]
async fn workspace_outside_the_root_is_refused_before_launch() {
    let h = Harness::new();
    let mut options = h.options(h.command("complete", &[]), false, plain_adapter());
    options.workspace_path = h.fixture.path("elsewhere");
    std::fs::create_dir_all(&options.workspace_path).unwrap();

    let err = match start_session(options).await {
        Err(e) => e,
        Ok(_) => panic!("out-of-root workspace is rejected"),
    };
    assert_eq!(err.category(), "invalid_workspace_cwd");
}

#[tokio::test]
async fn a_missing_launch_command_maps_to_codex_not_found() {
    let h = Harness::new();
    let options = h.options_with(
        "definitely-not-a-real-command-9f3a".into(),
        false,
        "  read_timeout_ms: 2000
",
        plain_adapter(),
    );

    let err = match start_session(options).await {
        Err(e) => e,
        Ok(_) => panic!("launch fails"),
    };
    // The launcher shell starts, then the command is not found, so the handshake sees EOF.
    assert!(
        matches!(err.category(), "codex_not_found" | "port_exit"),
        "unexpected category {}",
        err.category()
    );
}
