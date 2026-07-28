---
# Credential-free local demo.
#
#     make demo
#
# or, by hand:
#
#     cargo build
#     export SYMPHONY_MOCK_CODEX="$PWD/target/debug/symphony-mock-codex"
#     ./target/debug/symphony examples/demo/WORKFLOW.md --port 8420
#
# Reads work from examples/demo/issues.json and drives `symphony-mock-codex`, a protocol simulator
# that speaks the Codex app-server wire format without needing Codex, credentials or network
# access. Open http://127.0.0.1:8420 to watch it run.
#
# Edit issues.json while it is running: move DEMO-2 to "Done" and watch reconciliation stop the run
# and clean its workspace.

tracker:
  kind: file
  provider:
    # Relative to this file's directory.
    path: ./issues.json
  required_labels: [symphony]
  active_states: [Todo, In Progress]
  terminal_states: [Done, Canceled]

polling:
  interval_ms: 3000

workspace:
  root: ./workspaces

hooks:
  after_create: |
    echo "workspace bootstrapped at $(date)" > BOOTSTRAP.txt
  timeout_ms: 15000

agent:
  max_concurrent_agents: 2
  max_turns: 3
  max_retry_backoff_ms: 60000

codex:
  # The launch command runs through the POSIX shell with the per-issue workspace as cwd, so it is
  # the shell -- not Symphony -- that expands `$SYMPHONY_MOCK_CODEX`. Point that variable at the
  # binary `cargo build` produced, or replace this line with `codex app-server` to run for real.
  # MOCK_CODEX_DELAY_MS slows each turn down so the dashboard is readable.
  command: MOCK_CODEX_DELAY_MS=4000 "$SYMPHONY_MOCK_CODEX"
  stall_timeout_ms: 120000

server:
  port: 8420
---

# Task

You are working on `{{ issue.identifier }}`: **{{ issue.title }}**.

{% if issue.description %}{{ issue.description }}{% endif %}

Priority: {{ issue.priority }}
Labels: {% for label in issue.labels %}`{{ label }}` {% endfor %}
{% if attempt %}This is continuation attempt {{ attempt }}.{% endif %}

Make the smallest change that solves the issue, add a test that would fail without it, and run the
test suite before you finish.

## Finishing

You are running unattended. Nobody will read a question, so never ask for confirmation or hand a
follow-up action to a human — decide, act, and record what you did.

When the work is done, or you are genuinely blocked:

1. Call `file_add_comment` with what you changed and anything a reviewer needs to know. If you are
   blocked, say precisely what is missing.
2. Call `file_update_issue_state` with `Human Review`.

**The run does not end until you move the issue.** Symphony re-dispatches an issue that stays in an
active state, so leaving it in place starts another agent on the same work.
