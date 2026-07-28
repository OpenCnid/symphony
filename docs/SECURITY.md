# Security and operational safety

SPEC.md §15 requires every implementation to state its trust posture explicitly rather than leave it
implied. This document is that statement.

## Trust boundary

**Symphony is built for trusted environments, and it is not a sandbox.**

The controls below are real and enforced, but they are a floor, not a boundary. The actual isolation
of an agent run comes from Codex's own approval and sandbox settings plus whatever OS, container or
VM isolation you put around the process. Symphony assumes:

- `WORKFLOW.md` is trusted, repo-owned, code-reviewed configuration. Its `hooks.*` scripts are
  arbitrary shell code that Symphony executes without inspection.
- The host account running Symphony is one you are willing to let a coding agent act as.
- Tracker content is **not** trusted. Issue titles, descriptions and labels are attacker-influenced
  in any tracker that accepts external input, and they flow directly into the agent's prompt.

## What Symphony enforces

| Control | Where |
| --- | --- |
| The agent's `cwd` is the per-issue workspace, re-checked immediately before launch | `workspace::assert_cwd_is_workspace` |
| The workspace path must be a strict descendant of `workspace.root` | `workspace::assert_inside_root` |
| Workspace directory names contain only `[A-Za-z0-9._-]`, with a stable 80-bit digest appended whenever sanitization changes the identifier | `model::workspace_key` |
| Every hook is bounded by `hooks.timeout_ms`, and hook output is truncated before it reaches logs | `hooks::run` |
| Killing a session kills the whole process tree, so a terminated run cannot leave an unsupervised agent behind | `shell::kill_tree` |
| The launcher shell is never Windows' WSL `bash.exe`, so hooks and agents cannot run on a different machine than the workspace | `shell::is_foreign_shell` |
| A tree kill is skipped once the child has exited, so a recycled PID cannot be killed by mistake | `shell::kill_tree` |
| An issue that keeps finishing without changing state is suspended instead of spawning agent processes forever | `Orchestrator::record_continuation` |
| Provider-native tools for Claude Code execute host-side behind a loopback, token-authenticated bridge scoped to one issue | `agent::bridge` |
| A surrounding Claude Code session's identity (`CLAUDECODE`, `CLAUDE_CODE_*`) is stripped from the agent, so it cannot present as that session | `agent::claude_code::inherited_session_vars` |
| Adapter-declared secret environment variables are removed from the agent's process environment | `shell::command` |
| Provider-native tools execute in the Symphony process with its own credential; the agent receives results, never a token | `src/tracker/` |
| Externally controlled text is HTML-escaped in the dashboard, and only `http(s)` tracker URLs become links | `http::dashboard` |
| The HTTP extension binds loopback by default | `http::serve` |
| Tracker-controlled text reaches the console as JSON and is written with `textContent`, never as markup | `http::dashboard`, `console.js` |

## Claude Code backend

`claude.permission_mode` defaults to **`bypassPermissions`**: the agent may run commands and edit
files without prompting. That is a deliberate choice for unattended operation — a headless agent
that must ask cannot finish — but it means **the isolation around the process is doing all of the
work**. Run it in a container, VM or dedicated OS user, not on your workstation.

Narrower alternatives, in decreasing order of authority: `acceptEdits` (file edits without
prompting, other tools still checked), `dontAsk`, `plan`. In headless mode a denied tool is recorded
in `result.permission_denials` and the agent works around it, so a narrower mode degrades capability
rather than stalling the run. Symphony surfaces each denial as an `approval_required` event so the
lost authority stays visible.

Two further controls worth setting: `claude.max_budget_usd` is a hard per-session spend ceiling, and
`claude.disallowed_tools` removes specific tools outright.

