//! Workspace management and safety invariants (SPEC.md section 9).
//!
//! Every per-issue workspace lives directly beneath the configured root under a sanitized,
//! collision-resistant directory name. Workspaces are reused across runs and are removed only when
//! the tracker reports the issue reached a terminal state.

use std::path::{Path, PathBuf};

use crate::config::{HookName, HooksConfig, WorkspaceConfig};
use crate::error::WorkspaceError;
use crate::hooks::{self, HookOutcome};
use crate::model::workspace_key;

/// Filesystem workspace assigned to one issue identifier (SPEC.md section 4.1.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Absolute workspace path.
    pub path: PathBuf,
    /// Collision-resistant sanitized issue identifier used as the directory name.
    pub workspace_key: String,
    /// True only when this call created the directory; gates the `after_create` hook.
    pub created_now: bool,
}

/// Maps issue identifiers to workspace paths and owns their lifecycle.
#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
    hooks: HooksConfig,
}

impl WorkspaceManager {
    /// Build a manager for the current effective configuration.
    pub fn new(workspace: &WorkspaceConfig, hooks: &HooksConfig) -> Self {
        Self {
            root: workspace.root.clone(),
            hooks: hooks.clone(),
        }
    }

    /// Configured workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compute the workspace path for an identifier without touching the filesystem.
    ///
    /// Enforces invariant 2 from SPEC.md section 9.5: the result must stay under the root.
    pub fn path_for(&self, issue_identifier: &str) -> Result<PathBuf, WorkspaceError> {
        let key = workspace_key(issue_identifier);
        let path = crate::config::normalize_path(&self.root.join(&key));
        assert_inside_root(&self.root, &path)?;
        Ok(path)
    }

    /// Create or reuse the workspace for an issue (SPEC.md section 9.2).
    ///
    /// Runs `after_create` only when this call created the directory; a failing `after_create` is
    /// fatal and the freshly created directory is removed so the next attempt starts clean.
    pub async fn create_for_issue(
        &self,
        issue_identifier: &str,
    ) -> Result<Workspace, WorkspaceError> {
        let key = workspace_key(issue_identifier);
        let path = self.path_for(issue_identifier)?;

        std::fs::create_dir_all(&self.root).map_err(|e| WorkspaceError::CreateFailed {
            message: format!(
                "workspace root {} could not be created: {e}",
                self.root.display()
            ),
        })?;

        let created_now = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => false,
            Ok(_) => {
                // A file or symlink squatting on the workspace path is never safe to hand to an
                // agent, and silently deleting it could destroy operator data.
                return Err(WorkspaceError::NotADirectory {
                    message: format!(
                        "workspace path {} exists but is not a directory",
                        path.display()
                    ),
                });
            }
            Err(_) => {
                std::fs::create_dir(&path).map_err(|e| WorkspaceError::CreateFailed {
                    message: format!("workspace {} could not be created: {e}", path.display()),
                })?;
                true
            }
        };

        let workspace = Workspace {
            path,
            workspace_key: key,
            created_now,
        };

        if created_now {
            let outcome = hooks::run(
                &self.hooks,
                HookName::AfterCreate,
                &workspace.path,
                issue_identifier,
            )
            .await;
            if !outcome.is_ok() {
                // The directory was brand new, so removing it is safe and avoids leaving a
                // half-bootstrapped workspace behind (SPEC.md section 9.3).
                let _ = remove_dir_all_retrying(&workspace.path).await;
                return Err(hooks::fatal_error(HookName::AfterCreate, &outcome));
            }
        }

        tracing::debug!(
            issue_identifier = %issue_identifier,
            workspace = %workspace.path.display(),
            created_now,
            "workspace ready"
        );

