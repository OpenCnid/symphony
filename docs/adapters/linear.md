# `linear` adapter profile

Reads issues from [Linear](https://linear.app)'s GraphQL API and exposes three scoped
provider-native tools so the coding agent can comment and hand off tickets without ever holding the
API key.

SPEC.md §11.2 requires every adapter to publish this profile.

## Selection

```yaml
tracker:
  kind: linear
  provider:
    api_key: $LINEAR_API_KEY
    team_key: MT
    require_assignee: true
```

## Provider keys

| Key | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `api_key` | string | yes | `$LINEAR_API_KEY` | **Secret.** Use a `$VAR` reference, not a literal. Falls back to the `LINEAR_API_KEY` environment variable when omitted entirely |
| `endpoint` | string | no | `https://api.linear.app/graphql` | Override for proxies and tests |
| `team_key` | string | no | none | Scope to one team, for example `MT` |
| `project_id` | string | no | none | Scope to one project. Combines with `team_key` |
| `page_size` | integer | no | `50` | `1..=250` |
| `require_assignee` | boolean | no | `false` | When true, unassigned issues are not dispatchable |
| `request_timeout_ms` | integer | no | `15000` | Per-request HTTP timeout |

**Secret environment names:** `LINEAR_API_KEY`. The launcher removes it from the coding-agent child
process, so the agent cannot read the credential even though it shares the host.

An `api_key` that resolves to an empty string — which is what an unset `$VAR` produces — is reported
as `missing_tracker_secret` at load time rather than becoming an authentication failure mid-run.

## Defaults

| Setting | Default |
| --- | --- |
| `tracker.active_states` | `["Todo", "In Progress"]` |
| `tracker.terminal_states` | `["Done", "Canceled", "Duplicate"]` |

These are Linear's out-of-the-box workflow state names. Teams that rename states must set both lists
explicitly.

## Scope, pagination and limits

Scope is an `IssueFilter` built from `team_key` and `project_id`, combined with the state or ID
selector for the call. Scope applies to **both** operations, so an issue moved out of scope during a
run reads as no longer visible and its run is stopped.

Pagination follows `pageInfo.hasNextPage` / `endCursor`, accumulating nodes in provider order.
Two integrity guards apply: a repeated cursor and a `hasNextPage` without an `endCursor` both fail
with `tracker_pagination` rather than looping, and a call is capped at 200 pages.

## Identity mapping

| Normalized field | Source |
| --- | --- |
| `id` | `issue.id` — Linear's UUID, used as the opaque dispatch identity |
| `identifier` | `issue.identifier`, for example `MT-649` |
| `native_ref` | `{ issue_id, issue_identifier, team_id, team_key, state_id }` |

`native_ref` carries only non-secret identifiers, and exists so the agent tools can act without
teaching the orchestrator anything about Linear.

## Field mapping

| Normalized field | Source | Notes |
| --- | --- | --- |
| `title` | `title` | Required, non-empty |
| `state` | `state.name` | Provider spelling preserved; compared case-insensitively |
| `description` | `description` | |
| `priority` | `priority` | Linear's `1` (Urgent) … `4` (Low); `0` means "no priority" and sorts with null |
| `branch_name` | `branchName` | |
| `url` | `url` | |
| `assignee_id` | `assignee.id` | |
| `labels` | `labels.nodes[].name` | First 50; trimmed, lowercased, deduplicated |
| `blocked_by` | `inverseRelations.nodes[]` where `type == "blocks"` | First 25, best effort |
| `created_at`, `updated_at` | `createdAt`, `updatedAt` | RFC 3339 |

### `dispatchable`

Derived, explicit, never inferred by the scheduler. `true` only when **both** hold:

- **No open blocker.** A `blocks` relation whose source issue is not in a finished state blocks
  dispatch. Finished means `done`, `completed`, `canceled`, `cancelled`, `duplicate`, `merged` or
  `released`, matched case-insensitively. Because teams rename states freely, an unrecognized
  blocker state is treated as **still blocking** — the safe direction.
- **Assignee present**, when `require_assignee` is `true`.

A record is malformed only when `id`, `identifier`, `title` or `state.name` is missing or blank.

## Error mapping

| Condition | Category |
| --- | --- |
| Bad `page_size`, `require_assignee`, `request_timeout_ms`, or HTTP client construction | `invalid_tracker_config` |
| `api_key` resolves empty and `$LINEAR_API_KEY` unset | `missing_tracker_secret` |
| Connection refused, DNS failure, TLS failure, timeout | `tracker_request` |
| HTTP 4xx/5xx other than 429 | `tracker_status` (carries the status code) |
| HTTP 429 | `tracker_rate_limited` (carries `retry_after_ms` from `Retry-After`) |
| GraphQL `errors[]` mentioning "rate limit" | `tracker_rate_limited` |
| Other GraphQL `errors[]`, missing `data`, missing/invalid `issues.nodes` | `tracker_response` |
| A record requested by `fetch_issues_by_ids` is malformed | `tracker_response` |
| Repeated cursor, `hasNextPage` with no `endCursor`, page cap exceeded | `tracker_pagination` |

Malformed records are omitted (and logged) during a state-list read, but fail an ID refresh.

## Agent tools

All three are **scoped to the issue the session is working on** — the agent cannot name a different
ticket. They execute inside the Symphony process with the configured credential.

| Tool | Arguments | Mutates | Behavior |
| --- | --- | --- | --- |
| `linear_get_issue` | none | no | Returns the current normalized snapshot of this issue |
| `linear_add_comment` | `body` (string, required) | **yes** | Posts a comment via `commentCreate` |
| `linear_update_issue_state` | `state_name` (string, required) | **yes** | Resolves the named workflow state within the issue's team, then applies it via `issueUpdate` |

Authorization is whatever the API key grants, narrowed to the current issue. `linear_update_issue_state`
can move a ticket to any state on its team, including terminal ones — if you want the agent to hand
off rather than close, say so in the prompt (the example `WORKFLOW.md` does).

**Result semantics.** Every call returns `{success, output, data?}`. Invalid arguments fail before
any request is made. Transport and provider failures return the portable error category in `output`
with `success: false`. An unsupported tool name returns a structured failure. In every case the
session continues — a failing tool never stalls a run.

**Idempotency.** Neither mutation is idempotent. `linear_add_comment` posts a new comment each call,
so a retried run can leave duplicate comments; `linear_update_issue_state` is naturally convergent.
Linear's API is rate limited, and 429s surface as `tracker_rate_limited` with the provider's
`Retry-After` when present.