**Tracker credentials still never reach the agent.** Provider-native tools are served over the
Symphony MCP bridge — a loopback endpoint with a per-session bearer token, where the tool executes
in the Symphony process and only the result travels back. Issue context is server-side state, so the
agent cannot redirect a tool at a different ticket. Details in
[backends/claude-code.md](backends/claude-code.md#provider-native-tracker-tools-the-mcp-bridge).

**Session identity is not inherited.** Symphony strips `CLAUDECODE`, `CLAUDE_CODE_*`, `CLAUDE_PID`
and `CLAUDE_CONFIG_DIR` before launch, so an agent started from inside an interactive Claude Code
session begins its own session instead of joining that one. Auth variables are deliberately kept.
See [co-existing with an interactive Claude Code](backends/claude-code.md#co-existing-with-an-interactive-claude-code).

## The operator console

`server.port` enables a **control** surface, not just a dashboard. Anything that can reach the port
can move issues between states, dispatch agents, stop runs, delete workspaces, remove issues from
the tracker, and rewrite `WORKFLOW.md`. There is no authentication.

Two consequences worth stating plainly:

- **Dispatching an agent spends money.** A click starts a real coding-agent session against your
  repository. On a shared or multi-user host, treat the port as privileged.
- **Editing `WORKFLOW.md` is remote code execution by design.** `hooks.*` are arbitrary shell, and
  the console can rewrite them. This is the same authority the file already had; the console just
  makes it reachable over HTTP.

The defaults are chosen for a single-user workstation: loopback only, and a save that does not
parse is refused rather than replacing a working configuration. If you bind it anywhere else, put
an authenticating reverse proxy in front of it, and give it the same protection you would give a
shell on that machine.

The console does not widen what an operator can do to the *orchestrator*: every control action is a
lever the poll loop already pulls for itself, executed on the orchestrator task under the same
single authority, so an operator cannot race dispatch or reach a state the scheduler could not.

## Approval and user-input policy

SPEC.md §10.5 requires a documented policy and forbids a run from stalling indefinitely.

**Approvals — refused by default.** When the agent requests command-execution or file-change
approval and `codex.auto_approve` is `false` (the default), Symphony emits `approval_required` and
fails the turn. The orchestrator then retries with backoff. This is deliberate: silently granting
approvals is how an unattended agent acquires more authority than anyone decided to give it, and a
loud failure is recoverable while a silent grant is not.

**Approvals — granted when you opt in.** Setting `codex.auto_approve: true` makes Symphony answer
command-execution and file-change requests with a session-scoped grant. Only enable this when the
agent already runs inside isolation you would trust with unattended shell access.

**User input — always fails the run.** A request for genuine operator input (`turn/needs_input`,
`mcpServer/elicitation/request`, and the `requiresInput`-flagged variants) fails the turn with
`turn_input_required`. There is no operator console to route the question to, and a run that waits
forever is worse than one that retries. The single exception: when `auto_approve` is enabled, an
`item/tool/requestUserInput` payload whose question IDs are all prefixed
`mcp_tool_call_approval_` is answered with the most session-scoped approval option, because that
shape is an approval prompt wearing a question's clothes. Anything else fails.

**Unsupported tool calls** get a structured failure result and the session continues, so an agent
calling a tool this build does not implement cannot wedge a run.

## Secret handling

- `$VAR` / `${VAR}` in `tracker.provider` resolves from the host environment at load time. A
  reference to an unset variable resolves to the empty string, which adapters treat as **missing**,
  producing `missing_tracker_secret` rather than an authentication failure later.
- `codex.command` is deliberately **not** expanded by Symphony. It is a shell command string, and
  rewriting it would corrupt legitimate commands; the launcher shell expands it instead.
- Secrets are never logged. Adapter errors carry categories and messages, not credentials.
- Each adapter declares the environment variable names holding its secrets, and the launcher removes
  them from the agent's process environment. The `linear` adapter declares `LINEAR_API_KEY`.
- **Do not put literal credentials in `WORKFLOW.md`.** It is repo-owned, and the agent has read
  access to its own workspace. Use `$VAR` references to host-side secrets.

## Hardening guidance

Symphony's defaults are not sufficient on their own. In rough order of value:

1. **Narrow what can reach an agent.** `tracker.required_labels` plus a tight adapter scope
   (`team_key`, `project_id`) is the highest-leverage control here — it decides which tickets can
   trigger an unattended run at all. Consider requiring a label a human must apply.
2. **Tighten Codex.** Leave `codex.auto_approve` at `false`. Set `codex.thread_sandbox` and
   `codex.turn_sandbox_policy` to the narrowest values your workflow tolerates.
3. **Isolate the host.** Run under a dedicated OS user with a dedicated `workspace.root` on its own
   volume, inside a container or VM, with egress restricted to the endpoints the work needs.
4. **Scope credentials.** Give the tracker credential the narrowest scope that works, and use
   separate credentials from anything a human uses interactively.
5. **Bound concurrency.** `agent.max_concurrent_agents` and `agent.max_concurrent_agents_by_state`
   cap the blast radius of a bad prompt across your fleet.
6. **Treat tracker content as untrusted input.** A ticket description is a prompt-injection vector.
   Do not grant tools or filesystem access beyond what the workflow genuinely needs.

## Reporting a vulnerability

Open a security advisory on the repository rather than a public issue.
