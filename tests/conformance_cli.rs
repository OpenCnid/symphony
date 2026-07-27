//! CLI and host lifecycle conformance (SPEC.md section 17.7).

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use common::{issue_record, symphony_path, Fixture, WorkflowSpec};

/// Run the CLI to completion in `cwd`, returning `(exit_code, stdout, stderr)`.
fn run(cwd: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(symphony_path())
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .expect("cli runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn help_and_version_exit_successfully() {
    let dir = tempfile::tempdir().unwrap();

    let (code, stdout, _) = run(dir.path(), &["--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("path-to-WORKFLOW.md"));
    assert!(stdout.contains("--port"));

    let (code, stdout, _) = run(dir.path(), &["--version"]);
    assert_eq!(code, 0);
    assert!(stdout.starts_with("symphony "));
}

#[test]
fn a_missing_default_workflow_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (code, _, stderr) = run(dir.path(), &[]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("no `WORKFLOW.md` in the current directory"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn a_nonexistent_explicit_workflow_path_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (code, _, stderr) = run(dir.path(), &["definitely/not/here/WORKFLOW.md"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("does not exist"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn startup_validation_failure_is_surfaced_and_exits_nonzero() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.workflow_path(),
        "---\ntracker:\n  kind: jira\n---\nbody\n",
    )
    .unwrap();

    let (code, _, stderr) = run(fixture.dir.path(), &["WORKFLOW.md"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("startup validation failed") && stderr.contains("unsupported_tracker_kind"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn usage_errors_exit_with_code_two() {
    let dir = tempfile::tempdir().unwrap();

    let (code, _, stderr) = run(dir.path(), &["--nope"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("unknown option"));

    let (code, _, stderr) = run(dir.path(), &["--port", "not-a-number"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("--port"));

    let (code, _, stderr) = run(dir.path(), &["a.md", "b.md"]);
    assert_eq!(code, 2);
    assert!(stderr.contains("unexpected extra argument"));
}

#[test]
fn the_cli_uses_the_default_workflow_and_serves_the_requested_port() {
    let fixture = Fixture::new();
    fixture.write_issues(json!([issue_record("MT-1", "In Progress")]));
    fixture.write_workflow_spec(&WorkflowSpec {
        behavior: "stall",
        ..Default::default()
    });

    // A fixed loopback port, chosen high enough to be free in practice.
    let port = 47_331;
    let mut child = Command::new(symphony_path())
        .args(["--port", &port.to_string()])
        .current_dir(fixture.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("cli starts");

    let url = format!("http://127.0.0.1:{port}/api/v1/state");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut body = None;
    while Instant::now() < deadline {
        if let Ok(response) = reqwest::blocking::get(&url) {
            if response.status() == 200 {
                let value: serde_json::Value = response.json().unwrap();
                if value["counts"]["running"] == json!(1) {
                    body = Some(value);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let body = body.expect("the CLI served the API and dispatched work using ./WORKFLOW.md");
    assert_eq!(body["running"][0]["issue_identifier"], json!("MT-1"));

    // Terminating the host is the operator's normal stop path.
    //
    // On Unix, SIGTERM is delivered and the process must exit zero. Windows has no portable way to
    // deliver a console signal to a non-console child, so the assertion there is limited to the
    // process being killable.
    #[cfg(unix)]
    {
        let killed = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(killed.success());
        let status = child.wait().expect("child exits");
        assert_eq!(status.code(), Some(0), "SIGTERM should shut down cleanly");
    }

    #[cfg(not(unix))]
    {
        child.kill().expect("child is killable");
        let _ = child.wait();
    }
}
