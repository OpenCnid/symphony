//! Workspace lifecycle hooks (SPEC.md section 9.4).
//!
//! Hooks are arbitrary shell scripts taken from `WORKFLOW.md`. They are fully trusted
//! configuration, they run with the workspace directory as `cwd`, and they are always bounded by
//! `hooks.timeout_ms` so a hanging script cannot wedge the orchestrator.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::time::timeout;

use crate::config::{HookName, HooksConfig};
use crate::error::WorkspaceError;
use crate::shell;
use crate::util::{single_line, truncate_for_log};

/// Maximum characters of hook output retained for logs.
const MAX_LOGGED_OUTPUT_CHARS: usize = 800;

/// Outcome of one hook execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    /// No script was configured for this hook.
    Skipped,
    /// The script exited zero.
    Succeeded,
    /// The script exited non-zero.
    Failed {
        /// Process exit code, when the platform reported one.
        code: Option<i32>,
        /// Truncated combined output.
        output: String,
    },
    /// The script exceeded `hooks.timeout_ms` and was killed.
    TimedOut {
        /// The configured timeout, in milliseconds.
        timeout_ms: u64,
    },
    /// The script could not be launched at all.
    LaunchFailed {
        /// Human-readable detail.
        message: String,
    },
}

impl HookOutcome {
    /// True when the hook ran to completion successfully, or was not configured.
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Skipped | Self::Succeeded)
    }

    /// Human-readable failure reason, or `None` when the hook did not fail.
    pub fn failure_reason(&self) -> Option<String> {
        match self {
            Self::Skipped | Self::Succeeded => None,
            Self::Failed { code, output } => Some(match code {
                Some(c) => format!("exit_code={c} output={output}"),
                None => format!("terminated_by_signal output={output}"),
            }),
            Self::TimedOut { timeout_ms } => Some(format!("timed out after {timeout_ms}ms")),
            Self::LaunchFailed { message } => Some(message.clone()),
        }
    }
}

/// Run one workspace lifecycle hook.
///
/// The caller decides what a failure means: `after_create` and `before_run` failures are fatal,
/// while `after_run` and `before_remove` failures are logged and ignored.
pub async fn run(
    hooks: &HooksConfig,
    hook: HookName,
    workspace_path: &Path,
    issue_identifier: &str,
) -> HookOutcome {
    let Some(script) = hooks.script(hook) else {
        return HookOutcome::Skipped;
    };

    let Some(shell) = shell::resolve() else {
        let outcome = HookOutcome::LaunchFailed {
            message: "no launcher shell (bash/sh) is available on this host".into(),
        };
        log_failure(hook, workspace_path, issue_identifier, &outcome);
        return outcome;
    };

    tracing::info!(
        issue_identifier = %issue_identifier,
        hook = hook.as_str(),
        workspace = %workspace_path.display(),
        shell = %shell.describe(),
        "hook started"
    );

    let mut command = shell::command(&shell, script, workspace_path, &[]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let outcome = HookOutcome::LaunchFailed {
                message: format!("could not spawn hook shell: {e}"),
            };
            log_failure(hook, workspace_path, issue_identifier, &outcome);
            return outcome;
        }
    };

    // Drain both pipes on their own tasks so a chatty hook cannot deadlock on a full pipe while
    // we wait for the exit status.
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_string(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = String::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_string(&mut buf).await;
        }
        buf
    });

    let outcome = match timeout(Duration::from_millis(hooks.timeout_ms), child.wait()).await {
        Err(_) => {
            // The borrow on `child` ended with the timeout, so the process can be killed here.
            // A hook that spawned background work must go with it, or it keeps our pipes open.
            shell::kill_tree(&mut child).await;
            out_task.abort();
            err_task.abort();
            HookOutcome::TimedOut {
                timeout_ms: hooks.timeout_ms,
            }
        }
        Ok(Err(e)) => HookOutcome::LaunchFailed {
            message: format!("could not wait for hook: {e}"),
        },
        Ok(Ok(status)) => {
            let out = out_task.await.unwrap_or_default();
            let err = err_task.await.unwrap_or_default();
            if status.success() {
                HookOutcome::Succeeded
            } else {
                HookOutcome::Failed {
                    code: status.code(),
                    output: truncate_for_log(
                        &single_line(&format!("{out}\n{err}")),
                        MAX_LOGGED_OUTPUT_CHARS,
                    ),
                }
            }
        }
    };

    match &outcome {
        HookOutcome::Succeeded => tracing::info!(
            issue_identifier = %issue_identifier,
            hook = hook.as_str(),
            outcome = "completed",
            "hook completed"
        ),
        _ => log_failure(hook, workspace_path, issue_identifier, &outcome),
    }

    outcome
}

/// Convert a fatal hook outcome into a workspace error.
pub fn fatal_error(hook: HookName, outcome: &HookOutcome) -> WorkspaceError {
    WorkspaceError::HookFailed {
        message: format!(
            "{} hook failed: {}",
            hook.as_str(),
            outcome
                .failure_reason()
                .unwrap_or_else(|| "unknown error".into())
        ),
    }
}

fn log_failure(
    hook: HookName,
    workspace_path: &Path,
    issue_identifier: &str,
    outcome: &HookOutcome,
) {
    tracing::error!(
        issue_identifier = %issue_identifier,
        hook = hook.as_str(),
        workspace = %workspace_path.display(),
        outcome = "failed",
        fatal = hook.is_fatal(),
        reason = %outcome.failure_reason().unwrap_or_default(),
        "hook failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks_with(script: &str, timeout_ms: u64) -> HooksConfig {
        HooksConfig {
            before_run: Some(script.to_string()),
            timeout_ms,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn missing_script_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            timeout_ms: 1000,
            ..Default::default()
        };
        let outcome = run(&hooks, HookName::BeforeRun, dir.path(), "A-1").await;
        assert_eq!(outcome, HookOutcome::Skipped);
        assert!(outcome.is_ok());
    }

    #[tokio::test]
    async fn successful_script_reports_success() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks_with("echo hello", 10_000);
        let outcome = run(&hooks, HookName::BeforeRun, dir.path(), "A-1").await;
        assert_eq!(outcome, HookOutcome::Succeeded);
    }

    #[tokio::test]
    async fn failing_script_reports_exit_code_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks_with("echo boom && exit 3", 10_000);
        let outcome = run(&hooks, HookName::BeforeRun, dir.path(), "A-1").await;
        match outcome {
            HookOutcome::Failed { code, output } => {
                assert_eq!(code, Some(3));
                assert!(output.contains("boom"), "unexpected output: {output}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn slow_script_times_out() {
        let shell = shell::resolve().unwrap();
        let script = if shell.posix {
            "sleep 5"
        } else {
            "timeout /T 5 /NOBREAK"
        };
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks_with(script, 300);
        let outcome = run(&hooks, HookName::BeforeRun, dir.path(), "A-1").await;
        assert!(
            matches!(outcome, HookOutcome::TimedOut { .. }),
            "got {outcome:?}"
        );
        assert!(!outcome.is_ok());
    }

    #[tokio::test]
    async fn hook_runs_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks_with("echo marker > marker.txt", 10_000);
        let outcome = run(&hooks, HookName::BeforeRun, dir.path(), "A-1").await;
        assert_eq!(outcome, HookOutcome::Succeeded);
        assert!(dir.path().join("marker.txt").is_file());
    }
}
