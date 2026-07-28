//! MCP server exposing the selected tracker adapter's tools to a Claude Code session.
//!
//! Symphony launches this as a stdio MCP server via `claude --mcp-config`. It holds **no tracker
//! credential**: `tools/list` and `tools/call` are forwarded to a loopback endpoint inside the
//! Symphony process, which executes the tool with the configured adapter auth and returns only the
//! result. That keeps SPEC.md section 10.5's boundary intact -- the coding agent gets tool results,
//! never a token -- while giving Claude Code the same provider-native tools the Codex backend
//! receives through `dynamicTools`.
//!
//! Configuration arrives through the environment Symphony sets on the child:
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `SYMPHONY_BRIDGE_URL` | Loopback endpoint, e.g. `http://127.0.0.1:54321` |
//! | `SYMPHONY_BRIDGE_TOKEN` | Per-session bearer token |
//!
//! Speaks JSON-RPC 2.0 over newline-delimited stdio, MCP protocol revision `2024-11-05`.

use std::io::{BufRead, Write};

use serde_json::{json, Value as Json};

/// MCP protocol revision this server implements.
const PROTOCOL_VERSION: &str = "2024-11-05";
/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC "internal error".
const INTERNAL_ERROR: i64 = -32603;

fn main() {
    let url = std::env::var(symphony::agent::bridge::BRIDGE_URL_ENV).unwrap_or_default();
    let token = std::env::var(symphony::agent::bridge::BRIDGE_TOKEN_ENV).unwrap_or_default();

    if url.is_empty() || token.is_empty() {
        eprintln!(
            "symphony-mcp-tracker: {} and {} must be set; this binary is launched by Symphony, \
             not run directly",
            symphony::agent::bridge::BRIDGE_URL_ENV,
            symphony::agent::bridge::BRIDGE_TOKEN_ENV
        );
        std::process::exit(2);
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .expect("http client");

    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let Ok(request): Result<Json, _> = serde_json::from_str(line) else {
            eprintln!("symphony-mcp-tracker: ignoring non-JSON line");
            continue;
        };

        let method = request
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let id = request.get("id").cloned();

        // Notifications carry no id and must not be answered.
        let Some(id) = id else {
            continue;
        };

        let response = match method.as_str() {
            "initialize" => ok(
                &id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "symphony-tracker",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ),

            "ping" => ok(&id, json!({})),

            "tools/list" => match list_tools(&client, &url, &token) {
                Ok(tools) => ok(&id, json!({ "tools": tools })),
                Err(e) => err(&id, INTERNAL_ERROR, &format!("could not list tools: {e}")),
            },

            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Json::Null);
                let name = params
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default()
                    .to_string();
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                match call_tool(&client, &url, &token, &name, &arguments) {
                    // A failed tool is a *result* with `isError`, not a JSON-RPC error: the session
                    // must keep going so the agent can adapt (SPEC.md section 10.5).
                    Ok((success, output)) => ok(
                        &id,
                        json!({
                            "content": [{ "type": "text", "text": output }],
                            "isError": !success,
                        }),
                    ),
                    Err(e) => ok(
                        &id,
                        json!({
                            "content": [{ "type": "text", "text": format!("tool bridge error: {e}") }],
                            "isError": true,
                        }),
                    ),
                }
            }

            other => err(&id, METHOD_NOT_FOUND, &format!("unknown method `{other}`")),
        };

        send(&response);
    }
}

/// Fetch the adapter's advertised tool specs, translated into MCP shape.
fn list_tools(
    client: &reqwest::blocking::Client,
    url: &str,
    token: &str,
) -> Result<Vec<Json>, String> {
    let response = client
        .get(format!("{url}/tools"))
        .bearer_auth(token)
        .send()
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("bridge returned HTTP {}", response.status()));
    }
    let body: Json = response.json().map_err(|e| e.to_string())?;

    Ok(body
        .get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|spec| {
            json!({
                "name": spec.get("name").cloned().unwrap_or(Json::Null),
                "description": spec.get("description").cloned().unwrap_or(Json::Null),
                // Symphony's ToolSpec already serializes the schema as `inputSchema`.
                "inputSchema": spec
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            })
        })
        .collect())
}

/// Execute one tool through the bridge, returning `(success, output)`.
fn call_tool(
    client: &reqwest::blocking::Client,
    url: &str,
    token: &str,
    name: &str,
    arguments: &Json,
) -> Result<(bool, String), String> {
    let response = client
        .post(format!("{url}/call"))
        .bearer_auth(token)
        .json(&json!({ "name": name, "arguments": arguments }))
        .send()
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("bridge returned HTTP {}", response.status()));
    }
    let body: Json = response.json().map_err(|e| e.to_string())?;

    let success = body
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let output = body
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Structured payloads are appended so the agent can read them without a second call.
    let output = match body.get("data") {
        Some(data) if !data.is_null() => format!(
            "{output}\n\n{}",
            serde_json::to_string_pretty(data).unwrap_or_default()
        ),
        _ => output,
    };

    Ok((success, output))
}

fn ok(id: &Json, result: Json) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: &Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn send(message: &Json) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{message}");
    let _ = stdout.flush();
}
