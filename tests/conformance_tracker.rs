//! Issue tracker adapter conformance (SPEC.md section 17.3).
//!
//! The `file` adapter is covered by unit tests in `src/tracker/file.rs`; this suite drives the
//! Linear adapter over a real HTTP transport so scope selection, pagination and the portable error
//! mapping are exercised end to end.

mod common;

use serde_json::json;

use symphony::tracker::linear::LinearAdapter;
use symphony::tracker::TrackerAdapter;

use common::{linear_node, linear_page, spawn_graphql_mock, MockReply};

fn adapter(endpoint: &str) -> LinearAdapter {
    LinearAdapter::from_provider(
        &json!({
            "api_key": "lin_api_test",
            "endpoint": endpoint,
            "team_key": "MT",
            "page_size": 2
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .expect("adapter builds")
}

#[tokio::test]
async fn candidate_fetch_applies_states_and_scope_selection() {
    let mock = spawn_graphql_mock(vec![MockReply::ok(linear_page(
        vec![linear_node("u1", "MT-1", "Todo")],
        false,
        None,
    ))])
    .await;

    let issues = adapter(&mock.endpoint())
        .fetch_issues_by_states(&["Todo".into(), "In Progress".into()])
        .await
        .expect("fetch succeeds");

    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].identifier, "MT-1");
    // Labels are normalized to lowercase during adapter normalization.
    assert_eq!(issues[0].labels, vec!["ready"]);

    let requests = mock.requests.lock().unwrap();
    let filter = &requests[0]["variables"]["filter"];
    assert_eq!(
        filter["state"]["name"]["in"],
        json!(["Todo", "In Progress"])
    );
    assert_eq!(filter["team"]["key"]["eq"], json!("MT"));
    assert_eq!(requests[0]["variables"]["first"], json!(2));
}

#[tokio::test]
async fn pagination_preserves_order_across_pages() {
    let mock = spawn_graphql_mock(vec![
        MockReply::ok(linear_page(
            vec![
                linear_node("u1", "MT-1", "Todo"),
                linear_node("u2", "MT-2", "Todo"),
            ],
            true,
            Some("cursor-1"),
        )),
        MockReply::ok(linear_page(
            vec![
                linear_node("u3", "MT-3", "Todo"),
                linear_node("u4", "MT-4", "Todo"),
            ],
            true,
            Some("cursor-2"),
        )),
        MockReply::ok(linear_page(
            vec![linear_node("u5", "MT-5", "Todo")],
            false,
            None,
        )),
    ])
    .await;

    let issues = adapter(&mock.endpoint())
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .expect("fetch succeeds");

    let identifiers: Vec<&str> = issues.iter().map(|i| i.identifier.as_str()).collect();
    assert_eq!(identifiers, vec!["MT-1", "MT-2", "MT-3", "MT-4", "MT-5"]);
    assert_eq!(mock.request_count(), 3);

    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests[0]["variables"]["after"], json!(null));
    assert_eq!(requests[1]["variables"]["after"], json!("cursor-1"));
    assert_eq!(requests[2]["variables"]["after"], json!("cursor-2"));
}

#[tokio::test]
async fn a_repeated_cursor_is_a_pagination_error() {
    let page = linear_page(vec![linear_node("u1", "MT-1", "Todo")], true, Some("stuck"));
    let mock = spawn_graphql_mock(vec![MockReply::ok(page)]).await;

    let err = adapter(&mock.endpoint())
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .expect_err("a cursor loop must not spin forever");
    assert_eq!(err.category(), "tracker_pagination");
}

#[tokio::test]
async fn missing_end_cursor_is_a_pagination_error() {
    let mock = spawn_graphql_mock(vec![MockReply::ok(linear_page(
        vec![linear_node("u1", "MT-1", "Todo")],
        true,
        None,
    ))])
    .await;

    let err = adapter(&mock.endpoint())
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .expect_err("hasNextPage without a cursor is unusable");
    assert_eq!(err.category(), "tracker_pagination");
}

#[tokio::test]
async fn id_refresh_returns_full_snapshots_and_keeps_scope() {
    let mock = spawn_graphql_mock(vec![MockReply::ok(linear_page(
        vec![linear_node("u1", "MT-1", "In Progress")],
        false,
        None,
    ))])
    .await;

    let issues = adapter(&mock.endpoint())
        .fetch_issues_by_ids(&["u1".into()])
        .await
        .expect("refresh succeeds");

    assert_eq!(issues.len(), 1);
    // A refresh returns the whole normalized snapshot, not just a state string.
    assert_eq!(issues[0].state, "In Progress");
    assert_eq!(issues[0].title, "Work on MT-1");
    assert_eq!(issues[0].priority, Some(2));
    assert!(issues[0].dispatchable);
    // A distinct provider ID is preserved for provider-native tools.
    let native = issues[0].native_ref.as_ref().unwrap();
    assert_eq!(native["team_id"], json!("team-1"));

    let requests = mock.requests.lock().unwrap();
    assert_eq!(
        requests[0]["variables"]["filter"]["id"]["in"],
        json!(["u1"])
    );
    assert_eq!(
        requests[0]["variables"]["filter"]["team"]["key"]["eq"],
        json!("MT")
    );
}

