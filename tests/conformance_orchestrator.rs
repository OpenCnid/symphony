//! Orchestrator dispatch, reconciliation and retry conformance (SPEC.md sections 17.2 and 17.4).
//!
//! These tests drive the real orchestrator against the `file` tracker adapter and the app-server
//! protocol simulator, so scheduling decisions are observed through the same runtime snapshot
//! operators see.

mod common;

use std::time::Duration;

use serde_json::json;

use common::{issue_record, wait_for, Fixture, WorkflowSpec};

/// Generous ceiling for "the orchestrator should have reacted by now".
const SETTLE: Duration = Duration::from_secs(20);

#[tokio::test]
async fn dispatches_the_highest_priority_eligible_issue_first() {
    let fixture = Fixture::new();
    let mut low = issue_record("MT-9", "Todo");
    low["priority"] = json!(4);
    let mut high = issue_record("MT-1", "Todo");
    high["priority"] = json!(1);
    let mut none = issue_record("MT-5", "Todo");
    none["priority"] = json!(null);
    fixture.write_issues(json!([low, none, high]));

    // One slot plus a session that never finishes pins the first dispatch in place.
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        max_concurrent_agents: 1,
        ..Default::default()
    });

    let service = fixture.start_service();
    let running = wait_for(SETTLE, "one running session", || async {
        let snapshot = service.snapshot().await;
        snapshot.running.first().cloned()
    })
    .await;

    assert_eq!(running.issue_identifier, "MT-1");
    service.stop().await;
}

#[tokio::test]
async fn ineligible_issues_are_never_dispatched() {
    let fixture = Fixture::new();

    let mut undispatchable = issue_record("MT-2", "Todo");
    undispatchable["dispatchable"] = json!(false);

    let mut wrong_label = issue_record("MT-3", "Todo");
    wrong_label["labels"] = json!(["backlog"]);

    let terminal = issue_record("MT-4", "Done");

    let mut eligible = issue_record("MT-1", "Todo");
    // Required-label matching must ignore case and surrounding whitespace.
    eligible["labels"] = json!(["  ReAdY  "]);

    fixture.write_issues(json!([undispatchable, wrong_label, terminal, eligible]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        required_labels: vec!["Ready"],
        ..Default::default()
    });

    let service = fixture.start_service();
    wait_for(SETTLE, "the eligible issue to run", || async {
        service
            .snapshot()
            .await
            .running
            .iter()
            .any(|r| r.issue_identifier == "MT-1")
            .then_some(())
    })
    .await;

    // Give the scheduler several more ticks; nothing else may ever be claimed.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let snapshot = service.snapshot().await;
    let touched: Vec<&str> = snapshot
        .running
        .iter()
        .map(|r| r.issue_identifier.as_str())
        .chain(
            snapshot
                .retrying
                .iter()
                .map(|r| r.issue_identifier.as_str()),
        )
        .collect();
    assert_eq!(touched, vec!["MT-1"], "ineligible issues were claimed");

    service.stop().await;
}

#[tokio::test]
async fn creates_the_deterministic_workspace_and_runs_lifecycle_hooks() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "Todo")]));

    let marker_dir = fixture.path("hookmarks");
    std::fs::create_dir_all(&marker_dir).unwrap();
    let marks = marker_dir.display().to_string().replace('\\', "/");

    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "complete",
        extra: &format!(
            "hooks:\n  after_create: \"echo c >> '{marks}/after_create'\"\n  before_run: \"echo b >> '{marks}/before_run'\"\n  after_run: \"echo a >> '{marks}/after_run'\"\n  timeout_ms: 15000\n"
        ),
        ..Default::default()
    });

    let service = fixture.start_service();
    let workspace = fixture.path("workspaces").join("MT-1");

    wait_for(SETTLE, "all three hooks to have run", || async {
        (marker_dir.join("after_create").is_file()
            && marker_dir.join("before_run").is_file()
            && marker_dir.join("after_run").is_file())
        .then_some(())
    })
    .await;

    // Workspaces are preserved after a successful run.
    assert!(
        workspace.is_dir(),
        "workspace was not created at the deterministic path"
    );
    service.stop().await;
}

#[tokio::test]
async fn normal_exit_schedules_a_continuation_retry() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "complete",
        ..Default::default()
    });

    let service = fixture.start_service();
    let retry = wait_for(SETTLE, "a continuation retry", || async {
        service.snapshot().await.retrying.first().cloned()
    })
    .await;

    assert_eq!(retry.issue_identifier, "MT-1");
    assert_eq!(retry.attempt, 1, "continuation retries start at attempt 1");
    assert_eq!(retry.error, None, "a clean exit is not an error");
    assert_eq!(
        retry.issue_url.as_deref(),
        Some("https://tracker.test/MT-1"),
        "retry rows carry the tracker URL"
    );

    // The first turn carries the rendered task prompt.
    let prompts = fixture.prompts();
    assert_eq!(prompts[0], "Work on MT-1: Work on MT-1");
    service.stop().await;
}

