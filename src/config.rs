//! Typed configuration layer (SPEC.md section 6).
//!
//! [`ServiceConfig::from_workflow`] runs the resolution pipeline from SPEC.md section 6.1:
//! parse front matter, apply built-in defaults, resolve `$VAR_NAME` indirection, then coerce and
//! validate typed values.
//!
//! Environment variables never globally override YAML. They are consulted only when a value
//! explicitly references one (`$NAME` / `${NAME}`), or when an adapter documents a host-side
//! fallback for an omitted provider field.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map as JsonMap, Value as Json};

use crate::error::ConfigError;
use crate::model::normalize_state;
use crate::workflow::WorkflowDefinition;

/// Default poll cadence in milliseconds.
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 30_000;
/// Default workspace hook timeout in milliseconds.
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 60_000;
/// Default global concurrency limit.
pub const DEFAULT_MAX_CONCURRENT_AGENTS: usize = 10;
/// Default cap on coding-agent turns inside one worker session.
pub const DEFAULT_MAX_TURNS: u32 = 20;
/// Default ceiling for failure-driven retry backoff, in milliseconds.
pub const DEFAULT_MAX_RETRY_BACKOFF_MS: u64 = 300_000;
/// Default coding-agent launch command.
pub const DEFAULT_CODEX_COMMAND: &str = "codex app-server";
/// Default request/response timeout during startup and sync requests, in milliseconds.
pub const DEFAULT_READ_TIMEOUT_MS: u64 = 5_000;
/// Default maximum silence interval while a turn stream is active, in milliseconds.
pub const DEFAULT_TURN_TIMEOUT_MS: u64 = 3_600_000;
/// Default orchestrator-side stall detection window, in milliseconds.
pub const DEFAULT_STALL_TIMEOUT_MS: u64 = 300_000;
/// Directory name appended to the system temp dir for the default workspace root.
pub const DEFAULT_WORKSPACE_DIR: &str = "symphony_workspaces";

/// Tracker selection and scheduling filters (SPEC.md section 5.3.1).
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerConfig {
    /// Selects one implementation-supported adapter. REQUIRED for dispatch.
    pub kind: Option<String>,
    /// Adapter-owned configuration, with `$VAR` references already resolved.
    pub provider: JsonMap<String, Json>,
    /// Every label an issue must carry to dispatch or continue.
    pub required_labels: Vec<String>,
    /// Provider-native state names that make an issue eligible.
    pub active_states: Vec<String>,
    /// Provider-native state names that end an issue's lifecycle.
    pub terminal_states: Vec<String>,
    /// Directory containing `WORKFLOW.md`, so adapters can resolve their own relative paths the
    /// same way `workspace.root` does.
    pub base_dir: Option<PathBuf>,
}

/// Poll cadence (SPEC.md section 5.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollingConfig {
    /// Interval between poll ticks, in milliseconds.
    pub interval_ms: u64,
}

/// Workspace placement (SPEC.md section 5.3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceConfig {
    /// Absolute, normalized workspace root. Per-issue workspaces live directly beneath it.
    pub root: PathBuf,
}

/// Workspace lifecycle hook scripts (SPEC.md section 5.3.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HooksConfig {
    /// Runs only when a workspace directory is newly created. Failure aborts creation.
    pub after_create: Option<String>,
    /// Runs before each attempt. Failure aborts the attempt.
    pub before_run: Option<String>,
    /// Runs after each attempt. Failure is logged and ignored.
    pub after_run: Option<String>,
    /// Runs before workspace deletion. Failure is logged and ignored.
    pub before_remove: Option<String>,
    /// Timeout applied to every hook, in milliseconds.
    pub timeout_ms: u64,
}

impl HooksConfig {
    /// Look up a hook script by its configuration name.
    pub fn script(&self, hook: HookName) -> Option<&str> {
        match hook {
            HookName::AfterCreate => self.after_create.as_deref(),
            HookName::BeforeRun => self.before_run.as_deref(),
            HookName::AfterRun => self.after_run.as_deref(),
            HookName::BeforeRemove => self.before_remove.as_deref(),
        }
    }
}

