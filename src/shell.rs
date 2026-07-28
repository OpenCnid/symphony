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
    let posix = ["bash", "sh"]
        .into_iter()
        .find_map(|name| find_executable_where(name, |path| !is_foreign_shell(path)))
        .or_else(known_windows_bash);
    if let Some(program) = posix {
        return Some(Shell {
            program,
            args: vec!["-lc".to_string()],
            posix: true,
        });
    }

    // Windows hosts without Git Bash still need a working hook runner. This is the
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

/// Reject a shell that would not run on the host Symphony is managing.
///
/// Windows ships `bash.exe` twice as the **WSL** launcher: in the system directory, and as a Store
/// app-execution alias under `WindowsApps`. Both are real POSIX shells, so a naive `PATH` probe
/// picks one ahead of Git Bash — but they execute inside a Linux VM with its own filesystem and its
/// own installed tools. Hooks would run against a different machine than the one holding the
/// workspace, every Windows path in `WORKFLOW.md` would be meaningless inside it, and the agent CLI
/// Symphony is configured to launch may not exist there at all. The failure is silent and
/// confusing: the shell starts, the script runs, and nothing it does is visible on the host.
///
/// Refusing them lets a Git Bash win, and leaves a WSL-only host on the documented `cmd /C`
/// fallback, which at least runs where the workspace is.
fn is_foreign_shell(path: &Path) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let Some(dir) = path.parent() else {
        return false;
    };
    foreign_shell_dirs()
        .iter()
        .any(|known| same_path(dir, known))
}

/// Directories whose `bash.exe` is a WSL launcher rather than a shell for this host.
fn foreign_shell_dirs() -> Vec<PathBuf> {
    let root = PathBuf::from(
        std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows")),
    );
    let mut dirs: Vec<PathBuf> = ["System32", "Sysnative", "SysWOW64"]
        .iter()
        .map(|sub| root.join(sub))
        .collect();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join(r"Microsoft\WindowsApps"));
    }
    dirs
}

/// Compare two paths for equality, case-insensitively on Windows.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    } else {
        a == b
    }
}

/// Git Bash installs to a fixed location but does not put itself on `PATH`, so probe the usual
/// spots before giving up on a POSIX shell and dropping to `cmd /C`.
fn known_windows_bash() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(std::env::var_os)
        .flat_map(|base| {
            let base = PathBuf::from(base);
            [
                base.join(r"Git\bin\bash.exe"),
                base.join(r"Git\usr\bin\bash.exe"),
                base.join(r"Programs\Git\bin\bash.exe"),
            ]
        })
        .find(|candidate| candidate.is_file())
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
    {
        // Only escalate to a tree kill while the process is genuinely still running.
        //
        // `taskkill /T /F` acts on a PID, and Windows recycles PIDs aggressively. Killing the tree
        // of a PID that has already exited can therefore terminate an unrelated process that has
        // since inherited the number -- on a developer machine that could be the operator's own
        // editor or agent. `try_wait` reaps an exited child (after which `id()` is `None`), so this
        // narrows the window to the microseconds between the check and the kill.
        let still_running = matches!(child.try_wait(), Ok(None));
        if still_running {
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
        }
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
    find_executable_where(name, |_| true)
}

/// `find_executable`, but skipping candidates the caller rejects and continuing along `PATH`.
fn find_executable_where(name: &str, accept: impl Fn(&Path) -> bool) -> Option<PathBuf> {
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
            if full.is_file() && accept(&full) {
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

    #[test]
    fn the_wsl_launcher_is_never_chosen_as_the_launcher_shell() {
        // `C:\Windows\System32\bash.exe` is the WSL launcher. It is a real POSIX shell, so a naive
        // PATH probe selects it ahead of Git Bash -- and then every hook runs inside a Linux VM
        // where the workspace path from `WORKFLOW.md` does not exist.
        for dir in foreign_shell_dirs() {
            assert_eq!(
                is_foreign_shell(&dir.join("bash.exe")),
                cfg!(windows),
                "{}",
                dir.display()
            );
        }

        let shell = resolve().expect("a launcher shell must exist on a supported host");
        assert!(
            !is_foreign_shell(&shell.program),
            "resolved a foreign shell: {}",
            shell.describe()
        );
    }

    #[tokio::test]
    async fn the_launcher_shell_can_write_to_a_host_path() {
        // The regression this pins: a shell that runs somewhere other than the host cannot see the
        // workspace, so an absolute host path in a hook script fails to open.
        let shell = resolve().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("written");
        let target = if shell.posix {
            marker.display().to_string().replace('\\', "/")
        } else {
            marker.display().to_string()
        };
        let out = command(&shell, &format!("echo ok > \"{target}\""), dir.path(), &[])
            .output()
            .await
            .unwrap();
        assert!(
            marker.is_file(),
            "{} could not write to a host path: {out:?}",
            shell.describe()
        );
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
