//! Observability and HTTP extension conformance (SPEC.md sections 17.6 and 13.7).

mod common;

use std::time::Duration;

use serde_json::{json, Value as Json};

use common::{issue_record, wait_for, Fixture, WorkflowSpec};

const SETTLE: Duration = Duration::from_secs(20);

struct Api {
    base: String,
    client: reqwest::Client,
}

impl Api {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .expect("request succeeds")
    }

    async fn post(&self, path: &str) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base))
            .send()
            .await
            .expect("request succeeds")
    }

    async fn json(&self, path: &str) -> Json {
        self.get(path).await.json().await.expect("valid JSON")
    }
}

async fn start(fixture: &Fixture) -> (common::Service, Api, symphony::http::HttpServer) {
    let service = fixture.start_service();
    // Port 0 requests an ephemeral port, which is what the spec suggests for local development.
    let server = symphony::http::serve(0, service.handle.clone())
        .await
        .expect("http server binds");
    let api = Api {
        base: format!("http://{}", server.local_addr),
        client: reqwest::Client::new(),
    };
    (service, api, server)
}

#[tokio::test]
async fn state_endpoint_reports_running_retry_and_totals() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        mock_env: vec![("MOCK_CODEX_TOKENS_PER_TURN", "120")],
        ..Default::default()
    });

    let (service, api, server) = start(&fixture).await;

    // Wait for the first turn to be reflected, not merely for the row to appear: `turn_count` and
    // `session_id` are populated by agent events that arrive just after dispatch.
    let body = wait_for(SETTLE, "a running session with a started turn", || async {
        let body = api.json("/api/v1/state").await;
        (body["running"][0]["turn_count"] == json!(1)).then_some(body)
    })
    .await;

    assert!(body["generated_at"].is_string());
    assert_eq!(body["counts"]["retrying"], json!(0));

    let row = &body["running"][0];
    assert_eq!(row["issue_identifier"], json!("MT-1"));
    assert_eq!(row["issue_id"], json!("id-MT-1"));
    assert_eq!(row["issue_url"], json!("https://tracker.test/MT-1"));
    assert_eq!(row["state"], json!("In Progress"));
    assert_eq!(row["turn_count"], json!(1));
    assert!(row["session_id"]
        .as_str()
        .unwrap()
        .starts_with("mock-thread-1-"));
    assert!(row["started_at"].is_string());

    wait_for(SETTLE, "token totals", || async {
        let body = api.json("/api/v1/state").await;
        (body["codex_totals"]["total_tokens"] == json!(120)).then_some(())
    })
    .await;

    let body = api.json("/api/v1/state").await;
    assert!(body["codex_totals"]["seconds_running"].as_f64().unwrap() > 0.0);
    assert!(
        body["rate_limits"].is_object(),
        "rate limits were not surfaced"
    );

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn issue_endpoint_returns_detail_and_404s_for_unknown_issues() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    let (service, api, server) = start(&fixture).await;

    let detail = wait_for(SETTLE, "issue detail with observed events", || async {
        let response = api.get("/api/v1/MT-1").await;
        if response.status() != 200 {
            return None;
        }
        let detail = response.json::<Json>().await.unwrap();
        (!detail["recent_events"].as_array()?.is_empty()).then_some(detail)
    })
    .await;

    assert_eq!(detail["issue_identifier"], json!("MT-1"));
    assert_eq!(detail["issue_id"], json!("id-MT-1"));
    assert_eq!(detail["status"], json!("running"));
    assert!(detail["workspace"]["path"]
        .as_str()
        .unwrap()
        .ends_with("MT-1"));
    assert_eq!(detail["attempts"]["restart_count"], json!(1));
    assert_eq!(detail["attempts"]["current_retry_attempt"], json!(null));
    assert_eq!(detail["retry"], json!(null));
    assert!(!detail["recent_events"].as_array().unwrap().is_empty());
    assert!(detail["tracked"].is_object());

    let unknown = api.get("/api/v1/NOPE-1").await;
    assert_eq!(unknown.status(), 404);
    let body: Json = unknown.json().await.unwrap();
    assert_eq!(body["error"]["code"], json!("issue_not_found"));
    assert!(body["error"]["message"].is_string());

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn a_suspended_issue_is_still_reachable_through_the_issue_endpoint() {
    // The state endpoint names a suspended issue as the reason nothing is progressing, so the
    // per-issue endpoint is the operator's next stop. It used to 404 there -- a suspended issue is
    // in neither the running nor the retry map -- which is precisely when the detail is wanted.
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "complete",
        poll_interval_ms: 100,
        max_continuations_per_issue: 1,
        ..Default::default()
    });

    let (service, api, server) = start(&fixture).await;

    let detail = wait_for(SETTLE, "detail for the suspended issue", || async {
        let response = api.get("/api/v1/MT-1").await;
        if response.status() != 200 {
            return None;
        }
        let detail = response.json::<Json>().await.unwrap();
        (detail["status"] == json!("suspended")).then_some(detail)
    })
    .await;

    assert_eq!(detail["issue_identifier"], json!("MT-1"));
    assert_eq!(detail["issue_id"], json!("id-MT-1"));
    assert!(detail["workspace"]["path"]
        .as_str()
        .unwrap()
        .ends_with("MT-1"));

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn refresh_endpoint_queues_a_cycle() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec {
        // A long interval proves the refresh is what triggers the cycle.
        poll_interval_ms: 60_000,
        ..Default::default()
    });

    let (service, api, server) = start(&fixture).await;

    let response = api.post("/api/v1/refresh").await;
    assert_eq!(response.status(), 202);
    let body: Json = response.json().await.unwrap();
    assert_eq!(body["queued"], json!(true));
    assert_eq!(body["coalesced"], json!(false));
    assert!(body["requested_at"].is_string());
    assert_eq!(body["operations"], json!(["poll", "reconcile"]));

    // The queued cycle actually runs: an issue added after startup gets picked up.
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    api.post("/api/v1/refresh").await;

    wait_for(SETTLE, "the refreshed cycle to dispatch", || async {
        let body = api.json("/api/v1/state").await;
        (body["counts"]["running"] == json!(1) || body["counts"]["retrying"] == json!(1))
            .then_some(())
    })
    .await;

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn dashboard_renders_a_self_contained_page() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    let (service, api, server) = start(&fixture).await;

    wait_for(SETTLE, "a running session", || async {
        (api.json("/api/v1/state").await["counts"]["running"] == json!(1)).then_some(())
    })
    .await;

    let response = api.get("/").await;
    assert_eq!(response.status(), 200);
    assert!(response
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));

    let html = response.text().await.unwrap();
    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains("MT-1"));
    assert!(html.contains("Running sessions"));
    // Self-contained: no external hosts are referenced.
    assert!(
        !html.contains("https://cdn"),
        "dashboard pulls in an external asset"
    );
    assert!(!html.contains("<link rel=\"stylesheet\""));

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn routes_enforce_methods_and_report_unknown_paths() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec::default());
    let (service, api, server) = start(&fixture).await;

    // Read-only routes reject writes.
    let response = api.post("/api/v1/state").await;
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers().get("allow").unwrap(), "GET");
    let body: Json = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], json!("method_not_allowed"));

    // The operational trigger rejects reads.
    let response = api.get("/api/v1/refresh").await;
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers().get("allow").unwrap(), "POST");

    // Unknown paths use the same error envelope.
    let response = api.get("/api/v2/state").await;
    assert_eq!(response.status(), 404);
    let body: Json = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], json!("not_found"));

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn the_api_reports_unavailable_when_the_orchestrator_stops() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec::default());
    let (service, api, server) = start(&fixture).await;

    assert_eq!(api.get("/api/v1/state").await.status(), 200);
    service.stop().await;

    let response = api.get("/api/v1/state").await;
    assert_eq!(response.status(), 503);
    let body: Json = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], json!("unavailable"));

    server.shutdown();
}

#[tokio::test]
async fn validation_errors_are_visible_through_the_api_and_dashboard() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec::default());
    let (service, api, server) = start(&fixture).await;

    std::fs::write(fixture.workflow_path(), "---\nbroken: [\n---\nbody\n").unwrap();

    wait_for(SETTLE, "the validation error to reach the API", || async {
        api.json("/api/v1/state").await["validation_error"]
            .as_str()
            .map(str::to_owned)
    })
    .await;

    let html = api.get("/").await.text().await.unwrap();
    assert!(html.contains("Dispatch blocked"));

    server.shutdown();
    service.stop().await;
}

#[tokio::test]
async fn a_failing_log_sink_does_not_stop_the_service() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    // A directory can never be opened as an append-mode log file.
    let bad_sink = fixture.path("workspaces");
    let status = symphony::logging::init(Some(&bad_sink));
    assert!(status.file_sink.is_none());
    assert!(status.file_sink_error.is_some());

    // Orchestration continues regardless.
    let service = fixture.start_service();
    wait_for(SETTLE, "dispatch to proceed", || async {
        (!service.snapshot().await.running.is_empty()).then_some(())
    })
    .await;
    service.stop().await;
}
