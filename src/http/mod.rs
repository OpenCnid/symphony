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

use crate::orchestrator::{OrchestratorHandle, SnapshotError};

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

        other => match other.strip_prefix("/api/v1/") {
            Some(identifier) if !identifier.is_empty() && !identifier.contains('/') => match method
            {
                Method::GET | Method::HEAD => {
                    let identifier = percent_decode(identifier);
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
                _ => method_not_allowed("GET"),
            },
            _ => error(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("no route for {other}"),
            ),
        },
    }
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