#[tokio::test]
async fn continuation_turns_do_not_resend_the_task_prompt() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "complete",
        // Three turns inside one worker lifetime on the same live thread.
        max_turns: 3,
        ..Default::default()
    });

    let service = fixture.start_service();
    wait_for(SETTLE, "three turns", || async {
        (fixture.prompts().len() >= 3).then_some(())
    })
    .await;
    service.stop().await;

    let prompts = fixture.prompts();
    assert_eq!(prompts[0], "Work on MT-1: Work on MT-1");
    for continuation in &prompts[1..3] {
        assert_ne!(continuation, &prompts[0], "the task prompt was resent");
        assert!(
            continuation.contains("Continue working on the same issue"),
            "unexpected continuation prompt: {continuation}"
        );
    }
}

#[tokio::test]
async fn failed_runs_retry_with_backoff_and_carry_the_error() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "fail",
        ..Default::default()
    });

    let service = fixture.start_service();
    let retry = wait_for(SETTLE, "a failure retry", || async {
        service
            .snapshot()
            .await
            .retrying
            .into_iter()
            .find(|r| r.error.is_some())
    })
    .await;

    assert_eq!(retry.attempt, 1);
    let error = retry.error.unwrap();
    assert!(error.contains("turn_failed"), "unexpected error: {error}");

    // 10s base backoff, so the first retry is scheduled well into the future.
    let delay = (retry.due_at - chrono::Utc::now()).num_milliseconds();
    assert!(delay > 5_000, "expected a backoff delay, got {delay}ms");

    service.stop().await;
}

#[tokio::test]
async fn stall_detection_terminates_the_run_and_schedules_a_retry() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        stall_timeout_ms: 400,
        ..Default::default()
    });

    let service = fixture.start_service();
    let retry = wait_for(SETTLE, "the stalled run to be retried", || async {
        service.snapshot().await.retrying.into_iter().next()
    })
    .await;

    assert_eq!(retry.issue_identifier, "MT-1");
    let error = retry.error.expect("a stall is an error");
    assert!(error.contains("stalled"), "unexpected error: {error}");

    let snapshot = service.snapshot().await;
    assert!(
        snapshot.running.is_empty(),
        "the stalled worker was not stopped"
    );
    service.stop().await;
}

#[tokio::test]
async fn terminal_transition_stops_the_run_and_cleans_the_workspace() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    let service = fixture.start_service();
    let workspace = fixture.path("workspaces").join("MT-1");
    wait_for(SETTLE, "the run to start", || async {
        (!service.snapshot().await.running.is_empty() && workspace.is_dir()).then_some(())
    })
    .await;

    // An operator moves the ticket to a terminal state.
    fixture.write_issues(json!([issue_record("MT-1", "Done")]));

    wait_for(SETTLE, "the workspace to be cleaned", || async {
        let snapshot = service.snapshot().await;
        (snapshot.running.is_empty() && snapshot.retrying.is_empty() && !workspace.exists())
            .then_some(())
    })
    .await;

    service.stop().await;
}

#[tokio::test]
async fn non_active_transition_stops_the_run_without_cleaning_the_workspace() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    let service = fixture.start_service();
    let workspace = fixture.path("workspaces").join("MT-1");
    wait_for(SETTLE, "the run to start", || async {
        (!service.snapshot().await.running.is_empty() && workspace.is_dir()).then_some(())
    })
    .await;

    // `Blocked` is neither active nor terminal: stop the run, keep the workspace.
    fixture.write_issues(json!([issue_record("MT-1", "Blocked")]));

    wait_for(SETTLE, "the run to stop", || async {
        let snapshot = service.snapshot().await;
        (snapshot.running.is_empty() && snapshot.retrying.is_empty()).then_some(())
    })
    .await;

    assert!(
        workspace.is_dir(),
        "a non-active transition must preserve the workspace"
    );
    service.stop().await;
}

#[tokio::test]
async fn slot_exhaustion_requeues_a_retry_with_an_explicit_reason() {
    let fixture = Fixture::new();

    // MT-1 sorts first, finishes immediately and queues a 1s continuation retry.
    let mut fast = issue_record("MT-1", "In Progress");
    fast["priority"] = json!(1);
    // MT-2 sorts second and then occupies the only slot indefinitely.
    let mut hog = issue_record("MT-2", "In Progress");
    hog["priority"] = json!(2);

    fixture.write_issues(json!([fast, hog]));
    fixture.write_workflow_spec(&WorkflowSpec {
        // Every turn takes ~3s, so the sequence is: MT-1 runs and exits, its 1s continuation retry
        // is queued, MT-2 claims the only slot on the next tick, and the retry then comes due with
        // nothing free.
        behavior: "complete",
        max_concurrent_agents: 1,
        poll_interval_ms: 120,
        mock_env: vec![("MOCK_CODEX_DELAY_MS", "3000")],
        ..Default::default()
    });

    let service = fixture.start_service();
    let requeued = wait_for(SETTLE, "a slot-exhaustion requeue", || async {
        service
            .snapshot()
            .await
            .retrying
            .into_iter()
            .find(|r| r.error.as_deref() == Some("no available orchestrator slots"))
    })
    .await;

    assert!(requeued.attempt >= 2, "a requeue increments the attempt");
    service.stop().await;
}

