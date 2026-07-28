//! Shared helpers for the conformance suite (SPEC.md section 17).
//!
//! The suite drives the real orchestrator, the real app-server client and the real transport. The
//! only substitution is `symphony-mock-codex`, which speaks the app-server protocol so tests do not
//! need a Codex install, credentials or token spend.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};

/// Path to the Codex protocol simulator built alongside the test binary.
pub fn mock_codex_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_symphony-mock-codex"))
}

/// Path to the Claude Code protocol simulator built alongside the test binary.
pub fn mock_claude_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_symphony-mock-claude"))
}

/// Path to the MCP tracker bridge server built alongside the test binary.
pub fn mcp_tracker_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_symphony-mcp-tracker"))
}

/// Path to the `symphony` binary built alongside the test binary.
pub fn symphony_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_symphony"))
}

/// Quote a path for a POSIX shell command line.
///
/// Single quotes keep Windows backslashes literal, which matters because `codex.command` is run
/// through `bash -lc`.
pub fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Build a `codex.command` that launches the simulator with per-session environment.
///
/// Environment is set on the command line rather than through `std::env::set_var` so tests running
/// in parallel inside one process cannot clobber each other.
pub fn mock_command(behavior: &str, env: &[(&str, &str)]) -> String {
    let mut parts = vec![format!("MOCK_CODEX_BEHAVIOR={behavior}")];
    for (key, value) in env {
        parts.push(format!("{key}={}", shell_quote(Path::new(value))));
    }
    parts.push(shell_quote(&mock_codex_path()));
    parts.join(" ")
}

/// Build one tracker issue record for the `file` adapter.
pub fn issue_record(identifier: &str, state: &str) -> Json {
    json!({
        "id": format!("id-{identifier}"),
        "identifier": identifier,
        "title": format!("Work on {identifier}"),
        "description": "Do the thing.",
        "state": state,
        "dispatchable": true,
        "labels": ["ready"],
        "url": format!("https://tracker.test/{identifier}"),
        "created_at": "2026-02-24T20:10:12Z"
    })
}

/// A scratch project directory: workflow file, tracker document and workspace root.
pub struct Fixture {
    /// Root temp directory, kept alive for the lifetime of the fixture.
    pub dir: tempfile::TempDir,
}

