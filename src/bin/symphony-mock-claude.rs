//! A Claude Code headless-protocol simulator.
//!
//! Speaks the `--output-format stream-json` / `--input-format stream-json` wire format that
//! `claude -p` produces, so Symphony's Claude Code backend can be conformance-tested without a
//! Claude Code install, credentials or token spend. The event shapes here were captured from
//! `claude` v2.1.214 rather than written from documentation.
//!
//! Scenarios are selected through **argv** (via `claude.extra_args`) rather than the environment,
//! so tests running in parallel inside one process cannot clobber each other. Each flag also has an
//! environment fallback for interactive use.
//!
//! | Flag | Env fallback | Meaning |
//! | --- | --- | --- |
//! | `--mock-behavior` | `MOCK_CLAUDE_BEHAVIOR` | `complete` (default), `fail`, `stall`, `exit`, `garbage`, `tools`, `denials` |
//! | `--mock-delay-ms` | `MOCK_CLAUDE_DELAY_MS` | Delay before each turn's `result` |
//! | `--mock-tokens` | `MOCK_CLAUDE_TOKENS_PER_TURN` | Output tokens reported per turn (default 100) |
//! | `--mock-cost` | `MOCK_CLAUDE_COST_PER_TURN` | USD added to the cumulative session cost each turn (default 0.01) |
//! | `--mock-transcript` | `MOCK_CLAUDE_TRANSCRIPT` | Append a JSON-lines transcript of argv, cwd and prompts |

use std::io::{BufRead, Write};
use std::time::Duration;

use serde_json::{json, Value as Json};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let behavior = setting(&args, "--mock-behavior", "MOCK_CLAUDE_BEHAVIOR")
        .unwrap_or_else(|| "complete".to_string());
    let delay = Duration::from_millis(
        setting(&args, "--mock-delay-ms", "MOCK_CLAUDE_DELAY_MS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    );
    let tokens_per_turn: u64 = setting(&args, "--mock-tokens", "MOCK_CLAUDE_TOKENS_PER_TURN")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let cost_per_turn: f64 = setting(&args, "--mock-cost", "MOCK_CLAUDE_COST_PER_TURN")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.01);
    let transcript = setting(&args, "--mock-transcript", "MOCK_CLAUDE_TRANSCRIPT");

    // Symphony assigns the session identity with --session-id; echo it back like the real CLI.
    let session_id = flag_value(&args, "--session-id")
        .unwrap_or_else(|| "00000000-0000-4000-8000-000000000000".to_string());
    let model = flag_value(&args, "--model").unwrap_or_else(|| "claude-mock".to_string());
    let permission_mode =
        flag_value(&args, "--permission-mode").unwrap_or_else(|| "default".to_string());

    record(
        &transcript,
        &json!({
            "kind": "startup",
            "argv": args,
            "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            "behavior": behavior,
            "session_id": session_id,
            "permission_mode": permission_mode,
            // Recorded so tests can prove tracker secrets are not inherited by the child.
            "linear_api_key_present": std::env::var("LINEAR_API_KEY").is_ok(),
            "bridge_url_present": std::env::var("SYMPHONY_BRIDGE_URL").is_ok(),
            // A real `claude` inheriting these would present as the surrounding session instead of
            // starting its own, so tests assert the child's view of them directly.
            "inherited_claude_vars": std::env::vars()
                .map(|(k, _)| k)
                .filter(|k| k == "CLAUDECODE" || k.starts_with("CLAUDE_CODE_") || k == "CLAUDE_PID")
                .collect::<Vec<_>>(),
        }),
    );

    if behavior == "exit" {
        return;
    }

    let mut turn = 0u64;
    let mut cost = 0.0f64;

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let Ok(message): Result<Json, _> = serde_json::from_str(&line) else {
            record(&transcript, &json!({ "kind": "unparsed", "line": line }));
            continue;
        };

        let prompt = message
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
            .and_then(|items| items.first())
            .and_then(|item| item.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or_default()
            .to_string();

        turn += 1;
        cost += cost_per_turn;
        record(
            &transcript,
            &json!({ "kind": "turn", "number": turn, "prompt": prompt }),
        );

        // Every turn re-emits system/init, exactly as the real CLI does.
        send(&json!({
            "type": "system",
            "subtype": "init",
            "session_id": session_id,
            "model": model,
            "permissionMode": permission_mode,
            "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default(),
            "tools": ["Read", "Write", "Bash"],
            "uuid": format!("init-{turn}"),
        }));

        send(&json!({
            "type": "rate_limit_event",
            "session_id": session_id,
            "rate_limit_info": {
                "status": "allowed",
                "rateLimitType": "five_hour",
                "resetsAt": 1785215400u64,
            },
            "uuid": format!("rl-{turn}"),
        }));

        if behavior == "garbage" {
            // Non-protocol chatter on stdout must not kill the session.
            println!("warning: this line is not JSON");
            let _ = std::io::stdout().flush();
        }

        if behavior == "tools" {
            send(&json!({
                "type": "assistant",
                "session_id": session_id,
                "message": { "role": "assistant", "content": [
                    { "type": "tool_use", "id": format!("toolu_{turn}"), "name": "Write",
                      "input": { "file_path": "notes.md", "content": "work" } }
                ]},
                "uuid": format!("a-tool-{turn}"),
            }));
            send(&json!({
                "type": "user",
                "session_id": session_id,
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": format!("toolu_{turn}"),
                      "content": "File created successfully" }
                ]},
                "uuid": format!("u-tool-{turn}"),
            }));
        }

        send(&json!({
            "type": "assistant",
            "session_id": session_id,
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "mock agent is working" }],
                "usage": { "input_tokens": 2, "output_tokens": tokens_per_turn },
            },
            "uuid": format!("a-{turn}"),
        }));

        if behavior == "stall" {
            // Deliberately produce no `result`, so the turn timeout and the orchestrator's stall
            // detector can both be exercised.
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }

        if !delay.is_zero() {
            std::thread::sleep(delay);
        }

        let denials = if behavior == "denials" {
            json!([{ "tool_name": "Bash", "tool_use_id": format!("toolu_denied_{turn}") }])
        } else {
            json!([])
        };

        let failed = behavior == "fail";
        send(&json!({
            "type": "result",
            "subtype": if failed { "error_during_execution" } else { "success" },
            "session_id": session_id,
            "is_error": failed,
            "stop_reason": if failed { "error" } else { "end_turn" },
            "num_turns": 1,
            "result": if failed { "mock failure" } else { "mock turn complete" },
            "permission_denials": denials,
            "duration_ms": 5,
            "total_cost_usd": cost,
            "usage": {
                "input_tokens": 2,
                "cache_creation_input_tokens": 10,
                "cache_read_input_tokens": 20,
                "output_tokens": tokens_per_turn,
            },
            "uuid": format!("r-{turn}"),
        }));
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn send(message: &Json) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{message}");
    let _ = stdout.flush();
}

/// Read a setting from argv, falling back to an environment variable.
fn setting(args: &[String], flag: &str, env: &str) -> Option<String> {
    flag_value(args, flag).or_else(|| std::env::var(env).ok())
}

/// Append one JSON line to the transcript, when one was requested.
fn record(path: &Option<String>, entry: &Json) {
    let Some(path) = path else {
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