#[tokio::test]
async fn state_list_omits_malformed_records_but_id_refresh_fails() {
    let mut broken = linear_node("u2", "MT-2", "Todo");
    broken["state"] = json!(null);

    let page = linear_page(vec![linear_node("u1", "MT-1", "Todo"), broken], false, None);
    let mock = spawn_graphql_mock(vec![MockReply::ok(page)]).await;
    let adapter = adapter(&mock.endpoint());

    // A state-list read drops what it cannot normalize: it was never safe to dispatch.
    let issues = adapter
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .expect("state list tolerates malformed records");
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].identifier, "MT-1");

    // An ID refresh must fail instead, because omission means "no longer visible".
    let err = adapter
        .fetch_issues_by_ids(&["u1".into(), "u2".into()])
        .await
        .expect_err("malformed requested records must fail the call");
    assert_eq!(err.category(), "tracker_response");
}

#[tokio::test]
async fn provider_errors_map_to_portable_categories() {
    let cases: Vec<(MockReply, &str)> = vec![
        (
            MockReply::status(401, json!({ "message": "unauthorized" })),
            "tracker_status",
        ),
        (
            MockReply::status(500, json!({ "message": "boom" })),
            "tracker_status",
        ),
        (
            MockReply::status(429, json!({ "message": "slow down" })),
            "tracker_rate_limited",
        ),
        (
            MockReply::ok(json!({ "errors": [{ "message": "Bad Request" }] })),
            "tracker_response",
        ),
        (
            MockReply::ok(json!({ "errors": [{ "message": "rate limit exceeded" }] })),
            "tracker_rate_limited",
        ),
        (MockReply::ok(json!({ "data": {} })), "tracker_response"),
    ];

    for (reply, expected) in cases {
        let mock = spawn_graphql_mock(vec![reply]).await;
        let err = adapter(&mock.endpoint())
            .fetch_issues_by_states(&["Todo".into()])
            .await
            .expect_err("provider failure surfaces");
        assert_eq!(err.category(), expected);
    }
}

#[tokio::test]
async fn transport_failures_map_to_tracker_request() {
    // Port 1 on loopback refuses connections.
    let err = adapter("http://127.0.0.1:1/graphql")
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .expect_err("connection refused");
    assert_eq!(err.category(), "tracker_request");
    assert!(err.retryable());
}

#[tokio::test]
async fn rate_limit_retry_after_is_surfaced() {
    let mut reply = MockReply::status(429, json!({ "message": "slow down" }));
    reply.headers.push(("retry-after".into(), "30".into()));
    let mock = spawn_graphql_mock(vec![reply]).await;

    let err = adapter(&mock.endpoint())
        .fetch_issues_by_states(&["Todo".into()])
        .await
        .unwrap_err();
    match err {
        symphony::error::TrackerError::TrackerRateLimited { retry_after_ms, .. } => {
            assert_eq!(retry_after_ms, Some(30_000));
        }
        other => panic!("expected a rate-limit error, got {other:?}"),
    }
}

#[tokio::test]
async fn provider_native_tools_execute_host_side() {
    let mock = spawn_graphql_mock(vec![MockReply::ok(json!({
        "data": { "commentCreate": { "success": true, "comment": { "id": "c1", "url": "https://linear.app/c1" } } }
    }))])
    .await;

    let adapter = adapter(&mock.endpoint());
    let issue = symphony::model::Issue {
        id: "u1".into(),
        native_ref: Some(json!({ "issue_id": "u1", "team_id": "team-1" })),
        identifier: "MT-1".into(),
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
    };

    let result = adapter
        .execute_agent_tool(
            "linear_add_comment",
            &json!({ "body": "PR is up." }),
            &symphony::tracker::ToolContext { issue },
        )
        .await;

    assert!(result.success, "tool failed: {}", result.output);

    // The credential travelled in the host-side request, not through the agent.
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests[0]["variables"]["issueId"], json!("u1"));
    assert_eq!(requests[0]["variables"]["body"], json!("PR is up."));
}

#[tokio::test]
async fn provider_native_tools_report_structured_failures() {
    let mock = spawn_graphql_mock(vec![MockReply::status(500, json!({ "message": "boom" }))]).await;
    let adapter = adapter(&mock.endpoint());
    let issue = symphony::model::Issue {
        id: "u1".into(),
        native_ref: None,
        identifier: "MT-1".into(),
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
    };
    let context = symphony::tracker::ToolContext { issue };

    // Invalid arguments never reach the provider.
    let invalid = adapter
        .execute_agent_tool("linear_add_comment", &json!({}), &context)
        .await;
    assert!(!invalid.success);
    assert!(invalid.output.contains("`body` is required"));

    // Transport failures come back as a failed tool result, not a panic.
    let failed = adapter
        .execute_agent_tool("linear_add_comment", &json!({ "body": "x" }), &context)
        .await;
    assert!(!failed.success);
    assert!(failed.output.contains("tracker_status"));

    // Unsupported names still fail cleanly.
    let unsupported = adapter
        .execute_agent_tool("jira_do_something", &json!({}), &context)
        .await;
    assert!(!unsupported.success);
    assert!(unsupported.output.contains("unsupported tool"));
}
