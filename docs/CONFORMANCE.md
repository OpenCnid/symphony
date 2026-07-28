# Conformance

Where each requirement from [SPEC.md](../spec/SPEC.md) is implemented and where it is tested.

Run everything with `make check`.

## §18.1 — Core conformance

| Requirement | Implementation | Tests |
| --- | --- | --- |
| Workflow path selection: explicit runtime path and cwd default | `workflow::resolve_path`, `main.rs` | `conformance_workflow_config::workflow_path_precedence_prefers_the_explicit_path`, `conformance_cli::*` |
| `WORKFLOW.md` loader with YAML front matter + prompt body split | `workflow::parse` | `workflow::tests::*` (6) |
| Typed config layer with defaults and `$` resolution | `config::ServiceConfig::from_workflow` | `config::tests::*` (7), `conformance_workflow_config::adapter_defaults_supply_state_lists_and_home_paths_expand` |
| Dynamic watch/reload/re-apply for config and prompt | `watch::spawn`, `Orchestrator::reload_workflow` | `conformance_workflow_config::workflow_changes_are_re_applied_without_restart`, `prompt_template_changes_apply_to_future_runs`, `an_invalid_reload_keeps_the_last_known_good_configuration` |
| Polling orchestrator with single-authority mutable state | `orchestrator::Orchestrator::run` | `conformance_orchestrator::*` (15) |
| Tracker adapter with state-list + ID-refresh reads | `tracker::TrackerAdapter`, `file`, `linear` | `conformance_tracker::*` (11), `tracker::file::tests::*` (8) |
| Sanitized, collision-resistant per-issue workspaces | `model::workspace_key`, `workspace::WorkspaceManager` | `model::tests::workspace_key_*`, `workspace::tests::*` (10) |
| Lifecycle hooks (`after_create`, `before_run`, `after_run`, `before_remove`) | `hooks::run`, `workspace::WorkspaceManager` | `workspace::tests::*`, `conformance_orchestrator::creates_the_deterministic_workspace_and_runs_lifecycle_hooks` |
| Hook timeout config (`hooks.timeout_ms`, default `60000`) | `config::HooksConfig::timeout_ms` | `hooks::tests::slow_script_times_out`, `config::tests::invalid_hook_timeout_fails_validation` |
| App-server subprocess client with the targeted transport/framing | `agent::codex` | `conformance_app_server::*` (16) |
| Codex launch command config (`codex.command`, default `codex app-server`) | `config::CodexConfig::command` | `config::tests::codex_command_is_preserved_verbatim`, `conformance_app_server::launches_in_the_workspace_and_completes_a_turn` |
| Strict prompt rendering with `issue` and `attempt` | `template::render_prompt` | `template::tests::*` (6), `conformance_workflow_config::a_template_error_fails_only_the_affected_run` |
| Exponential retry queue with continuation retries after normal exit | `Orchestrator::schedule_retry`, `on_worker_exit` | `conformance_orchestrator::normal_exit_schedules_a_continuation_retry`, `failed_runs_retry_with_backoff_and_carry_the_error` |
| Configurable retry backoff cap (`agent.max_retry_backoff_ms`, default 5m) | `orchestrator::retry_backoff_ms` | `orchestrator::tests::backoff_grows_exponentially_and_respects_the_cap` |
| Reconciliation stops runs on terminal/non-active states | `Orchestrator::reconcile` | `conformance_orchestrator::terminal_transition_*`, `non_active_transition_*` |
| Workspace cleanup for terminal issues (startup sweep + active transition) | `startup_terminal_workspace_cleanup`, `on_worker_exit` | `conformance_orchestrator::startup_sweep_removes_workspaces_for_terminal_issues`, `terminal_transition_stops_the_run_and_cleans_the_workspace` |
| Structured logs with `issue_id`, `issue_identifier`, `session_id` | `logging::init`, `tracing` fields throughout | `conformance_observability::a_failing_log_sink_does_not_stop_the_service` |
| Operator-visible observability | `logging`, `orchestrator::Orchestrator::snapshot` | `conformance_observability::*` (8) |

## Agent backends

SPEC.md section 10 targets the Codex app-server, which stays the default so core conformance is
unaffected. The `claude_code` backend is an extension behind `agent.kind`; both satisfy one
`AgentSession` contract, so sections 7, 8, 9, 11, 13 and 16 are backend-agnostic.

| Backend | Implementation | Tests |
| --- | --- | --- |
| `codex` (default) | `agent::codex` | `tests/conformance_app_server.rs` (16) |
| `claude_code` | `agent::claude_code` | `tests/conformance_claude_code.rs` (15) |
| MCP tracker bridge | `agent::bridge`, `src/bin/symphony-mcp-tracker.rs` | `tests/conformance_mcp_bridge.rs` (9) |

## §18.2 — Extensions shipped

