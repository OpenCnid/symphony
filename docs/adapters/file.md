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

None. The `file` adapter advertises no provider-native tools, so an agent working a `file`-backed
issue cannot mutate the queue. If you need the agent to report progress, have it write to the
workspace and read the result yourself.
