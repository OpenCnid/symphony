//! Launcher shell resolution for workspace hooks and the coding-agent subprocess.
//!
//! SPEC.md sections 9.4 and 10.1 call for a POSIX login shell (`bash -lc` / `sh -lc`) with the
//! workspace directory as `cwd`. This module resolves that shell once per process and documents the
//! Windows fallback used when no POSIX shell is installed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::process::Command;

/// A resolved launcher shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    /// Absolute path to the shell executable.
    pub program: PathBuf,
    /// Flags placed before the script argument (`-lc`, or `/C` for the `cmd.exe` fallback).
    pub args: Vec<String>,
    /// True when the resolved shell is POSIX (`bash` or `sh`).
    pub posix: bool,
}

impl Shell {
    /// Human-readable descriptor used in logs and error messages.
    pub fn describe(&self) -> String {
        format!("{} {}", self.program.display(), self.args.join(" "))
    }
}

static RESOLVED: OnceLock<Option<Shell>> = OnceLock::new();

/// Resolve the launcher shell for this host, caching the result.
///
/// Preference order is `bash -lc`, then `sh -lc`, then (Windows only) `cmd /C`. Returning `None`
/// means no usable shell was found and hooks / agent launches cannot run.
pub fn resolve() -> Option<Shell> {
    RESOLVED.get_or_init(detect).clone()
}

fn detect() -> Option<Shell> {
    for name in ["bash", "sh"] {
        if let Some(program) = find_executable(name) {
            return Some(Shell {
                program,
                args: vec!["-lc".to_string()],
                posix: true,
            });
        }
    }

    // Windows hosts without Git Bash / WSL still need a working hook runner. This is the
    // implementation-defined fallback documented in README.md.
    if cfg!(windows) {
        if let Some(program) = find_executable("cmd") {
            return Some(Shell {
                program,
                args: vec!["/C".to_string()],
                posix: false,
            });
        }
    }

    None
}

/// Build a shell command that runs `script` with `cwd` as the working directory.
///
/// `stripped_env` names environment variables removed from the child, which is how adapter secrets
/// are kept out of the coding-agent process (SPEC.md sections 10.5 and 15.3).
pub fn command(shell: &Shell, script: &str, cwd: &Path, stripped_env: &[String]) -> Command {
    let mut cmd = Command::new(&shell.program);
    for arg in &shell.args {
        cmd.arg(arg);
    }
    cmd.arg(script);
    cmd.current_dir(cwd);
    for name in stripped_env {
        if is_env_name(name) {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// Kill a launched process and everything it spawned.
///
/// Killing the launcher shell alone is not enough on Windows: there is no `exec`, so `bash -lc`
/// starts the real command as a *grandchild* that outlives the shell. A surviving grandchild keeps
/// running an unsupervised coding agent and holds our stdout/stderr pipes open, so reads never
/// complete. On Unix the shell `exec`s a simple command, making it the direct child, and killing it
/// is sufficient.
pub async fn kill_tree(child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status(),
        )
        .await;
    }

    let _ = child.kill().await;
}

/// True for a syntactically valid environment variable name.
///
/// Adapters declare secret names themselves, so anything malformed is ignored rather than trusted.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Locate an executable on `PATH`, honouring `PATHEXT` on Windows.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions = executable_extensions();

    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for ext in &extensions {
            let mut candidate = OsString::from(name);
            candidate.push(ext);
            let full = dir.join(candidate);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

/// Candidate filename suffixes to try when probing `PATH`.
fn executable_extensions() -> Vec<OsString> {
    if !cfg!(windows) {
        return vec![OsString::new()];
    }
    let mut out = vec![OsString::new()];
    if let Some(pathext) = std::env::var_os("PATHEXT") {
        for ext in pathext.to_string_lossy().split(';') {
            let ext = ext.trim();
            if !ext.is_empty() {
                out.push(OsString::from(ext.to_lowercase()));
            }
        }
    } else {
        out.push(OsString::from(".exe"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_some_shell_on_this_host() {
        let shell = resolve().expect("a launcher shell must exist on a supported host");
        assert!(shell.program.is_file());
        assert!(!shell.args.is_empty());
    }

    #[tokio::test]
    async fn command_runs_in_the_requested_directory() {
        let shell = resolve().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let script = if shell.posix { "pwd" } else { "cd" };
        let out = command(&shell, script, dir.path(), &[])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "shell probe failed: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
        let leaf = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_lowercase();
        assert!(stdout.contains(&leaf), "expected {leaf} in {stdout}");
    }

    #[tokio::test]
    async fn stripped_env_is_removed_from_the_child() {
        let shell = resolve().unwrap();
        std::env::set_var("SYMPHONY_SHELL_SECRET", "leaked");
        let dir = tempfile::tempdir().unwrap();
        let script = if shell.posix {
            "echo \"[${SYMPHONY_SHELL_SECRET:-}]\""
        } else {
            "echo [%SYMPHONY_SHELL_SECRET%]"
        };
        let out = command(
            &shell,
            script,
            dir.path(),
            &["SYMPHONY_SHELL_SECRET".to_string()],
        )
        .output()
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("leaked"), "secret leaked: {stdout}");
        std::env::remove_var("SYMPHONY_SHELL_SECRET");
    }
}