/// The four supported workspace lifecycle hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookName {
    /// `hooks.after_create`
    AfterCreate,
    /// `hooks.before_run`
    BeforeRun,
    /// `hooks.after_run`
    AfterRun,
    /// `hooks.before_remove`
    BeforeRemove,
}

impl HookName {
    /// Configuration key for this hook.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AfterCreate => "after_create",
            Self::BeforeRun => "before_run",
            Self::AfterRun => "after_run",
            Self::BeforeRemove => "before_remove",
        }
    }

    /// Whether a failure or timeout is fatal to the surrounding operation (SPEC.md section 9.4).
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::AfterCreate | Self::BeforeRun)
    }
}

/// Scheduling limits (SPEC.md section 5.3.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// Global cap on simultaneously running agents.
    pub max_concurrent_agents: usize,
    /// Cap on coding-agent turns inside one worker session.
    pub max_turns: u32,
    /// Ceiling applied to failure-driven exponential backoff, in milliseconds.
    pub max_retry_backoff_ms: u64,
    /// Per-state concurrency overrides, keyed by normalized state name.
    pub max_concurrent_agents_by_state: BTreeMap<String, usize>,
}

impl AgentConfig {
    /// Effective concurrency ceiling for a provider-native state name.
    pub fn limit_for_state(&self, state: &str) -> usize {
        self.max_concurrent_agents_by_state
            .get(&normalize_state(state))
            .copied()
            .unwrap_or(self.max_concurrent_agents)
    }
}

/// Coding-agent launch and protocol settings (SPEC.md section 5.3.6).
///
/// `approval_policy`, `thread_sandbox` and `turn_sandbox_policy` are pass-through Codex config
/// values: whatever the operator writes is forwarded verbatim to the targeted app-server version.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexConfig {
    /// Shell command launched via the POSIX shell inside the workspace.
    pub command: String,
    /// Codex `AskForApproval` value.
    pub approval_policy: Json,
    /// Codex `SandboxMode` value applied at thread start.
    pub thread_sandbox: Json,
    /// Codex `SandboxPolicy` value applied per turn; omitted when absent.
    pub turn_sandbox_policy: Option<Json>,
    /// Maximum silence interval while a turn stream is active, in milliseconds.
    pub turn_timeout_ms: u64,
    /// Request/response timeout during startup and sync requests, in milliseconds.
    pub read_timeout_ms: u64,
    /// Orchestrator-side stall window; `0` disables stall detection.
    pub stall_timeout_ms: u64,
    /// Extension: auto-approve command/file-change approval requests for the session.
    ///
    /// Defaults to `false`. See `docs/SECURITY.md` for this implementation's trust posture.
    pub auto_approve: bool,
}

/// HTTP server extension settings (SPEC.md section 13.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServerConfig {
    /// Port from `server.port`. `Some(0)` requests an ephemeral port.
    pub port: Option<u16>,
}

/// Typed runtime view of `WorkflowDefinition.config` plus environment resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceConfig {
    /// Tracker selection and scheduling filters.
    pub tracker: TrackerConfig,
    /// Poll cadence.
    pub polling: PollingConfig,
    /// Workspace placement.
    pub workspace: WorkspaceConfig,
    /// Workspace lifecycle hooks.
    pub hooks: HooksConfig,
    /// Scheduling limits.
    pub agent: AgentConfig,
    /// Coding-agent launch and protocol settings.
    pub codex: CodexConfig,
    /// HTTP server extension settings.
    pub server: ServerConfig,
}

