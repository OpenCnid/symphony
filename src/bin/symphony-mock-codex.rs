//! A Codex app-server protocol simulator.
//!
//! Speaks enough of the app-server protocol for Symphony to drive a complete session without a
//! real Codex install, API credentials or token spend. It exists for three reasons:
//!
//! * conformance tests can exercise the real client, transport and orchestrator paths;
//! * `make demo` / local smoke runs work on a laptop with no network;
//! * operators can validate hooks, workspaces and the dashboard before pointing at real Codex.
//!
//! Behaviour is driven entirely by environment variables so a workflow can select a scenario
//! without changing code:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `MOCK_CODEX_BEHAVIOR` | `complete` (default), `fail`, `cancel`, `stall`, `input_required`, `approval`, `tool_call`, `exit`, `startup_fail`, `garbage` |
//! | `MOCK_CODEX_TOOL` | Tool name used by the `tool_call` behaviour |
//! | `MOCK_CODEX_TOOL_ARGS` | JSON arguments for that tool call |
//! | `MOCK_CODEX_DELAY_MS` | Delay before the turn terminates |
//! | `MOCK_CODEX_TOKENS_PER_TURN` | Tokens added to the absolute totals each turn (default 100) |
//! | `MOCK_CODEX_TRANSCRIPT` | Append a JSON-lines transcript of what the mock saw |

use std::io::{BufRead, Write};
use std::time::Duration;

use serde_json::{json, Value as Json};

fn main() {
    let behavior = env_or("MOCK_CODEX_BEHAVIOR", "complete");
    let delay = Duration::from_millis(
        std::env::var("MOCK_CODEX_DELAY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    );
    let tokens_per_turn: u64 = std::env::var("MOCK_CODEX_TOKENS_PER_TURN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);

    record(&json!({
        "kind": "startup",
        "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
        "behavior": behavior,
        // Recorded so tests can prove tracker secrets are not inherited by the child.
        "linear_api_key_present": std::env::var("LINEAR_API_KEY").is_ok(),
    }));

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();

    let mut turn_number: u64 = 0;
    let mut total_tokens: u64 = 0;

    while let Some(Ok(line)) = lines.next() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(message): Result<Json, _> = serde_json::from_str(line) else {
            record(&json!({ "kind": "unparsed", "line": line }));
            continue;
        };

        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();

        record(&json!({ "kind": "received", "method": method, "message": message }));

        match method.as_str() {
            "initialize" => {
                if behavior == "startup_fail" {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": "mock startup failure" }
                    }));
                    return;
                }
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "serverInfo": { "name": "symphony-mock-codex", "version": "1" },
                        "capabilities": { "experimentalApi": true }
                    }
                }));
            }

            "initialized" => {}

            "thread/start" => {
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "thread": { "id": "mock-thread-1" } }
                }));
                if behavior == "exit" {
                    return;
                }
                if behavior == "garbage" {
                    // Non-protocol chatter on stdout must not kill the session.
                    println!("warning: this line is not JSON");
                    let _ = std::io::stdout().flush();
                }
            }

            "turn/start" => {
                turn_number += 1;
                let turn_id = format!("mock-turn-{turn_number}");
                send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "turn": { "id": turn_id } }
                }));

                let prompt = message
                    .get("params")
                    .and_then(|p| p.get("input"))
                    .and_then(|i| i.as_array())
                    .and_then(|items| items.first())
                    .and_then(|item| item.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string();
                record(&json!({ "kind": "turn", "number": turn_number, "prompt": prompt }));

                total_tokens += tokens_per_turn;
                emit_progress(total_tokens);

                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }

                match behavior.as_str() {
                    "stall" => {
                        // Deliberately produce no further output so the orchestrator's stall
                        // detector and the client's turn timeout can both be exercised.
                        loop {
                            std::thread::sleep(Duration::from_secs(3600));
                        }
                    }
                    "fail" => send(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/failed",
                        "params": { "reason": "mock turn failure" }
                    })),
                    "cancel" => send(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/cancelled",
                        "params": { "reason": "mock cancellation" }
                    })),
                    "input_required" => send(&json!({
                        "jsonrpc": "2.0",
                        "method": "turn/needs_input",
                        "params": { "question": "which database?" }
                    })),
                    "approval" => {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": 9001,
                            "method": "item/commandExecution/requestApproval",
                            "params": { "command": "rm -rf ./build" }
                        }));
                        // The client's decision arrives on stdin; wait for it before finishing.
                        if let Some(Ok(reply)) = lines.next() {
                            record(&json!({ "kind": "approval_reply", "line": reply }));
                        }
                        complete_turn();
                    }
                    "tool_call" => {
                        let name = env_or("MOCK_CODEX_TOOL", "linear_get_issue");
                        let arguments: Json = std::env::var("MOCK_CODEX_TOOL_ARGS")
                            .ok()
                            .and_then(|v| serde_json::from_str(&v).ok())
                            .unwrap_or_else(|| json!({}));
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": 9002,
                            "method": "item/tool/call",
                            "params": { "name": name, "arguments": arguments }
                        }));
                        if let Some(Ok(reply)) = lines.next() {
                            record(&json!({ "kind": "tool_reply", "line": reply }));
                        }
                        complete_turn();
                    }
                    _ => complete_turn(),
                }
            }

            _ => {
                // Responses to our own requests (approvals, tool results) land here.
                record(&json!({ "kind": "other", "message": message }));
            }
        }
    }
}

/// Emit an assistant message plus an absolute token-usage update.
fn emit_progress(total_tokens: u64) {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "item/agentMessage",
        "params": { "text": "mock agent is working" }
    }));
    send(&json!({
        "jsonrpc": "2.0",
        "method": "thread/tokenUsage/updated",
        "params": {
            "tokenUsage": {
                // Absolute cumulative totals, plus a delta-style sibling the client must ignore.
                "total": {
                    "input_tokens": total_tokens / 2,
                    "output_tokens": total_tokens / 2,
                    "total_tokens": total_tokens
                },
                "last_token_usage": { "input_tokens": 7, "output_tokens": 7, "total_tokens": 14 }
            },
            "rate_limits": { "primary": { "used_percent": 3.5, "window_minutes": 300 } }
        }
    }));
}

fn complete_turn() {
    send(&json!({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": { "status": "completed" }
    }));
}

fn send(message: &Json) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{message}");
    let _ = stdout.flush();
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// Append one JSON line to the transcript, when one was requested.
fn record(entry: &Json) {
    let Ok(path) = std::env::var("MOCK_CODEX_TRANSCRIPT") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{entry}");
    }
}