| Extension | Implementation | Tests |
| --- | --- | --- |
| HTTP server: `--port` over `server.port`, loopback default, §13.7 endpoints and error semantics | `http::serve`, `http::dashboard` | `conformance_observability::*`, `conformance_cli::the_cli_uses_the_default_workflow_and_serves_the_requested_port` |
| Provider-native agent tools executed host-side without passing secrets to the child | `tracker::linear`, `tracker::file`, `agent::codex::execute_tool_call` | `conformance_app_server::advertised_tools_*`, `tracker_secrets_are_not_inherited_by_the_child`, `conformance_tracker::provider_native_tools_*`, `tracker::file::tests::*` |
| Claude Code backend with an MCP bridge for provider-native tools | `agent::claude_code`, `agent::bridge` | `conformance_claude_code.rs`, `conformance_mcp_bridge.rs` |
| Operator console: board over tracker state, run-lifecycle controls, in-place workflow editing | `http::dashboard`, `http::control`, `Orchestrator::control` | `conformance_observability::the_board_shows_*`, `control_endpoints_*`, `the_workflow_editor_*` |
| Adapter write API (`set_issue_state`, `remove_issue`) backing both agent tools and operator actions | `tracker::TrackerAdapter`, `tracker::file`, `tracker::linear` | `tracker::file::tests::operator_writes_and_the_agent_tool_share_one_path` |
| Continuation guard bounding SPEC.md section 7.1's unbounded re-dispatch loop | `Orchestrator::record_continuation` | `conformance_orchestrator::a_never_moving_issue_is_suspended_instead_of_looping_forever` |

Not shipped: persisted retry queue across restarts, configurable observability settings in front
matter, the Appendix A SSH worker extension.

## §17 — Validation matrix

| Section | Suite |
| --- | --- |
| 17.1 Workflow and config parsing | `tests/conformance_workflow_config.rs` + `src/workflow.rs`, `src/config.rs`, `src/template.rs` unit tests |
| 17.2 Workspace manager and safety | `src/workspace.rs`, `src/model.rs`, `src/hooks.rs` unit tests + `conformance_orchestrator::creates_the_deterministic_workspace_and_runs_lifecycle_hooks`, `conformance_app_server::workspace_outside_the_root_is_refused_before_launch` |
| 17.3 Issue tracker adapter | `tests/conformance_tracker.rs` + `src/tracker/` unit tests |
| 17.4 Orchestrator dispatch, reconciliation, retry | `tests/conformance_orchestrator.rs` |
| 17.5 Coding-agent app-server client | `tests/conformance_app_server.rs` (plus `conformance_claude_code.rs`, `conformance_mcp_bridge.rs` for the extension backend) |
| 17.6 Observability | `tests/conformance_observability.rs` |
| 17.7 CLI and host lifecycle | `tests/conformance_cli.rs` |
| 17.8 Real integration profile | Not automated — see below |

### The protocol simulators

`src/bin/symphony-mock-codex.rs` speaks the Codex app-server wire protocol so the suite can drive
the **real** client, transport, orchestrator and HTTP surface without a Codex install, credentials
or token spend. It is the only substitution the suite makes. Scenarios are selected per session
through `MOCK_CODEX_BEHAVIOR`: `complete`, `fail`, `cancel`, `stall`, `input_required`, `approval`,
`tool_call`, `exit`, `startup_fail`, `garbage`.

`src/bin/symphony-mock-claude.rs` does the same for the Claude Code headless protocol. Its event
shapes were captured from `claude` v2.1.214 rather than written from documentation, and its
scenarios travel through argv (`--mock-behavior`) so parallel tests cannot clobber each other.
The MCP bridge suite runs the **real** `symphony-mcp-tracker` binary against the real bridge.

### §17.8 Real integration profile

Not automated: it needs a live Linear workspace and a Codex install, so it would either be skipped
in CI (and silently rot) or leak test tickets into a real tracker.

To run it by hand before production:

1. Create a throwaway Linear team and one ticket carrying your `required_labels`.
2. Point `WORKFLOW.md` at it with a real `$LINEAR_API_KEY` and `codex.command: codex app-server`.
3. Run `symphony --port 8420` and watch the dashboard through a full cycle: dispatch, turns, the
   agent's comment, the handoff state transition, and reconciliation stopping the run.
4. Move the ticket to a terminal state and confirm the workspace is removed.
5. Verify hooks and workflow path resolution behave the same on your target host OS and shell.

A skipped run is a skipped run — do not record it as a pass.

## Test inventory

| Suite | Tests |
| --- | --- |
| Unit (`cargo test --lib`) | 103 |
| `conformance_app_server` | 16 |
| `conformance_claude_code` | 16 |
| `conformance_mcp_bridge` | 9 |
| `conformance_orchestrator` | 15 |
| `conformance_tracker` | 11 |
| `conformance_observability` | 12 |
| `conformance_workflow_config` | 8 |
| `conformance_cli` | 6 |
| **Total** | **196** |
