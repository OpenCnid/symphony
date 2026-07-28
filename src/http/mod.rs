//! OPTIONAL HTTP server extension (SPEC.md section 13.7).
//!
//! Provides an operator dashboard at `/` and a JSON REST API under `/api/v1/*`. Both are strictly
//! observability/control surfaces: the orchestrator never depends on them for correctness, and a
//! failure here can never take scheduling down.

pub mod dashboard;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::orchestrator::{ControlAction, OrchestratorHandle, SnapshotError};

/// How long a request waits for the orchestrator to answer before reporting a timeout.
const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(2);

/// A running HTTP server.
pub struct HttpServer {
    /// The address actually bound. With `server.port: 0` this is the ephemeral port chosen.
    pub local_addr: SocketAddr,
    handle: JoinHandle<()>,
}

impl HttpServer {
    /// Stop accepting new connections.
    pub fn shutdown(&self) {
        self.handle.abort();
    }
}

/// Bind and serve the extension.
///
/// Binds loopback by default, as SPEC.md section 13.7 recommends; a dashboard that exposes
/// workspace paths and agent output should not be reachable off-host by accident.
pub async fn serve(port: u16, orchestrator: OrchestratorHandle) -> std::io::Result<HttpServer> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        loop {
            let (stream, _peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!(outcome = "failed", reason = %e, "http accept failed");
                    continue;
                }
            };

            let orchestrator = orchestrator.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let orchestrator = orchestrator.clone();
                    async move { Ok::<_, std::convert::Infallible>(route(request, orchestrator).await) }
                });
                if let Err(e) = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    tracing::debug!(reason = %e, "http connection ended");
                }
            });
        }
    });

    tracing::info!(
        address = %local_addr,
        outcome = "completed",
        "http server listening"
    );

    Ok(HttpServer { local_addr, handle })
}

/// Route one request.
async fn route(
    request: Request<Incoming>,
    orchestrator: OrchestratorHandle,
) -> Response<Full<Bytes>> {
    let method = request.method().clone();
    let path = request.uri().path().trim_end_matches('/').to_string();
    let path = if path.is_empty() {
        "/".to_string()
    } else {
        path
    };

    match path.as_str() {
        "/" => match method {
            Method::GET | Method::HEAD => match orchestrator.snapshot(SNAPSHOT_DEADLINE).await {
                Ok(snapshot) => html(StatusCode::OK, dashboard::render(&snapshot)),
                Err(e) => snapshot_error(e),
            },
            _ => method_not_allowed("GET"),
        },

        "/api/v1/state" => match method {
            Method::GET | Method::HEAD => match orchestrator.snapshot(SNAPSHOT_DEADLINE).await {
                Ok(snapshot) => json(StatusCode::OK, &snapshot),
                Err(e) => snapshot_error(e),
            },
            _ => method_not_allowed("GET"),
        },

        "/api/v1/refresh" => match method {
            Method::POST => match orchestrator.refresh(SNAPSHOT_DEADLINE).await {
                Ok(ack) => json(StatusCode::ACCEPTED, &ack),
                Err(e) => snapshot_error(e),
            },
            _ => method_not_allowed("POST"),
        },

        "/api/v1/workflow" => match method {
            Method::GET | Method::HEAD => {
                match std::fs::read_to_string(orchestrator.workflow_path()) {
                    Ok(source) => json(
                        StatusCode::OK,
                        &serde_json::json!({
                            "path": orchestrator.workflow_path().display().to_string(),
                            "source": source,
                        }),
                    ),
                    Err(e) => error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "workflow_unreadable",
                        e.to_string(),
                    ),
                }
            }
            Method::PUT => write_workflow(request, orchestrator).await,
            _ => method_not_allowed("GET, PUT"),
        },

        other => match other.strip_prefix("/api/v1/") {
            Some(rest) if !rest.is_empty() => {
                let mut segments = rest.splitn(2, '/');
                let identifier = percent_decode(segments.next().unwrap_or_default());
                match (segments.next(), method.clone()) {
                    // Per-issue detail.
                    (None, Method::GET) | (None, Method::HEAD) => {
                        match orchestrator
                            .issue_detail(&identifier, SNAPSHOT_DEADLINE)
                            .await
                        {
                            Ok(Some(detail)) => json(StatusCode::OK, &detail),
                            Ok(None) => error(
                                StatusCode::NOT_FOUND,
                                "issue_not_found",
                                format!("`{identifier}` is not known to the current runtime state"),
                            ),
                            Err(e) => snapshot_error(e),
                        }
                    }
                    (None, _) => method_not_allowed("GET"),

                    (Some(action), Method::POST) => {
                        control(request, orchestrator, &identifier, action).await
                    }
                    (Some(_), _) => method_not_allowed("POST"),
                }
            }
            _ => error(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("no route for {other}"),
            ),
        },
    }
}

