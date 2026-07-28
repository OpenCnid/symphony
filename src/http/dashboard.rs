//! Server-rendered operator console (SPEC.md section 13.7.1, extended).
//!
//! The page is fully self-contained: CSS and JS are compiled into the binary, so it works on an
//! air-gapped host with no CDN, no build step and no bundler. The shell is static; the board is
//! rendered client-side from `/api/v1/state` so the console and the JSON API can never disagree
//! about runtime state.
//!
//! Beyond reporting, the console drives the control endpoints: dragging a card between columns
//! moves the issue in the tracker, which is what starts and stops work.

use crate::orchestrator::state::Snapshot;

/// Stylesheet, inlined at build time.
const CSS: &str = include_str!("console.css");
/// Console script, inlined at build time.
const JS: &str = include_str!("console.js");

/// Render the console for a snapshot.
///
/// The snapshot is embedded so the first paint has real content instead of a loading flash; every
/// later frame comes from the API. Nothing tracker-controlled is interpolated into HTML — it
/// travels as JSON and the script writes it with `textContent`.
pub fn render(snapshot: &Snapshot) -> String {
    let initial = serde_json::to_string(snapshot).unwrap_or_else(|_| "null".to_string());

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Symphony</title>
<style>{css}</style>
</head>
<body>
<header class="top">
  <div class="brand">sym<span>phony</span></div>
  <div id="stats"></div>
  <div class="spacer"></div>
  <input id="filter" type="search" placeholder="filter  /" aria-label="Filter issues">
  <button id="open-palette" title="Command palette (Ctrl+K)">&#9889; commands</button>
  <button id="open-editor" title="Edit WORKFLOW.md (e)">workflow</button>
</header>
<div id="banner" class="banner hidden"></div>

<main>
  <div id="board"></div>
  <aside id="detail"></aside>
</main>

<noscript>
  <p style="padding:14px">The console needs JavaScript. The JSON API at
  <code>/api/v1/state</code> works without it.</p>
</noscript>

<div id="palette" class="overlay hidden">
  <div class="sheet">
    <input id="palette-input" type="text" placeholder="Type a command or an issue key..." autocomplete="off">
    <div id="palette-list"></div>
  </div>
</div>

<div id="editor" class="overlay hidden">
  <div class="sheet">
    <header>
      <h2>WORKFLOW.md</h2>
      <span id="editor-status"></span>
    </header>
    <textarea id="editor-text" spellcheck="false"></textarea>
    <footer>
      <button id="editor-save">save <kbd>Ctrl+S</kbd></button>
      <button id="editor-close">close</button>
      <span id="editor-status-hint" class="hint">Saved changes are validated, then hot-reloaded.</span>
    </footer>
  </div>
</div>

<div id="help" class="overlay hidden">
  <div class="sheet">
    <header><h2>Shortcuts</h2></header>
    <dl class="shortcuts">
      <dt><kbd>Ctrl</kbd>+<kbd>K</kbd></dt><dd>command palette</dd>
      <dt><kbd>j</kbd> / <kbd>k</kbd></dt><dd>select next / previous card</dd>
      <dt><kbd>1</kbd>&hellip;<kbd>9</kbd></dt><dd>move the selected issue to column N</dd>
      <dt><kbd>d</kbd></dt><dd>dispatch now</dd>
      <dt><kbd>s</kbd></dt><dd>stop the run</dd>
      <dt><kbd>r</kbd></dt><dd>fire a queued retry</dd>
      <dt><kbd>u</kbd></dt><dd>clear a suspension</dd>
      <dt><kbd>w</kbd></dt><dd>remove the workspace</dd>
      <dt><kbd>x</kbd></dt><dd>remove the issue</dd>
      <dt><kbd>e</kbd></dt><dd>edit WORKFLOW.md</dd>
      <dt><kbd>/</kbd></dt><dd>filter</dd>
      <dt><kbd>Esc</kbd></dt><dd>close</dd>
    </dl>
    <footer><button id="help-close">close</button></footer>
  </div>
</div>

<div id="toasts"></div>

<script>window.__SYMPHONY__ = {initial};</script>
<script>{js}</script>
</body>
</html>
"##,
        css = CSS,
        js = JS,
        initial = escape_script_json(&initial),
    )
}

