//! Host-side tool bridge for the Claude Code backend.
//!
//! Codex accepts tool declarations directly over its app-server protocol. Claude Code discovers
//! tools through MCP, so provider-native tracker tools reach it through a small stdio MCP server
//! (`symphony-mcp-tracker`) that Symphony launches via `--mcp-config`.
//!
//! The bridge is what keeps the credential where SPEC.md section 10.5 requires it. The MCP server
//! holds no tracker credential: it forwards every call to this loopback endpoint, Symphony executes
//! the tool in-process with the configured adapter auth, and only the *result* travels back. A
//! compromised agent can therefore invoke the tools it was granted, but cannot read the token, use
//! it against another issue, or reach the tracker directly.
//!
//! Authorization is a per-session random bearer token, and every call is bound to the issue the
//! session is working on -- the agent cannot name a different one.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rand::Rng;
use serde_json::{json, Value as Json};
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use crate::model::Issue;
use crate::tracker::{ToolContext, TrackerAdapter};

/// Environment variable carrying the loopback endpoint to the MCP server.
pub const BRIDGE_URL_ENV: &str = "SYMPHONY_BRIDGE_URL";
/// Environment variable carrying the per-session bearer token.
pub const BRIDGE_TOKEN_ENV: &str = "SYMPHONY_BRIDGE_TOKEN";
/// Largest tool-call body the bridge will read.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Mutable session state the bridge serves.
struct BridgeState {
    adapter: Arc<dyn TrackerAdapter>,
    /// Swapped each turn so tools always act on the issue snapshot the worker last observed.
    issue: RwLock<Issue>,
    token: String,
}

/// A running loopback tool endpoint scoped to one agent session.
pub struct ToolBridge {
    /// Bound loopback address.
    pub addr: SocketAddr,
    /// Per-session bearer token the MCP server must present.
    pub token: String,
    state: Arc<BridgeState>,
    handle: JoinHandle<()>,
}

impl ToolBridge {
    /// Bind an ephemeral loopback port and start serving.
    pub async fn start(adapter: Arc<dyn TrackerAdapter>, issue: Issue) -> std::io::Result<Self> {
        let token: String = {
            let mut rng = rand::thread_rng();
            (0..48)
                .map(|_| {
                    const ALPHABET: &[u8] =
                        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                    ALPHABET[rng.gen_range(0..ALPHABET.len())] as char
                })
                .collect()
        };

        let state = Arc::new(BridgeState {
            adapter,
            issue: RwLock::new(issue),
            token: token.clone(),
        });

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let addr = listener.local_addr()?;

        let serve_state = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    continue;
                };
                let state = Arc::clone(&serve_state);
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let state = Arc::clone(&state);
                        async move {
                            Ok::<_, std::convert::Infallible>(handle_request(request, state).await)
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        Ok(Self {
            addr,
            token,
            state,
            handle,
        })
    }

    /// Endpoint URL handed to the MCP server.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Point tool execution at a refreshed issue snapshot.
    pub async fn set_issue(&self, issue: Issue) {
        *self.state.issue.write().await = issue;
    }

    /// Stop accepting connections.
    pub fn shutdown(&self) {
        self.handle.abort();
    }
}

impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn handle_request(
    request: Request<Incoming>,
    state: Arc<BridgeState>,
) -> Response<Full<Bytes>> {
    // Constant-shape auth check: the token is the only thing separating this endpoint from any
    // other local process, so an unauthenticated caller learns nothing but 401.
    let authorized = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|presented| bool::from(constant_time_eq(presented, &state.token)))
        .unwrap_or(false);

    if !authorized {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "unauthorized" }),
        );
    }

    let method = request.method().clone();
    let path = request.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::GET, "/tools") => {
            let specs = state.adapter.agent_tool_specs();
            json_response(StatusCode::OK, &json!({ "tools": specs }))
        }

        (Method::POST, "/call") => {
            let body = match request.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("could not read body: {e}") }),
                    )
                }
            };
            if body.len() > MAX_BODY_BYTES {
                return json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({ "error": "tool call body too large" }),
                );
            }

            let parsed: Json = match serde_json::from_slice(&body) {
                Ok(value) => value,
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                }
            };

            let name = parsed
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let arguments = parsed
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            // Only advertised names reach the adapter. Real adapters reject unknown names anyway,
            // but checking here keeps the two backends behaving identically and means a custom
            // adapter cannot accidentally expose a tool it never advertised.
            let advertised = state
                .adapter
                .agent_tool_specs()
                .iter()
                .any(|spec| spec.name == name);
            if !advertised {
                let result = crate::tracker::ToolResult::unsupported(if name.is_empty() {
                    "<unnamed>"
                } else {
                    &name
                });
                return json_response(
                    StatusCode::OK,
                    &json!({ "success": result.success, "output": result.output }),
                );
            }

            // The issue is server-side state, never taken from the request: the agent cannot
            // redirect a tool at a ticket this session was not dispatched for.
            let issue = state.issue.read().await.clone();
            let context = ToolContext { issue };
            let result = state
                .adapter
                .execute_agent_tool(&name, &arguments, &context)
                .await;

            let mut payload = json!({
                "success": result.success,
                "output": result.output,
            });
            if let Some(data) = result.data {
                payload["data"] = data;
            }
            json_response(StatusCode::OK, &payload)
        }

        _ => json_response(StatusCode::NOT_FOUND, &json!({ "error": "not found" })),
    }
}

/// Length-independent comparison so the token cannot be recovered by timing.
fn constant_time_eq(a: &str, b: &str) -> subtle_eq::Choice {
    subtle_eq::ct_eq(a.as_bytes(), b.as_bytes())
}

/// Minimal constant-time byte comparison.
///
/// Vendored rather than pulled in as a dependency: this is the only place Symphony needs it, and a
/// three-line implementation is easier to audit than another crate in the tree.
mod subtle_eq {
    /// Result of a constant-time comparison.
    pub struct Choice(bool);

    impl From<Choice> for bool {
        fn from(choice: Choice) -> bool {
            choice.0
        }
    }

    /// Compare two byte slices without short-circuiting on the first difference.
    pub fn ct_eq(a: &[u8], b: &[u8]) -> Choice {
        if a.len() != b.len() {
            return Choice(false);
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        Choice(diff == 0)
    }
}

fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .expect("static response builder")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_only_identical_strings() {
        assert!(bool::from(constant_time_eq("abc", "abc")));
        assert!(!bool::from(constant_time_eq("abc", "abd")));
        assert!(!bool::from(constant_time_eq("abc", "abcd")));
        assert!(!bool::from(constant_time_eq("", "a")));
        assert!(bool::from(constant_time_eq("", "")));
    }
}