#[tokio::test]
async fn startup_sweep_removes_workspaces_for_terminal_issues() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-7", "Done")]));
    fixture.write_workflow_spec(&WorkflowSpec::default());

    // A workspace left behind by a previous process.
    let stale = fixture.path("workspaces").join("MT-7");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("leftover.txt"), b"stale").unwrap();

    let service = fixture.start_service();
    wait_for(SETTLE, "the stale workspace to be swept", || async {
        (!stale.exists()).then_some(())
    })
    .await;
    service.stop().await;
}

#[tokio::test]
async fn snapshot_reports_sessions_tokens_and_rate_limits() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        mock_env: vec![("MOCK_CODEX_TOKENS_PER_TURN", "250")],
        ..Default::default()
    });

    let service = fixture.start_service();
    let snapshot = wait_for(SETTLE, "token totals to arrive", || async {
        let snapshot = service.snapshot().await;
        (snapshot.codex_totals.total_tokens > 0).then_some(snapshot)
    })
    .await;

    assert_eq!(snapshot.counts.running, 1);
    let row = &snapshot.running[0];
    assert_eq!(row.issue_identifier, "MT-1");
    assert_eq!(row.state, "In Progress");
    assert_eq!(row.turn_count, 1);
    assert!(row
        .session_id
        .as_deref()
        .unwrap()
        .starts_with("mock-thread-1-"));
    assert_eq!(row.tokens.total_tokens, 250);
    assert_eq!(snapshot.codex_totals.total_tokens, 250);
    assert!(snapshot.codex_totals.seconds_running > 0.0);
    assert!(
        snapshot.rate_limits.is_some(),
        "rate limits were not tracked"
    );
    assert!(snapshot.validation_error.is_none());

    service.stop().await;
}

#[tokio::test]
async fn snapshot_reports_unavailable_after_shutdown() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec::default());

    let service = fixture.start_service();
    service.snapshot().await;
    service.stop().await;

    let err = service
        .handle
        .snapshot(Duration::from_millis(500))
        .await
        .expect_err("a stopped orchestrator cannot answer");
    assert_eq!(err.as_str(), "unavailable");
}

#[tokio::test]
async fn reconciliation_with_nothing_running_is_a_no_op() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "Done")]));
    fixture.write_workflow_spec(&WorkflowSpec::default());

    let service = fixture.start_service();
    // Several ticks with no eligible work must leave the runtime completely idle.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let snapshot = service.snapshot().await;
    assert_eq!(snapshot.counts.running, 0);
    assert_eq!(snapshot.counts.retrying, 0);
    assert!(snapshot.validation_error.is_none());
    service.stop().await;
}

#[tokio::test]
async fn a_never_moving_issue_is_suspended_instead_of_looping_forever() {
    // SPEC.md section 7.1 re-dispatches after every clean worker exit. When the workflow never
    // moves the ticket out of an active state that loop is unbounded, and each pass spawns a fresh
    // agent process -- observed in practice as a process storm. The guard bounds it.
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "complete",
        poll_interval_ms: 100,
        max_continuations_per_issue: 3,
        ..Default::default()
    });

    let service = fixture.start_service();

    // The guard reports itself, so operators can see why an issue stopped moving.
    let suspended = wait_for(SETTLE, "the continuation guard to trip", || async {
        service.snapshot().await.suspended.into_iter().next()
    })
    .await;
    assert_eq!(suspended.issue_identifier, "MT-1");
    assert_eq!(suspended.state, "in progress");

    tokio::time::sleep(Duration::from_millis(800)).await;
    let snapshot = service.snapshot().await;
    assert_eq!(
        snapshot.counts.running, 0,
        "dispatch resumed while suspended"
    );
    assert_eq!(snapshot.counts.retrying, 0);

    // Dispatch counts are bounded by the cap rather than growing without limit.
    let turns = fixture.prompts().len();
    assert!(
        turns <= 6,
        "issue was dispatched {turns} times despite a cap of 3"
    );

    // Moving the ticket clears the trip, so an operator (or the agent) can resume work.
    fixture.write_issues(json!([issue_record("MT-1", "Todo")]));
    wait_for(SETTLE, "work to resume after the state changes", || async {
        let snapshot = service.snapshot().await;
        (snapshot.counts.running > 0 || snapshot.counts.retrying > 0).then_some(())
    })
    .await;

    service.stop().await;
}