/// Make a JSON document safe to embed inside a `<script>` element.
///
/// The HTML parser ends a script at the literal bytes `</script`, wherever they appear — including
/// inside a JSON string. A tracker-controlled issue title containing that sequence would otherwise
/// break out of the script and inject markup, so the closing angle bracket is escaped. `\u003c` is
/// valid JSON and parses back to the original character.
fn escape_script_json(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestrator::state::{
        BoardCard, BoardView, CountsView, Snapshot, TokensView, TotalsView,
    };
    use chrono::Utc;

    fn snapshot_with(cards: Vec<BoardCard>) -> Snapshot {
        Snapshot {
            generated_at: Utc::now(),
            counts: CountsView {
                running: 0,
                retrying: 0,
                suspended: 0,
            },
            board: BoardView {
                active_states: vec!["Todo".into()],
                terminal_states: vec!["Done".into()],
                other_states: vec![],
                cards,
                capabilities: Default::default(),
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

    fn card(identifier: &str, title: &str) -> BoardCard {
        BoardCard {
            issue_id: "id".into(),
            issue_identifier: identifier.into(),
            title: title.into(),
            issue_url: None,
            state: "Todo".into(),
            status: "idle",
            dispatchable: true,
            blocked_by: vec![],
            labels: vec![],
            priority: None,
            session_id: None,
            turn_count: None,
            last_message: None,
            tokens: None::<TokensView>,
            restart_count: 0,
            last_error: None,
            ineligible_reason: None,
        }
    }

    #[test]
    fn renders_a_complete_document_with_its_assets_inlined() {
        let html = render(&snapshot_with(vec![]));
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.trim_end().ends_with("</html>"));
        // Self-contained: no network fetch can be required to render.
        assert!(!html.contains("src=\"http"));
        assert!(!html.contains("href=\"http"));
        assert!(html.contains("--accent"), "stylesheet was not inlined");
        assert!(html.contains("__SYMPHONY__"), "state was not embedded");
        assert!(html.contains("id=\"board\""));
        assert!(html.contains("id=\"palette\""));
    }

    #[test]
    fn a_hostile_title_cannot_break_out_of_the_embedded_state() {
        // Tracker content is untrusted (SPEC.md section 15). The HTML parser ends a script at the
        // literal bytes `</script`, even inside a JSON string, so this is a real injection vector.
        let hostile = "</script><img src=x onerror=alert(1)>";
        let html = render(&snapshot_with(vec![card("MT-1", hostile)]));

        // The payload's *text* surviving is fine — it is inert inside a JS string literal. What
        // must not survive is its punctuation, because that is what would close the script and
        // open a tag.
        assert!(!html.contains("</script><img"));
        assert!(!html.contains("<img"));
        assert!(html.contains("\\u003c/script\\u003e"));
    }

    #[test]
    fn the_embedded_state_round_trips_back_to_the_snapshot() {
        // Escaping must stay reversible: the console parses this back on first paint.
        let html = render(&snapshot_with(vec![card("MT-1", "a <b> & c")]));
        let start = html.find("window.__SYMPHONY__ = ").unwrap() + "window.__SYMPHONY__ = ".len();
        let end = html[start..].find(";</script>").unwrap() + start;

        let parsed: serde_json::Value = serde_json::from_str(&html[start..end]).unwrap();
        assert_eq!(parsed["board"]["cards"][0]["title"], "a <b> & c");
    }

    #[test]
    fn a_validation_error_is_not_interpolated_into_markup() {
        let mut snapshot = snapshot_with(vec![]);
        snapshot.validation_error = Some("<script>bad()</script>".into());
        let html = render(&snapshot);
        assert!(!html.contains("<script>bad()"));
    }
}