impl ServiceConfig {
    /// Run the resolution pipeline over a parsed workflow definition.
    pub fn from_workflow(workflow: &WorkflowDefinition) -> Result<Self, ConfigError> {
        let cfg = &workflow.config;
        let base_dir = workflow.base_dir();

        Ok(Self {
            tracker: tracker_config(cfg, base_dir)?,
            polling: polling_config(cfg)?,
            workspace: workspace_config(cfg, base_dir)?,
            hooks: hooks_config(cfg)?,
            agent: agent_config(cfg)?,
            codex: codex_config(cfg)?,
            server: server_config(cfg)?,
        })
    }
}

// --- section parsers ---------------------------------------------------------------------------

fn tracker_config(
    cfg: &JsonMap<String, Json>,
    base_dir: Option<&Path>,
) -> Result<TrackerConfig, ConfigError> {
    let section = section(cfg, "tracker")?;

    let kind = opt_string(&section, "tracker.kind", "kind")?.filter(|k| !k.trim().is_empty());

    let provider = match section.get("provider") {
        None | Some(Json::Null) => JsonMap::new(),
        Some(Json::Object(map)) => resolve_env_refs_in_object(map),
        Some(other) => {
            return Err(ConfigError::InvalidType {
                key: "tracker.provider".into(),
                expected: "an object",
                found: json_kind(other).into(),
            })
        }
    };

    let required_labels =
        string_list(&section, "tracker.required_labels", "required_labels")?.unwrap_or_default();

    let defaults = kind
        .as_deref()
        .and_then(crate::tracker::default_states_for_kind);

    let (default_active, default_terminal) = defaults.unwrap_or_default();
    let active_states =
        string_list(&section, "tracker.active_states", "active_states")?.unwrap_or(default_active);
    let terminal_states = string_list(&section, "tracker.terminal_states", "terminal_states")?
        .unwrap_or(default_terminal);

    Ok(TrackerConfig {
        kind,
        provider,
        required_labels,
        active_states,
        terminal_states,
        base_dir: base_dir.map(Path::to_path_buf),
    })
}

fn polling_config(cfg: &JsonMap<String, Json>) -> Result<PollingConfig, ConfigError> {
    let section = section(cfg, "polling")?;
    let interval_ms = positive_u64(&section, "polling.interval_ms", "interval_ms")?
        .unwrap_or(DEFAULT_POLL_INTERVAL_MS);
    Ok(PollingConfig { interval_ms })
}

fn workspace_config(
    cfg: &JsonMap<String, Json>,
    base_dir: Option<&Path>,
) -> Result<WorkspaceConfig, ConfigError> {
    let section = section(cfg, "workspace")?;
    let root = match opt_string(&section, "workspace.root", "root")? {
        Some(raw) if !raw.trim().is_empty() => {
            resolve_path_value("workspace.root", raw.trim(), base_dir)?
        }
        _ => std::env::temp_dir().join(DEFAULT_WORKSPACE_DIR),
    };
    Ok(WorkspaceConfig {
        root: normalize_path(&root),
    })
}

fn hooks_config(cfg: &JsonMap<String, Json>) -> Result<HooksConfig, ConfigError> {
    let section = section(cfg, "hooks")?;
    let timeout_ms = positive_u64(&section, "hooks.timeout_ms", "timeout_ms")?
        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS);

    let mut hooks = HooksConfig {
        timeout_ms,
        ..Default::default()
    };
    for name in [
        HookName::AfterCreate,
        HookName::BeforeRun,
        HookName::AfterRun,
        HookName::BeforeRemove,
    ] {
        let key = format!("hooks.{}", name.as_str());
        let script = opt_string(&section, &key, name.as_str())?.filter(|s| !s.trim().is_empty());
        match name {
            HookName::AfterCreate => hooks.after_create = script,
            HookName::BeforeRun => hooks.before_run = script,
            HookName::AfterRun => hooks.after_run = script,
            HookName::BeforeRemove => hooks.before_remove = script,
        }
    }
    Ok(hooks)
}