        Ok(workspace)
    }

    /// Run `before_run` for an attempt. A failure aborts the attempt (SPEC.md section 9.4).
    pub async fn run_before_run(
        &self,
        workspace: &Workspace,
        issue_identifier: &str,
    ) -> Result<(), WorkspaceError> {
        let outcome = hooks::run(
            &self.hooks,
            HookName::BeforeRun,
            &workspace.path,
            issue_identifier,
        )
        .await;
        if outcome.is_ok() {
            Ok(())
        } else {
            Err(hooks::fatal_error(HookName::BeforeRun, &outcome))
        }
    }

    /// Run `after_run` for an attempt. Failures are logged by the hook runner and ignored here.
    pub async fn run_after_run(&self, workspace: &Workspace, issue_identifier: &str) {
        let _: HookOutcome = hooks::run(
            &self.hooks,
            HookName::AfterRun,
            &workspace.path,
            issue_identifier,
        )
        .await;
    }

    /// Remove the workspace for a terminal issue (SPEC.md sections 8.5 and 8.6).
    ///
    /// `before_remove` runs first when the directory exists; its failures are logged and ignored,
    /// and cleanup proceeds regardless.
    pub async fn cleanup_for_issue(&self, issue_identifier: &str) {
        let path = match self.path_for(issue_identifier) {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!(
                    issue_identifier = %issue_identifier,
                    outcome = "failed",
                    reason = %e,
                    "workspace cleanup skipped"
                );
                return;
            }
        };

        if !path.is_dir() {
            return;
        }

        let _: HookOutcome =
            hooks::run(&self.hooks, HookName::BeforeRemove, &path, issue_identifier).await;

        match remove_dir_all_retrying(&path).await {
            Ok(()) => tracing::info!(
                issue_identifier = %issue_identifier,
                workspace = %path.display(),
                outcome = "completed",
                "workspace cleaned"
            ),
            Err(e) => tracing::warn!(
                issue_identifier = %issue_identifier,
                workspace = %path.display(),
                outcome = "failed",
                reason = %e,
                "workspace cleanup failed"
            ),
        }
    }
}

/// How many times to attempt a workspace removal before reporting it as failed.
const REMOVE_ATTEMPTS: u32 = 20;
/// Delay between removal attempts.
const REMOVE_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// `remove_dir_all` with a bounded retry.
///
/// Windows releases a terminated process's handles asynchronously, so a directory that was a
/// child's `cwd` stays locked for a short window after `wait` returns and removal fails with
/// `ERROR_SHARING_VIOLATION`. Every workspace removal follows a `before_remove` hook (or, on the
/// rollback path, a failed `after_create`), so without this a hook-using workflow would leak every
/// workspace it ever cleaned up. One retry is enough in practice; the budget is generous because
/// cleanup is not latency-critical.
async fn remove_dir_all_retrying(path: &Path) -> std::io::Result<()> {
    let mut attempt = 1;
    loop {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if attempt >= REMOVE_ATTEMPTS => return Err(e),
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(REMOVE_RETRY_DELAY).await;
            }
        }
    }
}

/// Enforce invariant 2 from SPEC.md section 9.5: `path` must sit under `root`.
///
/// Both sides are compared as normalized absolute paths, and the workspace must be a strict
/// descendant, so a key that resolves back to the root itself is rejected too.
pub fn assert_inside_root(root: &Path, path: &Path) -> Result<(), WorkspaceError> {
    let root = crate::config::normalize_path(root);
    let path = crate::config::normalize_path(path);
    if path != root && path.starts_with(&root) {
        Ok(())
    } else {
        Err(WorkspaceError::OutsideRoot {
            message: format!(
                "workspace path {} is not inside workspace root {}",
                path.display(),
                root.display()
            ),
        })
    }
}

