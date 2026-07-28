//! Server-rendered operator dashboard (SPEC.md section 13.7.1).
//!
//! The page is fully self-contained: no external stylesheets, fonts or scripts, so it works on an
//! air-gapped host. It renders the current snapshot server-side and then refreshes itself from
//! `/api/v1/state` rather than duplicating state logic.

use crate::orchestrator::state::Snapshot;

/// Render the dashboard for a snapshot.
pub fn render(snapshot: &Snapshot) -> String {
    let running_rows = if snapshot.running.is_empty() {
        r#"<tr class="empty"><td colspan="7">No running sessions</td></tr>"#.to_string()
    } else {
        snapshot
            .running
            .iter()
            .map(|row| {
                format!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"num\">{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"msg\">{}</td></tr>",
                    link(&row.issue_identifier, row.issue_url.as_deref()),
                    escape(&row.state),
                    escape(row.session_id.as_deref().unwrap_or("-")),
                    row.turn_count,
                    escape(row.last_event.as_deref().unwrap_or("-")),
                    row.tokens.total_tokens,
                    escape(&row.last_message),
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let retry_rows = if snapshot.retrying.is_empty() {
        r#"<tr class="empty"><td colspan="4">No queued retries</td></tr>"#.to_string()
    } else {
        snapshot
            .retrying
            .iter()
            .map(|row| {
                format!(
                    "<tr><td>{}</td><td class=\"num\">{}</td><td>{}</td><td class=\"msg\">{}</td></tr>",
                    link(&row.issue_identifier, row.issue_url.as_deref()),
                    row.attempt,
                    row.due_at.to_rfc3339(),
                    escape(row.error.as_deref().unwrap_or("-")),
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let health = match &snapshot.validation_error {
        Some(error) => format!(
            r#"<div class="banner error"><strong>Dispatch blocked.</strong> {}</div>"#,
            escape(error)
        ),
        None => r#"<div class="banner ok">Configuration valid &mdash; dispatch active.</div>"#
            .to_string(),
    };

    let rate_limits = match &snapshot.rate_limits {
        Some(value) => {
            escape(&serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()))
        }
        None => "none reported".to_string(),
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Symphony</title>
<style>
  :root {{
    color-scheme: light dark;
    --bg: #f6f7f9; --fg: #16181d; --muted: #5c6370; --card: #ffffff;
    --line: #dcdfe5; --ok: #1f7a4d; --err: #b3261e; --accent: #2b5bd7;
  }}
  @media (prefers-color-scheme: dark) {{
    :root {{
      --bg: #12141a; --fg: #e6e8ee; --muted: #99a0ae; --card: #1a1d25;
      --line: #2b2f3a; --ok: #56d19a; --err: #ff6b61; --accent: #7aa2ff;
    }}
  }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; padding: 1.5rem; background: var(--bg); color: var(--fg);
         font: 14px/1.5 ui-monospace, "SF Mono", Menlo, Consolas, monospace; }}
  h1 {{ font-size: 1.25rem; margin: 0 0 .25rem; }}
  h2 {{ font-size: .95rem; margin: 1.75rem 0 .5rem; text-transform: uppercase;
        letter-spacing: .08em; color: var(--muted); }}
  .sub {{ color: var(--muted); margin: 0 0 1rem; }}
  .banner {{ padding: .6rem .8rem; border-radius: 6px; margin-bottom: 1rem; border: 1px solid var(--line); }}
  .banner.ok {{ color: var(--ok); }}
  .banner.error {{ color: var(--err); border-color: var(--err); }}
  .cards {{ display: grid; gap: .75rem; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); }}
  .card {{ background: var(--card); border: 1px solid var(--line); border-radius: 8px; padding: .8rem; }}
  .card .k {{ color: var(--muted); font-size: .78rem; text-transform: uppercase; letter-spacing: .06em; }}
  .card .v {{ font-size: 1.5rem; margin-top: .2rem; }}
  .scroll {{ overflow-x: auto; background: var(--card); border: 1px solid var(--line); border-radius: 8px; }}
  table {{ border-collapse: collapse; width: 100%; min-width: 720px; }}
  th, td {{ text-align: left; padding: .5rem .7rem; border-bottom: 1px solid var(--line); vertical-align: top; }}
  th {{ color: var(--muted); font-weight: 600; font-size: .78rem; text-transform: uppercase; letter-spacing: .06em; }}
  tr:last-child td {{ border-bottom: none; }}
  td.num {{ text-align: right; font-variant-numeric: tabular-nums; }}
  td.msg {{ color: var(--muted); max-width: 40ch; }}
  tr.empty td {{ color: var(--muted); text-align: center; }}
  a {{ color: var(--accent); }}
  pre {{ background: var(--card); border: 1px solid var(--line); border-radius: 8px;
         padding: .8rem; overflow-x: auto; margin: 0; }}
  footer {{ margin-top: 2rem; color: var(--muted); font-size: .8rem; }}
</style>
</head>
<body>
  <h1>Symphony</h1>
  <p class="sub">generated {generated_at} &middot; poll {poll_interval_ms}ms &middot; max {max_concurrent} concurrent agents</p>
  {health}

  <div class="cards">
    <div class="card"><div class="k">Running</div><div class="v">{running_count}</div></div>
    <div class="card"><div class="k">Retrying</div><div class="v">{retry_count}</div></div>
    <div class="card"><div class="k">Total tokens</div><div class="v">{total_tokens}</div></div>
    <div class="card"><div class="k">Runtime</div><div class="v">{runtime}</div></div>
  </div>

  <h2>Running sessions</h2>
  <div class="scroll"><table>
    <thead><tr><th>Issue</th><th>State</th><th>Session</th><th class="num">Turns</th><th>Last event</th><th class="num">Tokens</th><th>Message</th></tr></thead>
    <tbody>{running_rows}</tbody>
  </table></div>

  <h2>Retry queue</h2>
  <div class="scroll"><table>
    <thead><tr><th>Issue</th><th class="num">Attempt</th><th>Due at</th><th>Error</th></tr></thead>
    <tbody>{retry_rows}</tbody>
  </table></div>

  <h2>Rate limits</h2>
  <pre>{rate_limits}</pre>

  <footer>Auto-refreshing every 5s from <code>/api/v1/state</code>. Symphony v{version}.</footer>

<script>
  // The dashboard consumes the same JSON API operators use, so there is one source of truth.
  setInterval(async () => {{
    try {{
      const res = await fetch('/api/v1/state', {{ headers: {{ accept: 'application/json' }} }});
      if (res.ok) location.reload();
    }} catch (e) {{ /* the orchestrator is busy or gone; try again next tick */ }}
  }}, 5000);
</script>
</body>
</html>
"##,
        generated_at = escape(&snapshot.generated_at.to_rfc3339()),
        poll_interval_ms = snapshot.poll_interval_ms,
        max_concurrent = snapshot.max_concurrent_agents,
        health = health,
        running_count = snapshot.counts.running,
        retry_count = snapshot.counts.retrying,
        total_tokens = snapshot.codex_totals.total_tokens,
        runtime = format_duration(snapshot.codex_totals.seconds_running),
        running_rows = running_rows,
        retry_rows = retry_rows,
        rate_limits = rate_limits,
        version = crate::CLIENT_VERSION,
    )
}

/// Render an issue identifier, linking to the tracker when a URL is known.
fn link(identifier: &str, url: Option<&str>) -> String {
    match url {
        // Only http(s) links are emitted so a hostile tracker payload cannot inject `javascript:`.
        Some(url) if url.starts_with("https://") || url.starts_with("http://") => format!(
            r#"<a href="{}" rel="noreferrer noopener">{}</a>"#,
            escape(url),
            escape(identifier)
        ),
        _ => escape(identifier),
    }
}

/// Escape text for HTML interpolation.
///
/// Issue titles, agent messages and tracker URLs are externally controlled, so everything the
/// dashboard renders goes through here.
fn escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render aggregate runtime seconds as `1h 02m 14s`.
fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::state::{CountsView, TotalsView};
    use chrono::Utc;

    fn empty_snapshot() -> Snapshot {
        Snapshot {
            generated_at: Utc::now(),
            counts: CountsView {
                running: 0,
                retrying: 0,
                suspended: 0,
            },
            running: vec![],
            retrying: vec![],
            suspended: vec![],
            codex_totals: TotalsView {
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
                seconds_running: 0.0,
                cost_usd: None,
            },
            rate_limits: None,
            validation_error: None,
            poll_interval_ms: 30_000,
            max_concurrent_agents: 10,
        }
    }

    #[test]
    fn renders_a_complete_document() {
        let html = render(&empty_snapshot());
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("No running sessions"));
        assert!(html.contains("No queued retries"));
        assert!(html.contains("Configuration valid"));
    }

    #[test]
    fn surfaces_validation_errors() {
        let mut snapshot = empty_snapshot();
        snapshot.validation_error = Some("missing_workflow_file: nope".into());
        let html = render(&snapshot);
        assert!(html.contains("Dispatch blocked"));
        assert!(html.contains("missing_workflow_file"));
    }

    #[test]
    fn escapes_externally_controlled_text() {
        assert_eq!(
            escape("<script>&\"x\"</script>"),
            "&lt;script&gt;&amp;&quot;x&quot;&lt;/script&gt;"
        );
    }

    #[test]
    fn only_http_urls_become_links() {
        assert!(link("A-1", Some("https://tracker.test/A-1")).contains("<a href="));
        assert_eq!(link("A-1", Some("javascript:alert(1)")), "A-1");
        assert_eq!(link("A-1", None), "A-1");
    }

    #[test]
    fn formats_runtime() {
        assert_eq!(format_duration(0.0), "0s");
        assert_eq!(format_duration(75.0), "1m 15s");
        assert_eq!(format_duration(3734.0), "1h 02m 14s");
    }
}