fn agent_config(cfg: &JsonMap<String, Json>) -> Result<AgentConfig, ConfigError> {
    let section = section(cfg, "agent")?;

    let max_concurrent_agents = positive_u64(
        &section,
        "agent.max_concurrent_agents",
        "max_concurrent_agents",
    )?
    .unwrap_or(DEFAULT_MAX_CONCURRENT_AGENTS as u64) as usize;
    let max_turns = positive_u64(&section, "agent.max_turns", "max_turns")?
        .unwrap_or(DEFAULT_MAX_TURNS as u64) as u32;
    let max_retry_backoff_ms = positive_u64(
        &section,
        "agent.max_retry_backoff_ms",
        "max_retry_backoff_ms",
    )?
    .unwrap_or(DEFAULT_MAX_RETRY_BACKOFF_MS);

    // Invalid entries are ignored rather than fatal (SPEC.md section 5.3.5).
    let mut by_state = BTreeMap::new();
    if let Some(Json::Object(map)) = section.get("max_concurrent_agents_by_state") {
        for (state, value) in map {
            let key = normalize_state(state);
            if key.is_empty() {
                continue;
            }
            if let Some(limit) = value.as_u64().filter(|n| *n > 0) {
                by_state.insert(key, limit as usize);
            }
        }
    }

    Ok(AgentConfig {
        max_concurrent_agents,
        max_turns,
        max_retry_backoff_ms,
        max_concurrent_agents_by_state: by_state,
    })
}

fn codex_config(cfg: &JsonMap<String, Json>) -> Result<CodexConfig, ConfigError> {
    let section = section(cfg, "codex")?;

    // Deliberately not `$`-expanded: SPEC.md section 6.1 forbids rewriting arbitrary shell
    // command strings, so `$VAR` inside a command is left for the launcher shell to expand.
    let command = match opt_string(&section, "codex.command", "command")? {
        // An explicitly blank command is an operator mistake, not a request for the default.
        // Silently substituting `codex app-server` would launch something they did not ask for.
        Some(command) if command.trim().is_empty() => {
            return Err(ConfigError::InvalidValue {
                key: "codex.command".into(),
                message: "must not be empty".into(),
            })
        }
        Some(command) => command,
        None => DEFAULT_CODEX_COMMAND.to_string(),
    };

    let approval_policy = section
        .get("approval_policy")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Json::String("on-request".into()));
    let thread_sandbox = section
        .get("thread_sandbox")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Json::String("workspace-write".into()));
    let turn_sandbox_policy = section
        .get("turn_sandbox_policy")
        .filter(|v| !v.is_null())
        .cloned();

    let turn_timeout_ms = positive_u64(&section, "codex.turn_timeout_ms", "turn_timeout_ms")?
        .unwrap_or(DEFAULT_TURN_TIMEOUT_MS);
    let read_timeout_ms = positive_u64(&section, "codex.read_timeout_ms", "read_timeout_ms")?
        .unwrap_or(DEFAULT_READ_TIMEOUT_MS);
    // `<= 0` is meaningful here: it disables stall detection, so a plain i64 read is used.
    let stall_timeout_ms = match section.get("stall_timeout_ms") {
        None | Some(Json::Null) => DEFAULT_STALL_TIMEOUT_MS,
        Some(value) => {
            let n = value.as_i64().ok_or_else(|| ConfigError::InvalidType {
                key: "codex.stall_timeout_ms".into(),
                expected: "an integer",
                found: json_kind(value).into(),
            })?;
            n.max(0) as u64
        }
    };

    let auto_approve = opt_bool(&section, "codex.auto_approve", "auto_approve")?.unwrap_or(false);

    Ok(CodexConfig {
        command,
        approval_policy,
        thread_sandbox,
        turn_sandbox_policy,
        turn_timeout_ms,
        read_timeout_ms,
        stall_timeout_ms,
        auto_approve,
    })
}