/// Enforce invariant 1 from SPEC.md section 9.5: the agent's `cwd` must be the workspace path.
pub fn assert_cwd_is_workspace(workspace_path: &Path, cwd: &Path) -> Result<(), WorkspaceError> {
    let expected = crate::config::normalize_path(workspace_path);
    let actual = crate::config::normalize_path(cwd);
    if expected == actual {
        Ok(())
    } else {
        Err(WorkspaceError::OutsideRoot {
            message: format!(
                "agent cwd {} does not match workspace path {}",
                actual.display(),
                expected.display()
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_HOOK_TIMEOUT_MS;

    fn manager(root: &Path, hooks: HooksConfig) -> WorkspaceManager {
        WorkspaceManager::new(
            &WorkspaceConfig {
                root: root.to_path_buf(),
            },
            &hooks,
        )
    }

    fn default_hooks() -> HooksConfig {
        HooksConfig {
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn creates_then_reuses_workspace() {
        let root = tempfile::tempdir().unwrap();
        let mgr = manager(root.path(), default_hooks());

        let first = mgr.create_for_issue("MT-649").await.unwrap();
        assert!(first.created_now);
        assert!(first.path.is_dir());
        assert_eq!(first.path, root.path().join("MT-649"));

        let second = mgr.create_for_issue("MT-649").await.unwrap();
        assert!(!second.created_now);
        assert_eq!(first.path, second.path);
    }

    #[tokio::test]
    async fn after_create_runs_only_on_creation() {
        let root = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            after_create: Some("echo created >> hook.log".into()),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);

        let ws = mgr.create_for_issue("A-1").await.unwrap();
        let log = ws.path.join("hook.log");
        let after_first = std::fs::read_to_string(&log).unwrap();
        assert_eq!(after_first.lines().count(), 1);

        mgr.create_for_issue("A-1").await.unwrap();
        let after_second = std::fs::read_to_string(&log).unwrap();
        assert_eq!(after_second.lines().count(), 1, "hook re-ran on reuse");
    }

    #[tokio::test]
    async fn failing_after_create_is_fatal_and_removes_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            after_create: Some("exit 7".into()),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);

        let err = mgr.create_for_issue("A-1").await.unwrap_err();
        assert_eq!(err.category(), "workspace_hook_failed");
        assert!(!root.path().join("A-1").exists());
    }

    #[tokio::test]
    async fn failing_before_run_aborts_the_attempt() {
        let root = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            before_run: Some("exit 1".into()),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);
        let ws = mgr.create_for_issue("A-1").await.unwrap();
        let err = mgr.run_before_run(&ws, "A-1").await.unwrap_err();
        assert_eq!(err.category(), "workspace_hook_failed");
    }

    #[tokio::test]
    async fn failing_after_run_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            after_run: Some("exit 1".into()),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);
        let ws = mgr.create_for_issue("A-1").await.unwrap();
        // Returns unit: a failure here must not be observable to the caller.
        mgr.run_after_run(&ws, "A-1").await;
        assert!(ws.path.is_dir());
    }

    #[tokio::test]
    async fn cleanup_runs_before_remove_then_deletes() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("before_remove_ran");
        let hooks = HooksConfig {
            // Written outside the workspace so it survives the deletion.
            before_remove: Some(format!(
                "echo ran > \"{}\"",
                marker.display().to_string().replace('\\', "/")
            )),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);
        let ws = mgr.create_for_issue("A-1").await.unwrap();
        assert!(ws.path.is_dir());

        mgr.cleanup_for_issue("A-1").await;
        assert!(!ws.path.exists());
        assert!(marker.is_file(), "before_remove hook did not run");
    }

    #[tokio::test]
    async fn cleanup_ignores_before_remove_failure() {
        let root = tempfile::tempdir().unwrap();
        let hooks = HooksConfig {
            before_remove: Some("exit 9".into()),
            timeout_ms: 10_000,
            ..Default::default()
        };
        let mgr = manager(root.path(), hooks);
        mgr.create_for_issue("A-1").await.unwrap();
        mgr.cleanup_for_issue("A-1").await;
        assert!(!root.path().join("A-1").exists());
    }

    #[tokio::test]
    async fn removal_of_a_missing_path_succeeds_immediately() {
        let root = tempfile::tempdir().unwrap();
        remove_dir_all_retrying(&root.path().join("never-existed"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn removal_gives_up_instead_of_retrying_forever() {
        // A regular file can never be removed by `remove_dir_all`, so this exhausts the budget.
        // The three cleanup tests above cover the race the retry exists for -- on Windows they
        // fail without it, because a hook's `cwd` stays locked briefly after the hook is reaped.
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, b"x").unwrap();

        let started = std::time::Instant::now();
        let err = remove_dir_all_retrying(&file).await.unwrap_err();
        assert_ne!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(
            started.elapsed() < REMOVE_RETRY_DELAY * (REMOVE_ATTEMPTS + 4),
            "retry budget was not bounded"
        );
        assert!(file.is_file(), "the file must be left alone");
    }

    #[tokio::test]
    async fn non_directory_at_workspace_path_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("A-1"), b"squatter").unwrap();
        let mgr = manager(root.path(), default_hooks());
        let err = mgr.create_for_issue("A-1").await.unwrap_err();
        assert_eq!(err.category(), "workspace_not_a_directory");
    }

    #[test]
    fn traversal_identifiers_cannot_escape_the_root() {
        let root = tempfile::tempdir().unwrap();
        let mgr = manager(root.path(), default_hooks());
        // `..` is not an allowed workspace character, so it is sanitized before it can escape.
        let path = mgr.path_for("../../etc").unwrap();
        assert!(path.starts_with(root.path()));
        assert!(assert_inside_root(root.path(), &path).is_ok());
    }

    #[test]
    fn out_of_root_paths_are_rejected() {
        let root = Path::new("/srv/workspaces");
        assert!(assert_inside_root(root, Path::new("/srv/workspaces/A-1")).is_ok());
        assert!(assert_inside_root(root, Path::new("/srv/other/A-1")).is_err());
        assert!(assert_inside_root(root, Path::new("/srv/workspaces")).is_err());
        assert!(assert_inside_root(root, Path::new("/srv/workspaces/../escape")).is_err());
    }

    #[test]
    fn cwd_must_equal_the_workspace_path() {
        let ws = Path::new("/srv/workspaces/A-1");
        assert!(assert_cwd_is_workspace(ws, Path::new("/srv/workspaces/./A-1")).is_ok());
        assert!(assert_cwd_is_workspace(ws, Path::new("/srv/workspaces")).is_err());
    }
}
