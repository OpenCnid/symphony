//! `WORKFLOW.md` change detection (SPEC.md section 6.2).
//!
//! The watcher only nudges the orchestrator; the orchestrator itself re-reads and re-validates the
//! file. That keeps reload logic in one place and means a missed filesystem event only delays a
//! reload until the next poll tick, which also re-validates.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::orchestrator::OrchestratorHandle;

/// Collapse bursts of filesystem events (editors often write, rename and chmod in sequence).
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Start watching the directory containing `workflow_path`.
///
/// The returned watcher must be kept alive for the watch to remain active.
pub fn spawn(
    workflow_path: &Path,
    handle: OrchestratorHandle,
) -> Result<RecommendedWatcher, notify::Error> {
    let absolute =
        std::fs::canonicalize(workflow_path).unwrap_or_else(|_| workflow_path.to_path_buf());
    let file_name: Option<OsString> = absolute.file_name().map(|n| n.to_os_string());
    let directory: PathBuf = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let last_notified = Mutex::new(Instant::now() - DEBOUNCE);

    let mut watcher = RecommendedWatcher::new(
        move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            if !event.kind.is_modify() && !event.kind.is_create() && !event.kind.is_remove() {
                return;
            }
            // Editors frequently write through a temp file and rename, so match on the file name
            // rather than requiring the exact path to appear in the event.
            let touched = event
                .paths
                .iter()
                .any(|path| match (&file_name, path.file_name()) {
                    (Some(wanted), Some(actual)) => wanted == actual,
                    _ => false,
                });
            if !touched {
                return;
            }

            if let Ok(mut last) = last_notified.lock() {
                if last.elapsed() < DEBOUNCE {
                    return;
                }
                *last = Instant::now();
            }

            tracing::info!(outcome = "detected", "workflow file changed");
            handle.notify_workflow_changed();
        },
        Config::default(),
    )?;

    // Watching the directory (not the file) survives atomic-rename saves that replace the inode.
    watcher.watch(&directory, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}