/// Maximum request body accepted on a control or workflow write.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Perform an operator control action (extension).
async fn control(
    request: Request<Incoming>,
    orchestrator: OrchestratorHandle,
    identifier: &str,
    action_name: &str,
) -> Response<Full<Bytes>> {
    let body = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return *response,
    };

    let action = match action_name {
        "state" => {
            let parsed: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(value) => value,
                Err(e) => {
                    return error(StatusCode::BAD_REQUEST, "invalid_body", e.to_string());
                }
            };
            match parsed.get("state_name").and_then(|v| v.as_str()) {
                Some(state_name) => ControlAction::SetState {
                    state_name: state_name.to_string(),
                },
                None => {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "invalid_body",
                        "`state_name` is required and must be a string",
                    )
                }
            }
        }
        "stop" => ControlAction::Stop,
        "dispatch" => ControlAction::Dispatch,
        "retry" => ControlAction::RetryNow,
        "unsuspend" => ControlAction::Unsuspend,
        "workspace/remove" | "workspace" => ControlAction::RemoveWorkspace,
        "remove" => ControlAction::RemoveIssue,
        other => {
            return error(
                StatusCode::NOT_FOUND,
                "unknown_action",
                format!("`{other}` is not a control action"),
            )
        }
    };

    match orchestrator
        .control(action, identifier, SNAPSHOT_DEADLINE)
        .await
    {
        Ok(Ok(outcome)) => json(StatusCode::OK, &outcome),
        Ok(Err(e)) => {
            let status = match e.category() {
                "issue_not_found" => StatusCode::NOT_FOUND,
                "unsupported_operation" => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            error(status, e.category(), e.message())
        }
        Err(e) => snapshot_error(e),
    }
}

/// Replace `WORKFLOW.md` from the console editor (extension).
///
/// The write goes to disk and nothing else: Symphony already watches the file, so the existing
/// reload path validates it and keeps the last known good configuration if it does not parse. That
/// means a bad edit degrades exactly like a bad edit made in an editor, and the resulting error is
/// reported through `validation_error` in the snapshot.
async fn write_workflow(
    request: Request<Incoming>,
    orchestrator: OrchestratorHandle,
) -> Response<Full<Bytes>> {
    let body = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(e) => return error(StatusCode::BAD_REQUEST, "invalid_body", e.to_string()),
    };
    let Some(source) = parsed.get("source").and_then(|v| v.as_str()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "`source` is required and must be a string",
        );
    };

    // Reject a workflow that cannot be parsed *before* overwriting the file. The watcher would
    // survive it, but silently replacing a working workflow with a broken one from a text box is a
    // worse experience than refusing the save.
    if let Err(e) = crate::workflow::parse(source) {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            e.category(),
            e.to_string(),
        );
    }

    let path = orchestrator.workflow_path().to_path_buf();
    if let Err(e) = std::fs::write(&path, source) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "workflow_write_failed",
            e.to_string(),
        );
    }
    orchestrator.notify_workflow_changed();

    tracing::info!(
        workflow = %path.display(),
        bytes = source.len(),
        outcome = "completed",
        "workflow replaced from the console"
    );
    json(
        StatusCode::OK,
        &serde_json::json!({ "saved": true, "path": path.display().to_string() }),
    )
}

/// Read a bounded request body.
async fn read_body(request: Request<Incoming>) -> Result<Bytes, Box<Response<Full<Bytes>>>> {
    use http_body_util::BodyExt;

    let collected = request.into_body().collect().await.map_err(|e| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            "unreadable_body",
            e.to_string(),
        ))
    })?;
    let bytes = collected.to_bytes();
    if bytes.len() > MAX_BODY_BYTES {
        return Err(Box::new(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            format!("request bodies are limited to {MAX_BODY_BYTES} bytes"),
        )));
    }
    // An empty body is valid for actions that take no arguments.
    Ok(if bytes.is_empty() {
        Bytes::from_static(b"{}")
    } else {
        bytes
    })
}

/// Map an orchestrator snapshot failure onto the RECOMMENDED error modes.
fn snapshot_error(e: SnapshotError) -> Response<Full<Bytes>> {
    let status = match e {
        SnapshotError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        SnapshotError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    };
    error(
        status,
        e.as_str(),
        match e {
            SnapshotError::Timeout => "the orchestrator did not respond in time",
            SnapshotError::Unavailable => "the orchestrator is not running",
        },
    )
}

fn json<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    match serde_json::to_vec(body) {
        Ok(bytes) => Response::builder()
            .status(status)
            .header("content-type", "application/json; charset=utf-8")
            .header("cache-control", "no-store")
            .body(Full::new(Bytes::from(bytes)))
            .expect("static response builder"),
        Err(e) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "serialization_failed",
            e.to_string(),
        ),
    }
}

fn html(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(body)))
        .expect("static response builder")
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response<Full<Bytes>> {
    let body = serde_json::json!({ "error": { "code": code, "message": message.into() } });
    Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .header("cache-control", "no-store")
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("static response builder")
}

fn method_not_allowed(allowed: &str) -> Response<Full<Bytes>> {
    let body = serde_json::json!({
        "error": { "code": "method_not_allowed", "message": format!("only {allowed} is supported on this route") }
    });
    Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header("content-type", "application/json; charset=utf-8")
        .header("allow", allowed)
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("static response builder")
}

/// Decode `%XX` escapes in a path segment so identifiers with reserved characters resolve.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding_handles_escapes_and_literals() {
        assert_eq!(percent_decode("MT-649"), "MT-649");
        assert_eq!(percent_decode("team%2FMT-1"), "team/MT-1");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
