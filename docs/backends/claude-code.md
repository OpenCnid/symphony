# `claude_code` backend

Drives the [Claude Code](https://code.claude.com) CLI in headless mode instead of the Codex
app-server. Select it with `agent.kind: claude_code`.

Everything above the execution layer is unchanged — orchestration, workspaces, hooks, tracker
adapters, retries, logging and the HTTP surface are identical for both backends. Only the agent
protocol differs.

> [!WARNING]
> **Do not run this on a workstation where you are also using Claude Code interactively.**
> See [Co-existing with an interactive Claude Code](#co-existing-with-an-interactive-claude-code).

## How it maps onto the spec

SPEC.md §10 is written against the Codex app-server, but the shape it requires — one long-lived
subprocess rooted in the per-issue workspace, a stable thread identity, turns driven one at a time
over stdio — is exactly what `claude -p` provides with streaming JSON on both ends.

| SPEC.md concept | Codex app-server | Claude Code |
| --- | --- | --- |
| Launch | `codex app-server` via the POSIX shell | `claude -p --output-format stream-json --input-format stream-json --verbose` |
| Thread identity | `thread/start` → `thread.id` | Symphony generates a UUID and passes `--session-id`, so the identity is known before the first turn |
| Turn | `turn/start` → stream → `turn/completed` | user message on stdin → stream → `result` |
| Continuation turns (§7.1) | same live thread | same live process; conversation state persists |
| Turn failure | `turn/failed` | `result` with `is_error` or a non-`success` subtype |
| Token accounting (§13.5) | absolute cumulative totals | per-turn usage, accumulated by the backend into absolute totals |
| Rate limits | agent events | `rate_limit_event.rate_limit_info` |
| Stop session | kill the subprocess | close stdin (the process exits 0), then kill the tree |

The event shapes were captured from `claude` v2.1.214 and are replayed by `symphony-mock-claude`,
which is what the conformance suite runs against.

### Deliberate differences

- **`claude.command` is a program, not a shell command line.** Symphony builds the argument list
  itself, so there is no shell quoting to get wrong and killing the session kills the agent
  directly rather than a `bash` parent. (`codex.command` stays a shell command line, as §10.1
  requires.)
- **Token totals include cache reads and writes.** `input_tokens` is
  `input + cache_creation + cache_read` — tokens the model actually processed. Leaving cache out
  under-reports usage by an order of magnitude on cached prompts.
- **Cost is reported.** `codex_totals.cost_usd` carries the CLI's cumulative `total_cost_usd`. The
  field is absent for the Codex backend, which does not report cost.

## Configuration

```yaml
agent:
  kind: claude_code

claude:
  command: claude
  model: opus
  effort: high
  permission_mode: bypassPermissions
  no_session_persistence: true
  max_budget_usd: 5.0
```

| Key | Default | Notes |
| --- | --- | --- |
| `command` | `claude` | Executable, resolved on `PATH` |
| `model` | CLI default | `--model`. Alias (`opus`, `sonnet`) or full ID |
| `effort` | CLI default | `--effort`: `low`…`max` |
| `permission_mode` | `bypassPermissions` | `acceptEdits`, `auto`, `bypassPermissions`, `manual`, `dontAsk`, `plan` |
| `tools` | all | `--tools`. `[]` disables every built-in tool |
| `allowed_tools` / `disallowed_tools` | none | `--allowedTools` / `--disallowedTools` |
| `append_system_prompt` | none | `--append-system-prompt` |
| `add_dirs` | none | `--add-dir`: grants tool access outside the workspace. Widens the blast radius |
| `settings` | none | `--settings` (path or JSON) |
| `max_budget_usd` | none | `--max-budget-usd`: hard per-session spend ceiling |
| `mcp_config` | `[]` | Extra `--mcp-config` entries, passed through verbatim |
| `strict_mcp_config` | `false` | `--strict-mcp-config`: ignore user/project MCP servers |
| `expose_tracker_tools` | `true` | Serve the adapter's tools over the Symphony MCP bridge |
| `no_session_persistence` | `false` | `--no-session-persistence`. **Recommended** — see below |
| `bare` | `false` | `--bare`. Strongest isolation; forces API-key auth |
| `env` | `{}` | Extra environment variables for the agent process |
| `turn_timeout_ms` | `3600000` | Silence window while a turn streams |
| `read_timeout_ms` | `5000` | Startup timeout |
| `stall_timeout_ms` | `300000` | Orchestrator-side stall window; `0` disables |
| `extra_args` | `[]` | Escape hatch for flags Symphony does not model |

## Provider-native tracker tools (the MCP bridge)

Codex receives adapter tools directly over its protocol. Claude Code discovers tools through MCP, so
Symphony ships `symphony-mcp-tracker`: a small stdio MCP server registered via `--mcp-config`.

```
Claude Code ──MCP/stdio──▶ symphony-mcp-tracker ──HTTP/loopback──▶ Symphony ──▶ tracker API
                                (no credential)      (bearer token)    (real credential)
```

This preserves the §10.5 boundary. The MCP server holds **no tracker credential** — it forwards
every call to a loopback endpoint inside Symphony, which executes the tool with the configured
adapter auth and returns only the result. Concretely:

- The adapter's declared secret environment variables are removed from the agent's environment.
- The bridge binds an **ephemeral loopback port** and requires a **per-session random bearer
  token**, compared in constant time. A fresh session gets a fresh token.
- **Issue context is server-side state.** The agent supplies tool *arguments*; it cannot name which
  issue a tool acts on. Arguments that look like an issue reference change nothing.
- **Only advertised tool names reach the adapter.** Unknown names return a structured failure and
  the session continues.
- A failing tool returns `isError` rather than a JSON-RPC error, so a bad call never stalls a run.

The agent *can* invoke the tools it was granted — that is the point — but it cannot read the token,
reuse it against another issue, or reach the tracker directly.

Set `expose_tracker_tools: false` to turn the bridge off entirely.

## Co-existing with an interactive Claude Code

Running the backend beside an interactive Claude Code session was observed to destabilise the
interactive session. The cause turned out to be **inherited environment**, and Symphony now removes
it.

A Claude Code session marks its environment: `CLAUDECODE=1` says "this process runs under Claude
Code", and `CLAUDE_CODE_SESSION_ID` / `CLAUDE_CODE_HOST_SESSION_ID` name the session itself. Any
process started from inside that session inherits them — including Symphony, if you launch it from a
terminal the app opened, from an agent shell, or from a hook. Symphony then passed them to the
`claude` it spawned, and the child did not start a fresh session: it presented as **the same
session**, so two processes drove one session identity at once.

`agent::claude_code::inherited_session_vars` strips `CLAUDECODE`, the `CLAUDE_CODE_*` namespace,
`CLAUDE_PID`, `CLAUDE_EFFORT` and `CLAUDE_CONFIG_DIR` from the agent's environment before launch.
Matching is by prefix, not a fixed list, because that namespace grows with the CLI and inheriting an
unrecognised member is the same bug again.

**Auth is deliberately untouched.** `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN` and the
`ANTHROPIC_*` endpoint settings are how you authenticate a headless agent, so they pass through.
Anything stripped can be restored deliberately through `claude.env`, which is applied afterwards.

Verified by
`conformance_claude_code::another_sessions_identity_is_not_inherited_by_the_agent`, which fails
without the fix, and by a live run driven from inside an interactive session with no disturbance.

The behaviour that made the original failure acute was an unbounded continuation loop — see
[the continuation guard](#the-continuation-guard) below, which now bounds it.

Remaining hardening, in rough order of value:

1. **Run it somewhere else.** A container, VM, or dedicated OS user removes the shared config
   directory and keychain entirely. This is the recommended production posture anyway
   (`docs/SECURITY.md`).
2. **`claude.no_session_persistence: true`.** Symphony owns retry and continuation scheduling and
   never uses `--resume`, so persisted sessions buy nothing — and this removes the session-index
   writes.
3. **`claude.bare: true`.** Skips hooks, LSP, plugin sync, auto-memory, background prefetches,
   keychain reads and `CLAUDE.md` auto-discovery. The cost: auth becomes strictly
   `ANTHROPIC_API_KEY` (or `apiKeyHelper` via `--settings`); an OAuth login is never read. Only
   usable when an API key is available to the child.
4. **Keep `agent.max_concurrent_agents` low** (1–2). Each agent is a full Node process.

Neither `no_session_persistence` nor `bare` is on by default, because both change behaviour and
`bare` changes *auth*.

## The continuation guard

SPEC.md §7.1 schedules a short continuation retry after **every** clean worker exit, so the
orchestrator can re-check whether the issue needs more work. When the workflow eventually moves the
ticket out of an active state, that loop terminates naturally.

When it never does — a prompt that does not hand off, a tracker with no write path, a
`file`-adapter queue nobody updates — the loop is unbounded, and every pass spawns another agent
process. In testing this produced a fresh Claude Code process roughly every 20 seconds,
indefinitely.

`agent.max_continuations_per_issue` (default **25**) bounds it. After that many consecutive clean
exits *without the issue changing state*, Symphony suspends dispatch for that issue, logs at
`error`, and reports it:

```json
{ "counts": { "suspended": 1 },
  "suspended": [ { "issue_id": "…", "issue_identifier": "MT-1", "state": "in progress" } ] }
```

The suspension is scoped to the state it tripped in: **any state change clears it**, so an operator
moving the ticket — or the agent finally moving it — resumes work immediately. Set the value to `0`
to disable the guard and restore strict spec behaviour.

If you hit this, the workflow prompt is usually the thing to fix: it should end by moving the
ticket to a handoff state.

## Trying it

```bash
cargo build --release
export PATH="$PWD/target/release:$PATH"   # symphony-mcp-tracker must sit beside symphony
symphony examples/demo/WORKFLOW.md --port 8420
```

with `agent.kind: claude_code` in the workflow. Read the co-existence warning above first.