impl Fixture {
    /// Create a new fixture.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir_all(dir.path().join("workspaces")).expect("workspace root");
        Self { dir }
    }

    /// Absolute path inside the fixture.
    pub fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// Path to the tracker document.
    pub fn issues_path(&self) -> PathBuf {
        self.path("issues.json")
    }

    /// Path to the workflow file.
    pub fn workflow_path(&self) -> PathBuf {
        self.path("WORKFLOW.md")
    }

    /// Path to the app-server transcript.
    pub fn transcript_path(&self) -> PathBuf {
        self.path("transcript.jsonl")
    }

    /// Write the tracker document.
    pub fn write_issues(&self, issues: Json) {
        std::fs::write(
            self.issues_path(),
            serde_json::to_string_pretty(&json!({ "issues": issues })).unwrap(),
        )
        .expect("write issues");
    }

    /// Write `WORKFLOW.md` from front matter and a prompt body.
    pub fn write_workflow(&self, front_matter: &str, body: &str) {
        std::fs::write(
            self.workflow_path(),
            format!("---\n{}\n---\n\n{}\n", front_matter.trim(), body.trim()),
        )
        .expect("write workflow");
    }

    /// Write a workflow wired to the `file` adapter and the protocol simulator.
    pub fn write_workflow_spec(&self, spec: &WorkflowSpec) {
        let transcript = self.transcript_path().display().to_string();
        let mut env: Vec<(&str, &str)> = vec![("MOCK_CODEX_TRANSCRIPT", transcript.as_str())];
        env.extend(spec.mock_env.iter().copied());
        let command = mock_command(spec.behavior, &env);

        let required_labels = spec
            .required_labels
            .iter()
            .map(|l| format!("\"{l}\""))
            .collect::<Vec<_>>()
            .join(", ");

        let front_matter = format!(
            "tracker:\n  \
               kind: file\n  \
               provider:\n    path: {issues}\n  \
               required_labels: [{required_labels}]\n  \
               active_states: [Todo, \"In Progress\"]\n  \
               terminal_states: [Done, Canceled]\n\
             polling:\n  interval_ms: {poll}\n\
             workspace:\n  root: {root}\n\
             agent:\n  \
               max_concurrent_agents: {max_concurrent}\n  \
               max_turns: {max_turns}\n  \
               max_retry_backoff_ms: {max_backoff}\n  \
               max_continuations_per_issue: {max_continuations}\n\
             codex:\n  \
               command: {command}\n  \
               stall_timeout_ms: {stall}\n  \
               turn_timeout_ms: {turn_timeout}\n  \
               read_timeout_ms: 10000\n\
             {extra}",
            issues = yaml_quote(&self.issues_path().display().to_string()),
            required_labels = required_labels,
            poll = spec.poll_interval_ms,
            root = yaml_quote(&self.path("workspaces").display().to_string()),
            max_concurrent = spec.max_concurrent_agents,
            max_turns = spec.max_turns,
            max_backoff = spec.max_retry_backoff_ms,
            max_continuations = spec.max_continuations_per_issue,
            command = yaml_quote(&command),
            stall = spec.stall_timeout_ms,
            turn_timeout = spec.turn_timeout_ms,
            extra = spec.extra,
        );

        self.write_workflow(&front_matter, spec.prompt);
    }

    /// Start the orchestrator against this fixture's workflow.
    pub fn start_service(&self) -> Service {
        let (orchestrator, handle) =
            symphony::orchestrator::Orchestrator::start(self.workflow_path())
                .expect("startup validation passes");
        Service {
            handle: handle.clone(),
            task: tokio::spawn(orchestrator.run()),
        }
    }

    /// Read any JSON-lines file as parsed values, tolerating a missing file.
    pub fn read_jsonl(&self, path: &Path) -> Vec<Json> {
        let Ok(contents) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        contents
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Prompts recorded in a simulator transcript, in turn order.
    pub fn prompts_from(&self, path: &Path) -> Vec<String> {
        self.read_jsonl(path)
            .iter()
            .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("turn"))
            .filter_map(|e| e.get("prompt").and_then(|p| p.as_str()).map(str::to_owned))
            .collect()
    }

    /// Read the app-server transcript as parsed JSON lines.
    pub fn transcript(&self) -> Vec<Json> {
        let Ok(contents) = std::fs::read_to_string(self.transcript_path()) else {
            return Vec::new();
        };
        contents
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Prompts the simulator received, in turn order.
    pub fn prompts(&self) -> Vec<String> {
        self.transcript()
            .iter()
            .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("turn"))
            .filter_map(|e| e.get("prompt").and_then(|p| p.as_str()).map(str::to_owned))
            .collect()
    }
}

/// Knobs for the workflow a test runs against.
pub struct WorkflowSpec<'a> {
    /// `MOCK_CODEX_BEHAVIOR` for the protocol simulator.
    pub behavior: &'a str,
    /// `polling.interval_ms`.
    pub poll_interval_ms: u64,
    /// `agent.max_concurrent_agents`.
    pub max_concurrent_agents: usize,
    /// `agent.max_turns`.
    pub max_turns: u32,
    /// `agent.max_retry_backoff_ms`.
    pub max_retry_backoff_ms: u64,
    /// `agent.max_continuations_per_issue`. `0` keeps strict SPEC.md section 7.1 behavior.
    pub max_continuations_per_issue: u32,
    /// `codex.stall_timeout_ms`; `0` disables stall detection.
    pub stall_timeout_ms: u64,
    /// `codex.turn_timeout_ms`.
    pub turn_timeout_ms: u64,
    /// `tracker.required_labels`.
    pub required_labels: Vec<&'a str>,
    /// Extra top-level front matter appended verbatim.
    pub extra: &'a str,
    /// Prompt body.
    pub prompt: &'a str,
    /// Extra environment for the simulator.
    pub mock_env: Vec<(&'a str, &'a str)>,
}

impl Default for WorkflowSpec<'_> {
    fn default() -> Self {
        Self {
            behavior: "complete",
            poll_interval_ms: 150,
            max_concurrent_agents: 4,
            max_turns: 1,
            max_retry_backoff_ms: 300_000,
            // Unlimited by default so orchestration tests observe strict spec behavior; the guard
            // has its own test.
            max_continuations_per_issue: 0,
            stall_timeout_ms: 0,
            turn_timeout_ms: 3_600_000,
            required_labels: vec![],
            extra: "",
            prompt: "Work on {{ issue.identifier }}: {{ issue.title }}",
            mock_env: vec![],
        }
    }
}

/// A running orchestrator, stopped when the handle is dropped.
pub struct Service {
    /// Handle used to snapshot and control the orchestrator.
    pub handle: symphony::orchestrator::OrchestratorHandle,
    task: tokio::task::JoinHandle<()>,
}