fn server_config(cfg: &JsonMap<String, Json>) -> Result<ServerConfig, ConfigError> {
    let section = section(cfg, "server")?;
    let port = match section.get("port") {
        None | Some(Json::Null) => None,
        Some(value) => {
            let n = value.as_i64().ok_or_else(|| ConfigError::InvalidType {
                key: "server.port".into(),
                expected: "an integer",
                found: json_kind(value).into(),
            })?;
            if !(0..=65535).contains(&n) {
                return Err(ConfigError::InvalidValue {
                    key: "server.port".into(),
                    message: format!("must be between 0 and 65535, got {n}"),
                });
            }
            Some(n as u16)
        }
    };
    Ok(ServerConfig { port })
}

// --- typed getters -----------------------------------------------------------------------------

/// Read a top-level section, treating a missing or null section as empty.
fn section(cfg: &JsonMap<String, Json>, key: &str) -> Result<JsonMap<String, Json>, ConfigError> {
    match cfg.get(key) {
        None | Some(Json::Null) => Ok(JsonMap::new()),
        Some(Json::Object(map)) => Ok(map.clone()),
        Some(other) => Err(ConfigError::InvalidType {
            key: key.to_string(),
            expected: "an object",
            found: json_kind(other).into(),
        }),
    }
}

fn opt_string(
    section: &JsonMap<String, Json>,
    key: &str,
    field: &str,
) -> Result<Option<String>, ConfigError> {
    match section.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(ConfigError::InvalidType {
            key: key.to_string(),
            expected: "a string",
            found: json_kind(other).into(),
        }),
    }
}

fn opt_bool(
    section: &JsonMap<String, Json>,
    key: &str,
    field: &str,
) -> Result<Option<bool>, ConfigError> {
    match section.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(ConfigError::InvalidType {
            key: key.to_string(),
            expected: "a boolean",
            found: json_kind(other).into(),
        }),
    }
}

/// Read a strictly positive integer. Zero and negatives fail validation.
fn positive_u64(
    section: &JsonMap<String, Json>,
    key: &str,
    field: &str,
) -> Result<Option<u64>, ConfigError> {
    match section.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => {
            let n = value.as_i64().ok_or_else(|| ConfigError::InvalidType {
                key: key.to_string(),
                expected: "an integer",
                found: json_kind(value).into(),
            })?;
            if n <= 0 {
                return Err(ConfigError::InvalidValue {
                    key: key.to_string(),
                    message: format!("must be a positive integer, got {n}"),
                });
            }
            Ok(Some(n as u64))
        }
    }
}

fn string_list(
    section: &JsonMap<String, Json>,
    key: &str,
    field: &str,
) -> Result<Option<Vec<String>>, ConfigError> {
    match section.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Json::String(s) => out.push(s.clone()),
                    other => {
                        return Err(ConfigError::InvalidType {
                            key: key.to_string(),
                            expected: "a list of strings",
                            found: format!("a list containing {}", json_kind(other)),
                        })
                    }
                }
            }
            Ok(Some(out))
        }
        Some(other) => Err(ConfigError::InvalidType {
            key: key.to_string(),
            expected: "a list of strings",
            found: json_kind(other).into(),
        }),
    }
}

/// Human-readable JSON kind used in type errors.
fn json_kind(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "a boolean",
        Json::Number(_) => "a number",
        Json::String(_) => "a string",
        Json::Array(_) => "a list",
        Json::Object(_) => "an object",
    }
}

// --- environment and path resolution -------------------------------------------------------------

/// Resolve a whole-value `$NAME` / `${NAME}` reference.
///
/// Returns `None` when the value is not an environment reference. A reference to an unset variable
/// resolves to the empty string, which adapters treat as a missing secret (SPEC.md section 5.3.1).
pub fn resolve_env_ref(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let name = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .or_else(|| trimmed.strip_prefix('$'))?;
    if !is_env_name(name) {
        return None;
    }
    Some(std::env::var(name).unwrap_or_default())
}

