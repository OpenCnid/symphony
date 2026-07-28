# `file` adapter profile

A tracker backed by a JSON document on disk. It needs no credentials, no network and no provider
account, which makes it the right choice for local runs, demos, CI, and for teams who would rather
keep a small work queue in the repository than wire up a tracker.

SPEC.md §11.2 requires every adapter to publish this profile.

## Selection

```yaml
tracker:
  kind: file
  provider:
    path: ./issues.json
```

## Provider keys

| Key | Type | Required | Default | Notes |
| --- | --- | --- | --- | --- |
| `path` | string | yes | — | Path to the JSON document. `~` expands; a relative path resolves against the directory containing `WORKFLOW.md`, so a repo-owned workflow works from any cwd |

No secrets. `secret_environment_names()` returns empty.

## Defaults

| Setting | Default |
| --- | --- |
| `tracker.active_states` | `["Todo", "In Progress"]` |
| `tracker.terminal_states` | `["Done", "Canceled"]` |

## Document format

Either a top-level array, or an object with an `issues` array:

```json
{
  "issues": [
    {
      "id": "01J8QK",
      "identifier": "DEMO-1",
      "title": "Add a health endpoint",
      "state": "Todo",
      "description": "The service needs GET /healthz returning 200.",
      "priority": 1,
      "labels": ["symphony", "backend"],
      "url": "https://tracker.example/DEMO-1",
      "dispatchable": true,
      "assignee_id": "u_123",
      "branch_name": "demo-1-healthz",
      "native_ref": { "sprint": "2026-W09" },
      "blocked_by": [{ "identifier": "DEMO-9", "state": "In Progress" }],
      "created_at": "2026-02-24T09:00:00Z",
      "updated_at": "2026-02-24T09:30:00Z"
    }
  ]
}
```

## Scope, pagination and limits

The whole document is the scope; there is no server-side filtering. The file is re-read on every
call, so edits take effect on the next poll tick without a restart. There is no pagination and no
request limit — the practical ceiling is how large a JSON file you want to parse each tick.

## Field mapping

| Normalized field | Source | Notes |
| --- | --- | --- |
| `id` | `id` | Required, non-empty. The opaque dispatch identity |
| `identifier` | `identifier` | Required, non-empty, must be unique — it names the workspace |
| `title` | `title` | Required, non-empty |
| `state` | `state` | Required. Provider spelling preserved; compared case-insensitively |
| `dispatchable` | `dispatchable` | **Defaults to `true`** when the key is absent, since a hand-maintained queue is dispatchable unless it says otherwise |
| `native_ref` | `native_ref` | Preserved verbatim when it is a non-empty object; anything else normalizes to `null` |
| `labels` | `labels` | Trimmed, lowercased, blanks dropped, duplicates removed |
| `priority` | `priority` | Integer or null. `1..4` sort ahead of everything else |
| `created_at`, `updated_at` | same | RFC 3339, or `null` when unparseable |
| `description`, `url`, `branch_name`, `assignee_id` | same | Trimmed; blank becomes `null` |
| `blocked_by` | `blocked_by` | Entries with no usable field are dropped |

A record is **malformed** only when `id`, `identifier`, `title` or `state` is missing or blank.
Unusable optional metadata degrades to `null` or an empty list instead.

## Error mapping

| Condition | Category |
| --- | --- |
| `path` missing, blank or not a string | `invalid_tracker_config` |
| File cannot be read (missing, permissions) | `tracker_request` |
| Not valid JSON | `tracker_response` |
| Neither a top-level array nor an `issues` array | `tracker_response` |
| A record cannot be decoded into the expected shape | `tracker_response` |
| A record requested by `fetch_issues_by_ids` is malformed | `tracker_response` |

Malformed records encountered during a **state-list** read are omitted and logged at `warn` — they
were never safe to dispatch. During an **ID refresh** they fail the call instead, because the
orchestrator reads omission as "no longer visible" and would silently stop a live run.

Both operations return an empty result without touching the file when given an empty input list.

## Agent tools

Three, mirroring the `linear` adapter so a workflow written against one runs against the other:

| Tool | Arguments | Effect |
| --- | --- | --- |
| `file_get_issue` | none | Returns the current record for this session's issue |
| `file_add_comment` | `body` | Appends `{ "body": ... }` to the record's `comments` array |
| `file_update_issue_state` | `state_name` | Sets the record's `state` |

Without a write path nothing can move a ticket out of an active state, and every run ends in the
[continuation guard](../backends/claude-code.md#the-continuation-guard) instead of a handoff. **A
workflow prompt should end by calling `file_update_issue_state`.**

The tools carry the same guarantees as every other provider-native tool:

- **The issue is server-side state.** The agent supplies arguments only; a `id` or `identifier`
  argument is an unknown argument, not a way to reach a different ticket.
- **Only advertised names execute.** Anything else returns a structured failure and the session
  continues.
- A failure — blank `state_name`, a missing `body`, an issue no longer in the document — is
  reported to the agent and leaves the file untouched.

Writes re-read the document, edit it as raw JSON and rewrite it through a temporary file plus a
rename. Fields this adapter does not model survive untouched, and an interrupted write cannot
truncate the queue.

> [!NOTE]
> There is no file locking. The document is assumed to have one Symphony writing it; concurrent
> agents on *different* issues are serialized by the orchestrator's single authority, but an
> external process editing the same file at the same moment can lose an update.
