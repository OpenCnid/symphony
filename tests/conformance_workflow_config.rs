//! Workflow and config parsing conformance (SPEC.md section 17.1).
//!
//! Parsing details are unit-tested inside `src/workflow.rs` and `src/config.rs`; this suite covers
//! the behaviours that only appear once a real service is running: path precedence, hot reload, and
//! last-known-good behaviour on an invalid reload.

mod common;

use std::time::Duration;

use serde_json::json;

use symphony::config::ServiceConfig;
use symphony::orchestrator::Effective;
use symphony::workflow;

use common::{issue_record, wait_for, Fixture, WorkflowSpec};

const SETTLE: Duration = Duration::from_secs(20);

#[tokio::test]
async fn workflow_path_precedence_prefers_the_explicit_path() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec::default());

    // An explicit runtime path wins.
    let explicit = workflow::resolve_path(Some(&fixture.workflow_path()));
    assert_eq!(explicit, fixture.workflow_path());

    // Otherwise the cwd default is used.
    assert_eq!(
        workflow::resolve_path(None),
        std::path::PathBuf::from(workflow::DEFAULT_WORKFLOW_FILE)
    );
}

#[tokio::test]
async fn typed_errors_cover_the_documented_failure_classes() {
    let fixture = Fixture::new();

    // Missing file.
    let err = Effective::load(&fixture.path("nope/WORKFLOW.md")).unwrap_err();
    assert_eq!(err.category(), "missing_workflow_file");

    // Invalid YAML front matter.
    std::fs::write(fixture.workflow_path(), "---\nfoo: [unclosed\n---\nbody\n").unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "workflow_parse_error"
    );

    // Front matter that is not a map.
    std::fs::write(fixture.workflow_path(), "---\n- a\n- b\n---\nbody\n").unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "workflow_front_matter_not_a_map"
    );

    // Unsupported tracker kind.
    std::fs::write(
        fixture.workflow_path(),
        "---\ntracker:\n  kind: jira\n---\nbody\n",
    )
    .unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "unsupported_tracker_kind"
    );

    // Missing `tracker.kind` entirely.
    std::fs::write(
        fixture.workflow_path(),
        "---\npolling:\n  interval_ms: 1000\n---\nb\n",
    )
    .unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "invalid_tracker_config"
    );

    // An adapter that rejects its provider config.
    std::fs::write(
        fixture.workflow_path(),
        "---\ntracker:\n  kind: file\n  provider: {}\n---\nb\n",
    )
    .unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "invalid_tracker_config"
    );

    // An empty launch command.
    std::fs::write(
        fixture.workflow_path(),
        format!(
            "---\ntracker:\n  kind: file\n  provider:\n    path: {}\ncodex:\n  command: \"   \"\n---\nb\n",
            common::yaml_quote(&fixture.issues_path().display().to_string())
        ),
    )
    .unwrap();
    assert_eq!(
        Effective::load(&fixture.workflow_path())
            .unwrap_err()
            .category(),
        "invalid_config_value"
    );
}

#[test]
fn adapter_defaults_supply_state_lists_and_home_paths_expand() {
    let home_marker = if cfg!(windows) { "~\\sym" } else { "~/sym" };
    let definition = workflow::parse(&format!(
        "---\ntracker:\n  kind: file\n  provider:\n    path: issues.json\nworkspace:\n  root: \"{}\"\n---\nbody\n",
        home_marker.replace('\\', "\\\\")
    ))
    .unwrap();
    let config = ServiceConfig::from_workflow(&definition).unwrap();

    // The `file` adapter profile documents these defaults.
    assert_eq!(config.tracker.active_states, vec!["Todo", "In Progress"]);
    assert_eq!(config.tracker.terminal_states, vec!["Done", "Canceled"]);

    // `~` expanded to a real absolute path.
    let home = dirs::home_dir().unwrap();
    assert!(config.workspace.root.starts_with(&home));
    assert!(config.workspace.root.ends_with("sym"));
}