/// True for a syntactically valid POSIX environment variable name.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Recursively replace whole-value `$VAR` references inside an adapter-owned provider object.
///
/// Unknown keys are preserved verbatim, as SPEC.md section 5.3.1 requires.
fn resolve_env_refs_in_object(map: &JsonMap<String, Json>) -> JsonMap<String, Json> {
    map.iter()
        .map(|(k, v)| (k.clone(), resolve_env_refs_in_value(v)))
        .collect()
}

fn resolve_env_refs_in_value(value: &Json) -> Json {
    match value {
        Json::String(s) => match resolve_env_ref(s) {
            Some(resolved) => Json::String(resolved),
            None => value.clone(),
        },
        Json::Array(items) => Json::Array(items.iter().map(resolve_env_refs_in_value).collect()),
        Json::Object(map) => Json::Object(resolve_env_refs_in_object(map)),
        other => other.clone(),
    }
}

/// Expand and normalize a filesystem path config value.
///
/// Applies `~` home expansion and `$VAR` / `${VAR}` substitution, then resolves relative paths
/// against the directory containing `WORKFLOW.md`.
fn resolve_path_value(
    key: &str,
    raw: &str,
    base_dir: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    let expanded = expand_env_in_path(raw);

    let expanded = if let Some(rest) = expanded.strip_prefix("~/").or_else(|| {
        if expanded == "~" {
            Some("")
        } else {
            expanded.strip_prefix("~\\")
        }
    }) {
        let home = dirs::home_dir().ok_or_else(|| ConfigError::InvalidPath {
            key: key.to_string(),
            message: "`~` was used but the home directory could not be determined".into(),
        })?;
        home.join(rest).to_string_lossy().into_owned()
    } else {
        expanded
    };

    if expanded.trim().is_empty() {
        return Err(ConfigError::InvalidPath {
            key: key.to_string(),
            message: "resolved to an empty path".into(),
        });
    }

    let path = PathBuf::from(&expanded);
    if path.is_absolute() {
        return Ok(path);
    }

    match base_dir {
        Some(dir) => Ok(dir.join(path)),
        // No workflow file on disk (in-memory definition); fall back to the process cwd.
        None => std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| ConfigError::InvalidPath {
                key: key.to_string(),
                message: format!("relative path could not be resolved: {e}"),
            }),
    }
}

/// Substitute `$VAR` and `${VAR}` occurrences anywhere inside a path string.
fn expand_env_in_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // `${NAME}`
        if chars.get(i + 1) == Some(&'{') {
            if let Some(close) = chars[i + 2..].iter().position(|c| *c == '}') {
                let name: String = chars[i + 2..i + 2 + close].iter().collect();
                if is_env_name(&name) {
                    out.push_str(&std::env::var(&name).unwrap_or_default());
                    i += close + 3;
                    continue;
                }
            }
            out.push('$');
            i += 1;
            continue;
        }
        // `$NAME`
        let start = i + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        let name: String = chars[start..end].iter().collect();
        if is_env_name(&name) {
            out.push_str(&std::env::var(&name).unwrap_or_default());
            i = end;
        } else {
            out.push('$');
            i += 1;
        }
    }
    out
}

