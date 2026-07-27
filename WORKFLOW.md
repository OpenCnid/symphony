---
# Symphony workflow contract.
#
# This file is the whole configuration surface: runtime settings live in the YAML front matter,
# and the Markdown body below is the per-issue prompt. Symphony watches this file and re-applies
# changes without a restart.
#
# This example targets Linear. For a credential-free local run, see examples/demo/WORKFLOW.md.

tracker:
  kind: linear
  provider:
    # Resolved from the environment at load time. The value never reaches the coding agent:
    # Symphony strips LINEAR_API_KEY from the child process and runs tracker tools host-side.
    api_key: $LINEAR_API_KEY
    # Scope selection. Narrow this: it is the main control over what work can reach an agent.
    team_key: MT
    # Only dispatch issues that have somebody accountable for them.
    require_assignee: true
  # Every one of these labels must be present for an issue to be dispatched or continued.
  required_labels: [symphony]
  active_states: [Todo, In Progress]
  terminal_states: [Done, Canceled, Duplicate]

polling:
  interval_ms: 30000

workspace:
  # Relative paths resolve against this file's directory; `~` and `$VAR` are expanded.
  root: ~/symphony_workspaces

hooks:
  # Runs once, when the workspace directory is first created. Failure aborts creation.
  after_create: |
    set -euo pipefail
    git clone --depth 50 "$SYMPHONY_REPO_URL" .
  # Runs before every attempt. Failure aborts that attempt.
  before_run: |
    set -euo pipefail
    git fetch origin
    git checkout main
    git pull --ff-only
  timeout_ms: 120000

agent:
  max_concurrent_agents: 4
  max_turns: 20
  max_retry_backoff_ms: 300000
  max_concurrent_agents_by_state:
    In Progress: 3

codex:
  command: codex app-server
  approval_policy: on-request
  thread_sandbox: workspace-write
  turn_timeout_ms: 3600000
  read_timeout_ms: 5000
  stall_timeout_ms: 300000
  # Extension. Leave false unless you have read docs/SECURITY.md and accept the posture:
  # true grants every command-execution and file-change approval for the session.
  auto_approve: false

server:
  port: 8420
---

# Task

You are working on `{{ issue.identifier }}`: **{{ issue.title }}**.

{% if issue.description %}
## Description

{{ issue.description }}
{% endif %}

{% if issue.labels.size > 0 %}Labels: {% for label in issue.labels %}`{{ label }}` {% endfor %}{% endif %}
{% if issue.url %}Tracker: {{ issue.url }}{% endif %}
{% if issue.branch_name %}Suggested branch: `{{ issue.branch_name }}`{% endif %}
{% if attempt %}
> This is continuation attempt {{ attempt }}. Check what already exists in this workspace before
> starting anything new.
{% endif %}

## How to work

1. Read the existing code before changing it. Match the conventions already in the file.
2. Make the smallest change that fully solves the issue. Do not refactor opportunistically.
3. Add or update tests that would fail without your change.
4. Run the project's test suite and linters. Do not stop while they are red.

## Proof of work

Before you finish, post a comment on the ticket with `linear_add_comment` containing:

- what changed and why;
- the commands you ran and their results;
- anything you deliberately left out of scope.

## Handoff

When the work is complete and verified, move the ticket to `Human Review` with
`linear_update_issue_state`. Do not move it to `Done` yourself -- a human closes the loop.

If you cannot finish -- missing access, ambiguous requirements, a blocker you cannot resolve --
say so explicitly in a comment and leave the ticket where it is. Do not guess.