impl Service {
    /// Take a snapshot, failing the test if the orchestrator does not answer.
    pub async fn snapshot(&self) -> symphony::orchestrator::state::Snapshot {
        self.handle
            .snapshot(Duration::from_secs(5))
            .await
            .expect("orchestrator answers snapshot requests")
    }

    /// Ask the orchestrator to stop and wait for its loop to end.
    pub async fn stop(&self) {
        self.handle.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(20), async {
            while !self.task.is_finished() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.handle.shutdown();
        self.task.abort();
    }
}

/// YAML-quote a scalar so Windows paths and spaces survive front matter.
pub fn yaml_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Poll `check` until it returns `Some`, or fail after `timeout`.
pub async fn wait_for<T, F, Fut>(timeout: Duration, label: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting for {label}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A canned GraphQL endpoint used to exercise the Linear adapter's transport and pagination.
pub struct GraphqlMock {
    /// Bound loopback address.
    pub addr: SocketAddr,
    /// Request bodies received, in order.
    pub requests: Arc<Mutex<Vec<Json>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl GraphqlMock {
    /// Endpoint URL to configure as `tracker.provider.endpoint`.
    pub fn endpoint(&self) -> String {
        format!("http://{}/graphql", self.addr)
    }

    /// How many requests have been received.
    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for GraphqlMock {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// One canned HTTP reply.
#[derive(Clone)]
pub struct MockReply {
    /// HTTP status to return.
    pub status: u16,
    /// Response body.
    pub body: Json,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
}

impl MockReply {
    /// A `200 OK` JSON reply.
    pub fn ok(body: Json) -> Self {
        Self {
            status: 200,
            body,
            headers: vec![],
        }
    }

    /// A reply with an explicit status.
    pub fn status(status: u16, body: Json) -> Self {
        Self {
            status,
            body,
            headers: vec![],
        }
    }
}

/// Start a mock endpoint that serves `replies` in order, repeating the last one when exhausted.
pub async fn spawn_graphql_mock(replies: Vec<MockReply>) -> GraphqlMock {
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("local addr");

    let requests: Arc<Mutex<Vec<Json>>> = Arc::new(Mutex::new(Vec::new()));
    let served = Arc::new(Mutex::new(0usize));
    let replies = Arc::new(replies);

    let requests_for_task = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let requests = Arc::clone(&requests_for_task);
            let served = Arc::clone(&served);
            let replies = Arc::clone(&replies);

            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let requests = Arc::clone(&requests);
                    let served = Arc::clone(&served);
                    let replies = Arc::clone(&replies);
                    async move {
                        let body = request.into_body().collect().await.map(|b| b.to_bytes());
                        if let Ok(bytes) = body {
                            if let Ok(value) = serde_json::from_slice::<Json>(&bytes) {
                                requests.lock().unwrap().push(value);
                            }
                        }

                        let index = {
                            let mut served = served.lock().unwrap();
                            let current = *served;
                            *served += 1;
                            current
                        };
                        let reply = replies
                            .get(index)
                            .or_else(|| replies.last())
                            .cloned()
                            .unwrap_or_else(|| MockReply::ok(json!({ "data": {} })));

                        let mut builder = Response::builder()
                            .status(reply.status)
                            .header("content-type", "application/json");
                        for (name, value) in &reply.headers {
                            builder = builder.header(name, value);
                        }
                        Ok::<_, std::convert::Infallible>(
                            builder
                                .body(Full::new(Bytes::from(reply.body.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    GraphqlMock {
        addr,
        requests,
        handle,
    }
}

/// Build a Linear `issues` connection page.
pub fn linear_page(nodes: Vec<Json>, has_next: bool, end_cursor: Option<&str>) -> Json {
    json!({
        "data": {
            "issues": {
                "pageInfo": { "hasNextPage": has_next, "endCursor": end_cursor },
                "nodes": nodes
            }
        }
    })
}

/// Build a Linear issue node.
pub fn linear_node(id: &str, identifier: &str, state: &str) -> Json {
    json!({
        "id": id,
        "identifier": identifier,
        "title": format!("Work on {identifier}"),
        "description": null,
        "priority": 2,
        "branchName": null,
        "url": format!("https://linear.app/x/issue/{identifier}"),
        "createdAt": "2026-02-24T20:10:12.000Z",
        "updatedAt": "2026-02-24T20:14:59.000Z",
        "state": { "id": "s1", "name": state, "type": "started" },
        "team": { "id": "team-1", "key": "MT" },
        "assignee": { "id": "user-1" },
        "labels": { "nodes": [{ "name": "Ready" }] },
        "inverseRelations": { "nodes": [] }
    })
}