/// Lexically normalize a path: collapse `.`, resolve `..`, and drop redundant separators.
///
/// Deliberately does not touch the filesystem, so it works for workspace roots that do not exist
/// yet and stays symlink-agnostic.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow;

    fn config_from(yaml_body: &str) -> ServiceConfig {
        let wf = workflow::parse(yaml_body).unwrap();
        ServiceConfig::from_workflow(&wf).unwrap()
    }

    #[test]
    fn applies_documented_defaults() {
        let cfg = config_from("---\n---\nbody\n");
        assert_eq!(cfg.polling.interval_ms, DEFAULT_POLL_INTERVAL_MS);
        assert_eq!(cfg.hooks.timeout_ms, DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(
            cfg.agent.max_concurrent_agents,
            DEFAULT_MAX_CONCURRENT_AGENTS
        );
        assert_eq!(cfg.agent.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(cfg.agent.max_retry_backoff_ms, DEFAULT_MAX_RETRY_BACKOFF_MS);
        assert_eq!(cfg.codex.command, DEFAULT_CODEX_COMMAND);
        assert_eq!(cfg.codex.turn_timeout_ms, DEFAULT_TURN_TIMEOUT_MS);
        assert_eq!(cfg.codex.read_timeout_ms, DEFAULT_READ_TIMEOUT_MS);
        assert_eq!(cfg.codex.stall_timeout_ms, DEFAULT_STALL_TIMEOUT_MS);
        assert!(!cfg.codex.auto_approve);
        assert_eq!(cfg.server.port, None);
        assert!(cfg.workspace.root.is_absolute());
        assert!(cfg.workspace.root.ends_with(DEFAULT_WORKSPACE_DIR));
    }

    #[test]
    fn per_state_limits_normalize_keys_and_drop_invalid_entries() {
        let cfg = config_from(
            "---\nagent:\n  max_concurrent_agents: 4\n  max_concurrent_agents_by_state:\n    \" In Progress \": 2\n    Review: 0\n    Broken: \"nope\"\n---\nbody\n",
        );
        assert_eq!(cfg.agent.max_concurrent_agents_by_state.len(), 1);
        assert_eq!(cfg.agent.limit_for_state("in progress"), 2);
        assert_eq!(cfg.agent.limit_for_state("IN PROGRESS"), 2);
        // Invalid entries fall back to the global limit.
        assert_eq!(cfg.agent.limit_for_state("Review"), 4);
        assert_eq!(cfg.agent.limit_for_state("Anything"), 4);
    }

    #[test]
    fn invalid_hook_timeout_fails_validation() {
        let wf = workflow::parse("---\nhooks:\n  timeout_ms: 0\n---\nbody\n").unwrap();
        let err = ServiceConfig::from_workflow(&wf).unwrap_err();
        assert_eq!(err.category(), "invalid_config_value");
    }

    #[test]
    fn stall_timeout_zero_is_accepted_and_disables_detection() {
        let cfg = config_from("---\ncodex:\n  stall_timeout_ms: -1\n---\nbody\n");
        assert_eq!(cfg.codex.stall_timeout_ms, 0);
    }

    #[test]
    fn provider_env_refs_resolve_and_unknown_keys_survive() {
        std::env::set_var("SYMPHONY_TEST_TOKEN", "s3cret");
        let cfg = config_from(
            "---\ntracker:\n  kind: file\n  provider:\n    api_key: $SYMPHONY_TEST_TOKEN\n    missing: $SYMPHONY_TEST_UNSET\n    endpoint: https://example.test/graphql\n    nested:\n      key: ${SYMPHONY_TEST_TOKEN}\n---\nbody\n",
        );
        assert_eq!(
            cfg.tracker.provider["api_key"],
            Json::String("s3cret".into())
        );
        assert_eq!(cfg.tracker.provider["missing"], Json::String(String::new()));
        assert_eq!(
            cfg.tracker.provider["endpoint"],
            Json::String("https://example.test/graphql".into())
        );
        assert_eq!(
            cfg.tracker.provider["nested"]["key"],
            Json::String("s3cret".into())
        );
        std::env::remove_var("SYMPHONY_TEST_TOKEN");
    }

    #[test]
    fn codex_command_is_preserved_verbatim() {
        let cfg = config_from(
            "---\ncodex:\n  command: \"cd $HOME && codex app-server --yolo\"\n---\nb\n",
        );
        assert_eq!(cfg.codex.command, "cd $HOME && codex app-server --yolo");
    }

    #[test]
    fn normalize_path_collapses_dot_segments() {
        let p = normalize_path(Path::new("/a/./b/../c"));
        assert_eq!(p, PathBuf::from("/a/c"));
    }
}