#[test]
fn relative_workspace_roots_resolve_against_the_workflow_directory() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow(
        &format!(
            "tracker:\n  kind: file\n  provider:\n    path: {}\nworkspace:\n  root: ./ws",
            common::yaml_quote(&fixture.issues_path().display().to_string())
        ),
        "body",
    );

    let effective = Effective::load(&fixture.workflow_path()).unwrap();
    assert!(effective.config.workspace.root.is_absolute());
    assert!(effective.config.workspace.root.ends_with("ws"));

    // Compare against the workflow's own directory rather than the raw temp path: Windows
    // canonicalization adds a `\\?\` prefix that the loader strips.
    let workflow_dir = effective.config.workspace.root.parent().unwrap();
    assert_eq!(
        workflow_dir.file_name(),
        fixture.dir.path().file_name(),
        "workspace root resolved outside the workflow directory: {}",
        effective.config.workspace.root.display()
    );
}

#[tokio::test]
async fn workflow_changes_are_re_applied_without_restart() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec {
        poll_interval_ms: 150,
        max_concurrent_agents: 4,
        ..Default::default()
    });

    let service = fixture.start_service();
    let before = service.snapshot().await;
    assert_eq!(before.poll_interval_ms, 150);
    assert_eq!(before.max_concurrent_agents, 4);

    fixture.write_workflow_spec(&WorkflowSpec {
        poll_interval_ms: 400,
        max_concurrent_agents: 7,
        ..Default::default()
    });

    wait_for(SETTLE, "the new configuration to be applied", || async {
        let snapshot = service.snapshot().await;
        (snapshot.poll_interval_ms == 400 && snapshot.max_concurrent_agents == 7).then_some(())
    })
    .await;

    service.stop().await;
}

#[tokio::test]
async fn prompt_template_changes_apply_to_future_runs() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        prompt: "FIRST {{ issue.identifier }}",
        ..Default::default()
    });

    let service = fixture.start_service();
    wait_for(SETTLE, "the first prompt", || async {
        fixture.prompts().first().cloned()
    })
    .await;
    assert_eq!(fixture.prompts()[0], "FIRST MT-1");

    fixture.write_workflow_spec(&WorkflowSpec {
        prompt: "SECOND {{ issue.identifier }}",
        ..Default::default()
    });

    wait_for(SETTLE, "a prompt from the new template", || async {
        fixture
            .prompts()
            .iter()
            .any(|p| p.starts_with("SECOND"))
            .then_some(())
    })
    .await;

    service.stop().await;
}

#[tokio::test]
async fn an_invalid_reload_keeps_the_last_known_good_configuration() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([]));
    fixture.write_workflow_spec(&WorkflowSpec {
        poll_interval_ms: 150,
        ..Default::default()
    });

    let service = fixture.start_service();
    assert_eq!(service.snapshot().await.poll_interval_ms, 150);

    // Corrupt the file while the service is running.
    std::fs::write(fixture.workflow_path(), "---\nnot: [valid\n---\nbody\n").unwrap();

    let snapshot = wait_for(SETTLE, "the validation error to surface", || async {
        let snapshot = service.snapshot().await;
        snapshot.validation_error.is_some().then_some(snapshot)
    })
    .await;

    // The service keeps running on the last good configuration.
    assert_eq!(snapshot.poll_interval_ms, 150);
    let error = snapshot.validation_error.unwrap();
    assert!(
        error.contains("workflow_parse_error"),
        "unexpected error: {error}"
    );

    // Fixing the file clears the error without a restart.
    fixture.write_workflow_spec(&WorkflowSpec {
        poll_interval_ms: 250,
        ..Default::default()
    });
    wait_for(SETTLE, "recovery", || async {
        let snapshot = service.snapshot().await;
        (snapshot.validation_error.is_none() && snapshot.poll_interval_ms == 250).then_some(())
    })
    .await;

    service.stop().await;
}

#[tokio::test]
async fn a_template_error_fails_only_the_affected_run() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    // `issue.not_a_field` fails strict rendering.
    fixture.write_workflow_spec(&WorkflowSpec {
        prompt: "{{ issue.not_a_field }}",
        ..Default::default()
    });

    let service = fixture.start_service();
    let retry = wait_for(SETTLE, "the run to fail and retry", || async {
        service
            .snapshot()
            .await
            .retrying
            .into_iter()
            .find(|r| r.error.is_some())
    })
    .await;

    let error = retry.error.unwrap();
    assert!(
        error.contains("template_render_error"),
        "unexpected error: {error}"
    );
    // Dispatch itself is still healthy: only the attempt failed.
    assert!(service.snapshot().await.validation_error.is_none());

    service.stop().await;
}
