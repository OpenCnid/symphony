//! Small shared helpers: cooperative cancellation, log truncation and JSON path lookups.

use serde_json::Value as Json;
use tokio::sync::watch;

/// Handle held by the orchestrator to stop a worker (SPEC.md sections 8.5 and 14.4).
#[derive(Debug)]
pub struct CancelHandle {
    tx: watch::Sender<bool>,
}

impl CancelHandle {
    /// Signal cancellation. Idempotent.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }
}

/// Cooperative cancellation signal observed by a worker.
#[derive(Debug, Clone)]
pub struct Cancel {
    rx: watch::Receiver<bool>,
    /// Keeps a detached sender alive so [`Cancel::cancelled`] cannot resolve spuriously when the
    /// signal has no orchestrator behind it.
    _keepalive: Option<std::sync::Arc<watch::Sender<bool>>>,
}

impl Cancel {
    /// True once the orchestrator has asked this worker to stop.
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolve as soon as cancellation is signalled; never resolves otherwise.
    pub async fn cancelled(&mut self) {
        if self.is_cancelled() {
            return;
        }
        // A dropped sender means the orchestrator is gone, which is also a stop signal.
        while self.rx.changed().await.is_ok() {
            if self.is_cancelled() {
                return;
            }
        }
    }
}

/// Create a linked cancellation pair.
///
/// Dropping the [`CancelHandle`] also releases any worker waiting in [`Cancel::cancelled`]: an
/// orchestrator that has gone away is treated as a stop signal.
pub fn cancel_pair() -> (CancelHandle, Cancel) {
    let (tx, rx) = watch::channel(false);
    (
        CancelHandle { tx },
        Cancel {
            rx,
            _keepalive: None,
        },
    )
}

/// Never-cancelled signal, useful in tests and one-shot tooling.
pub fn never_cancelled() -> Cancel {
    let (tx, rx) = watch::channel(false);
    Cancel {
        rx,
        _keepalive: Some(std::sync::Arc::new(tx)),
    }
}

/// Clamp a string for logging, appending an elision marker when it was shortened.
///
/// Used for hook output and agent payloads so a chatty run cannot flood the log sink
/// (SPEC.md sections 13.1 and 15.4).
pub fn truncate_for_log(input: &str, max_chars: usize) -> String {
    let cleaned = input.trim();
    if cleaned.chars().count() <= max_chars {
        return cleaned.to_string();
    }
    let kept: String = cleaned.chars().take(max_chars).collect();
    format!("{kept}... [truncated]")
}

/// Collapse whitespace so a value stays on one line inside a `key=value` log message.
pub fn single_line(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Follow a sequence of object keys through a JSON value.
pub fn json_path<'a>(value: &'a Json, path: &[&str]) -> Option<&'a Json> {
    let mut current = value;
    for key in path {
        current = current.as_object()?.get(*key)?;
    }
    Some(current)
}

/// Read a non-negative integer from a JSON value, tolerating float-encoded counts.
pub fn json_u64(value: Option<&Json>) -> Option<u64> {
    match value? {
        Json::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|i| u64::try_from(i).ok()))
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_pair_signals_once() {
        let (handle, mut cancel) = cancel_pair();
        assert!(!cancel.is_cancelled());
        handle.cancel();
        cancel.cancelled().await;
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn truncate_marks_elision() {
        assert_eq!(truncate_for_log("  hello  ", 20), "hello");
        assert_eq!(truncate_for_log("abcdefghij", 4), "abcd... [truncated]");
    }

    #[test]
    fn json_path_walks_objects() {
        let v = serde_json::json!({"a": {"b": {"c": 7}}});
        assert_eq!(json_u64(json_path(&v, &["a", "b", "c"])), Some(7));
        assert!(json_path(&v, &["a", "missing"]).is_none());
    }
}
