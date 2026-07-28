// Symphony operator console.
//
// Renders the board from /api/v1/state and drives the control endpoints. Every value that came
// from a tracker is written with textContent, never innerHTML, so a hostile issue title is inert.

'use strict';

const POLL_MS = 1500;
const api = (path, options) => fetch('/api/v1' + path, options);

const state = {
  snapshot: window.__SYMPHONY__ || null,
  selected: null,
  paused: false,
  detail: null,
  filter: '',
};

// --- helpers -----------------------------------------------------------------------------------

const el = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
};

const columnsOf = (board) => {
  const seen = new Set();
  const out = [];
  const push = (name, kind) => {
    const key = name.toLowerCase();
    if (seen.has(key)) return;
    seen.add(key);
    out.push({ name, kind });
  };
  (board.active_states || []).forEach((s) => push(s, 'active'));
  (board.other_states || []).forEach((s) => push(s, 'other'));
  (board.terminal_states || []).forEach((s) => push(s, 'terminal'));
  return out;
};

const cardsIn = (board, column) =>
  (board.cards || []).filter((c) => (c.state || '').toLowerCase() === column.toLowerCase());

const matchesFilter = (card) => {
  if (!state.filter) return true;
  const q = state.filter.toLowerCase();
  return (
    (card.issue_identifier || '').toLowerCase().includes(q) ||
    (card.title || '').toLowerCase().includes(q) ||
    (card.labels || []).some((l) => l.toLowerCase().includes(q))
  );
};

const allCards = () => (state.snapshot ? state.snapshot.board.cards || [] : []);
const cardFor = (id) => allCards().find((c) => c.issue_identifier === id) || null;

const compact = (n) => {
  if (n === null || n === undefined) return '-';
  if (n < 1000) return String(n);
  if (n < 1000000) return (n / 1000).toFixed(n < 10000 ? 1 : 0) + 'k';
  return (n / 1000000).toFixed(1) + 'M';
};

const duration = (seconds) => {
  if (!seconds && seconds !== 0) return '-';
  const s = Math.floor(seconds);
  if (s < 60) return s + 's';
  if (s < 3600) return Math.floor(s / 60) + 'm ' + (s % 60) + 's';
  return Math.floor(s / 3600) + 'h ' + Math.floor((s % 3600) / 60) + 'm';
};

// --- toasts ------------------------------------------------------------------------------------

let toastTimer = null;
function toast(message, kind) {
  const host = document.getElementById('toasts');
  const node = el('div', 'toast ' + (kind || 'ok'), message);
  host.appendChild(node);
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    while (host.firstChild) host.removeChild(host.firstChild);
  }, 4000);
}

// --- control actions ---------------------------------------------------------------------------

async function act(identifier, action, body) {
  try {
    const response = await api('/' + encodeURIComponent(identifier) + '/' + action, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body || {}),
    });
    const payload = await response.json();
    if (!response.ok) {
      toast(payload.error ? payload.error.message : 'request failed', 'err');
      return false;
    }
    toast(payload.issue_identifier + ': ' + payload.detail, payload.changed ? 'ok' : 'muted');
    await refresh();
    return true;
  } catch (e) {
    toast(String(e), 'err');
    return false;
  }
}

const move = (identifier, stateName) => act(identifier, 'state', { state_name: stateName });

async function removeIssue(identifier) {
  // The one irreversible action here, so it asks first even though the console has no auth.
  if (!window.confirm('Remove ' + identifier + ' from the tracker? This cannot be undone.')) return;
  await act(identifier, 'remove');
}

// --- rendering ---------------------------------------------------------------------------------

function renderHeader(snapshot) {
  const counts = snapshot.counts;
  const totals = snapshot.codex_totals;
  const stats = document.getElementById('stats');
  while (stats.firstChild) stats.removeChild(stats.firstChild);

  const stat = (label, value, tone) => {
    const box = el('div', 'stat' + (tone ? ' ' + tone : ''));
    box.appendChild(el('span', 'stat-value', value));
    box.appendChild(el('span', 'stat-label', label));
    stats.appendChild(box);
  };
  stat('running', counts.running, counts.running ? 'live' : '');
  stat('retrying', counts.retrying, counts.retrying ? 'warn' : '');
  stat('suspended', counts.suspended, counts.suspended ? 'bad' : '');
  stat('tokens', compact(totals.total_tokens));
  if (totals.cost_usd !== undefined && totals.cost_usd !== null) {
    stat('cost', '$' + totals.cost_usd.toFixed(2));
  }
  stat('runtime', duration(totals.seconds_running));

  const banner = document.getElementById('banner');
  while (banner.firstChild) banner.removeChild(banner.firstChild);
  if (snapshot.validation_error) {
    banner.className = 'banner err';
    banner.appendChild(el('strong', null, 'Dispatch blocked. '));
    banner.appendChild(document.createTextNode(snapshot.validation_error));
  } else {
    banner.className = 'banner hidden';
  }
}

function cardNode(card, columns) {
  const node = el('article', 'card status-' + card.status);
  node.draggable = true;
  node.dataset.id = card.issue_identifier;
  if (state.selected === card.issue_identifier) node.classList.add('selected');

  const head = el('div', 'card-head');
  const key = el('span', 'key', card.issue_identifier);
  head.appendChild(key);
  const dot = el('span', 'dot ' + card.status);
  dot.title = card.status;
  head.appendChild(dot);
  node.appendChild(head);

  node.appendChild(el('div', 'title', card.title));

  if (card.status === 'running') {
    const live = el('div', 'live');
    live.appendChild(el('span', 'pill', 'turn ' + (card.turn_count || 0)));
    if (card.tokens) live.appendChild(el('span', 'pill', compact(card.tokens.total_tokens) + ' tok'));
    node.appendChild(live);
    if (card.last_message) node.appendChild(el('div', 'msg', card.last_message));
  } else if (card.ineligible_reason) {
    node.appendChild(el('div', 'reason', card.ineligible_reason));
  }

  if (card.labels && card.labels.length) {
    const labels = el('div', 'labels');
    card.labels.forEach((l) => labels.appendChild(el('span', 'label', l)));
    node.appendChild(labels);
  }

  const actions = el('div', 'actions');
  const button = (label, title, handler, tone) => {
    const b = el('button', tone || null, label);
    b.title = title;
    b.addEventListener('click', (event) => {
      event.stopPropagation();
      handler();
    });
    actions.appendChild(b);
  };

  if (card.status === 'running') {
    button('stop', 'Stop the run, keep the workspace (s)', () => act(card.issue_identifier, 'stop'));
  } else {
    button('run', 'Dispatch now, ignoring the poll interval (d)', () =>
      act(card.issue_identifier, 'dispatch'));
  }
  if (card.status === 'retrying') {
    button('retry', 'Fire the queued retry now (r)', () => act(card.issue_identifier, 'retry'));
  }
  if (card.status === 'suspended') {
    button('unsuspend', 'Clear the continuation guard (u)', () =>
      act(card.issue_identifier, 'unsuspend'), 'warn');
  }
  button('ws', 'Remove the workspace directory (w)', () =>
    act(card.issue_identifier, 'workspace/remove'));
  if (state.snapshot.board.capabilities.remove_issue) {
    button('del', 'Remove the issue from the tracker (x)', () =>
      removeIssue(card.issue_identifier), 'danger');
  }
  node.appendChild(actions);

  node.addEventListener('click', () => select(card.issue_identifier));
  node.addEventListener('dragstart', (event) => {
    state.paused = true;
    event.dataTransfer.setData('text/plain', card.issue_identifier);
    event.dataTransfer.effectAllowed = 'move';
    node.classList.add('dragging');
  });
  node.addEventListener('dragend', () => {
    state.paused = false;
    node.classList.remove('dragging');
  });
  return node;
}

function renderBoard(snapshot) {
  const board = document.getElementById('board');
  while (board.firstChild) board.removeChild(board.firstChild);
  const columns = columnsOf(snapshot.board);
  const canMove = snapshot.board.capabilities.set_state;

  columns.forEach((column, index) => {
    const wrap = el('section', 'column kind-' + column.kind);
    wrap.dataset.state = column.name;

    const head = el('header', 'column-head');
    head.appendChild(el('span', 'column-name', column.name));
    const cards = cardsIn(snapshot.board, column.name).filter(matchesFilter);
    head.appendChild(el('span', 'column-count', cards.length));
    if (index < 9) head.appendChild(el('span', 'column-key', index + 1));
    wrap.appendChild(head);

    const list = el('div', 'column-body');
    cards.forEach((card) => list.appendChild(cardNode(card, columns)));
    if (!cards.length) list.appendChild(el('div', 'empty', 'empty'));
    wrap.appendChild(list);

    if (canMove) {
      wrap.addEventListener('dragover', (event) => {
        event.preventDefault();
        wrap.classList.add('drop');
      });
      wrap.addEventListener('dragleave', () => wrap.classList.remove('drop'));
      wrap.addEventListener('drop', async (event) => {
        event.preventDefault();
        wrap.classList.remove('drop');
        state.paused = false;
        const id = event.dataTransfer.getData('text/plain');
        if (id) await move(id, column.name);
      });
    }
    board.appendChild(wrap);
  });
}

function renderDetail() {
  const panel = document.getElementById('detail');
  while (panel.firstChild) panel.removeChild(panel.firstChild);
  const card = state.selected ? cardFor(state.selected) : null;
  if (!card) {
    panel.appendChild(el('p', 'hint', 'Select a card to inspect it. Press ? for shortcuts.'));
    return;
  }

  panel.appendChild(el('h2', null, card.issue_identifier));
  panel.appendChild(el('p', 'detail-title', card.title));

  const facts = el('dl', 'facts');
  const fact = (k, v) => {
    if (v === null || v === undefined || v === '') return;
    facts.appendChild(el('dt', null, k));
    facts.appendChild(el('dd', null, v));
  };
  fact('state', card.state);
  fact('status', card.status);
  fact('dispatches', card.restart_count);
  if (card.session_id) fact('session', card.session_id);
  if (card.blocked_by && card.blocked_by.length) fact('blocked by', card.blocked_by.join(', '));
  if (card.ineligible_reason) fact('waiting', card.ineligible_reason);
  if (card.last_error) fact('last error', card.last_error);
  panel.appendChild(facts);

  if (card.issue_url && /^https?:\/\//i.test(card.issue_url)) {
    const a = el('a', 'ext', 'open in tracker');
    a.href = card.issue_url;
    a.target = '_blank';
    a.rel = 'noreferrer noopener';
    panel.appendChild(a);
  }

  const events = state.detail && state.detail.issue_identifier === card.issue_identifier
    ? state.detail.recent_events || []
    : [];
  if (events.length) {
    panel.appendChild(el('h3', null, 'recent events'));
    const feed = el('div', 'feed');
    events.slice().reverse().forEach((event) => {
      const row = el('div', 'event');
      row.appendChild(el('span', 'event-kind', event.event));
      row.appendChild(el('span', 'event-msg', event.message));
      feed.appendChild(row);
    });
    panel.appendChild(feed);
  }
}

function render() {
  if (!state.snapshot) return;
  renderHeader(state.snapshot);
  renderBoard(state.snapshot);
  renderDetail();
}

// --- data --------------------------------------------------------------------------------------

async function refresh() {
  if (state.paused) return;
  try {
    const response = await api('/state');
    if (!response.ok) return;
    state.snapshot = await response.json();
    document.body.classList.remove('offline');
    render();
  } catch (e) {
    document.body.classList.add('offline');
  }
}

async function select(identifier) {
  state.selected = identifier;
  render();
  try {
    const response = await api('/' + encodeURIComponent(identifier));
    state.detail = response.ok ? await response.json() : null;
  } catch (e) {
    state.detail = null;
  }
  renderDetail();
}

// --- workflow editor ---------------------------------------------------------------------------

async function openEditor() {
  const overlay = document.getElementById('editor');
  const area = document.getElementById('editor-text');
  const status = document.getElementById('editor-status');
  status.textContent = 'loading...';
  overlay.classList.remove('hidden');
  state.paused = true;
  try {
    const response = await api('/workflow');
    const payload = await response.json();
    area.value = payload.source;
    status.textContent = payload.path;
    area.focus();
  } catch (e) {
    status.textContent = String(e);
  }
}

function closeEditor() {
  document.getElementById('editor').classList.add('hidden');
  state.paused = false;
  refresh();
}

async function saveWorkflow() {
  const area = document.getElementById('editor-text');
  const status = document.getElementById('editor-status');
  status.textContent = 'saving...';
  try {
    const response = await api('/workflow', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ source: area.value }),
    });
    const payload = await response.json();
    if (!response.ok) {
      status.textContent = payload.error ? payload.error.message : 'save failed';
      status.className = 'err';
      return;
    }
    status.textContent = 'saved — reloading configuration';
    status.className = '';
    toast('workflow saved', 'ok');
    window.setTimeout(closeEditor, 600);
  } catch (e) {
    status.textContent = String(e);
    status.className = 'err';
  }
}

// --- command palette ---------------------------------------------------------------------------

function paletteCommands() {
  const commands = [];
  const board = state.snapshot ? state.snapshot.board : { cards: [], capabilities: {} };
  const columns = columnsOf(board);

  (board.cards || []).forEach((card) => {
    const id = card.issue_identifier;
    commands.push({ label: 'select ' + id, hint: card.title, run: () => select(id) });
    if (card.status === 'running') {
      commands.push({ label: 'stop ' + id, hint: 'stop the run', run: () => act(id, 'stop') });
    } else {
      commands.push({ label: 'run ' + id, hint: 'dispatch now', run: () => act(id, 'dispatch') });
    }
    columns.forEach((column) => {
      if (column.name.toLowerCase() === (card.state || '').toLowerCase()) return;
      commands.push({
        label: 'move ' + id + ' → ' + column.name,
        hint: column.kind,
        run: () => move(id, column.name),
      });
    });
  });

  commands.push({ label: 'edit WORKFLOW.md', hint: 'open the editor', run: openEditor });
  commands.push({
    label: 'refresh now',
    hint: 'queue a poll + reconcile cycle',
    run: async () => {
      await api('/refresh', { method: 'POST' });
      toast('refresh queued', 'ok');
      refresh();
    },
  });
  return commands;
}

let paletteItems = [];
let paletteIndex = 0;

function openPalette() {
  const overlay = document.getElementById('palette');
  overlay.classList.remove('hidden');
  const input = document.getElementById('palette-input');
  input.value = '';
  updatePalette('');
  input.focus();
}

function closePalette() {
  document.getElementById('palette').classList.add('hidden');
}

function updatePalette(query) {
  const q = query.toLowerCase().trim();
  paletteItems = paletteCommands()
    .filter((c) => !q || c.label.toLowerCase().includes(q) || (c.hint || '').toLowerCase().includes(q))
    .slice(0, 40);
  paletteIndex = 0;
  drawPalette();
}

function drawPalette() {
  const list = document.getElementById('palette-list');
  while (list.firstChild) list.removeChild(list.firstChild);
  paletteItems.forEach((command, index) => {
    const row = el('div', 'palette-item' + (index === paletteIndex ? ' active' : ''));
    row.appendChild(el('span', 'palette-label', command.label));
    if (command.hint) row.appendChild(el('span', 'palette-hint', command.hint));
    row.addEventListener('click', () => {
      closePalette();
      command.run();
    });
    list.appendChild(row);
  });
  if (!paletteItems.length) list.appendChild(el('div', 'palette-item muted', 'no matches'));
}

// --- keyboard ----------------------------------------------------------------------------------

function visibleCards() {
  const board = state.snapshot ? state.snapshot.board : null;
  if (!board) return [];
  return columnsOf(board).flatMap((column) => cardsIn(board, column.name).filter(matchesFilter));
}

function moveSelection(delta) {
  const cards = visibleCards();
  if (!cards.length) return;
  const current = cards.findIndex((c) => c.issue_identifier === state.selected);
  const next = current < 0 ? 0 : Math.min(cards.length - 1, Math.max(0, current + delta));
  select(cards[next].issue_identifier);
}

document.addEventListener('keydown', (event) => {
  const inField = /^(INPUT|TEXTAREA)$/.test(event.target.tagName);
  const palette = !document.getElementById('palette').classList.contains('hidden');
  const editor = !document.getElementById('editor').classList.contains('hidden');

  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    palette ? closePalette() : openPalette();
    return;
  }
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 's' && editor) {
    event.preventDefault();
    saveWorkflow();
    return;
  }
  if (event.key === 'Escape') {
    if (palette) closePalette();
    else if (editor) closeEditor();
    else if (inField) event.target.blur();
    return;
  }

  if (palette) {
    if (event.key === 'ArrowDown') {
      event.preventDefault();
      paletteIndex = Math.min(paletteItems.length - 1, paletteIndex + 1);
      drawPalette();
    } else if (event.key === 'ArrowUp') {
      event.preventDefault();
      paletteIndex = Math.max(0, paletteIndex - 1);
      drawPalette();
    } else if (event.key === 'Enter') {
      event.preventDefault();
      const command = paletteItems[paletteIndex];
      if (command) {
        closePalette();
        command.run();
      }
    }
    return;
  }

  if (inField || editor) return;

  const card = state.selected ? cardFor(state.selected) : null;
  switch (event.key) {
    case 'j':
      event.preventDefault();
      moveSelection(1);
      break;
    case 'k':
      event.preventDefault();
      moveSelection(-1);
      break;
    case '/':
      event.preventDefault();
      document.getElementById('filter').focus();
      break;
    case 'e':
      event.preventDefault();
      openEditor();
      break;
    case '?':
      event.preventDefault();
      document.getElementById('help').classList.toggle('hidden');
      break;
    case 's':
      if (card) act(card.issue_identifier, 'stop');
      break;
    case 'd':
      if (card) act(card.issue_identifier, 'dispatch');
      break;
    case 'r':
      if (card) act(card.issue_identifier, 'retry');
      break;
    case 'u':
      if (card) act(card.issue_identifier, 'unsuspend');
      break;
    case 'w':
      if (card) act(card.issue_identifier, 'workspace/remove');
      break;
    case 'x':
      if (card) removeIssue(card.issue_identifier);
      break;
    default:
      if (/^[1-9]$/.test(event.key) && card && state.snapshot) {
        const columns = columnsOf(state.snapshot.board);
        const column = columns[Number(event.key) - 1];
        if (column) move(card.issue_identifier, column.name);
      }
  }
});

// --- wiring ------------------------------------------------------------------------------------

document.addEventListener('DOMContentLoaded', () => {
  document.getElementById('filter').addEventListener('input', (event) => {
    state.filter = event.target.value;
    render();
  });
  document.getElementById('palette-input').addEventListener('input', (event) =>
    updatePalette(event.target.value));
  document.getElementById('editor-save').addEventListener('click', saveWorkflow);
  document.getElementById('editor-close').addEventListener('click', closeEditor);
  document.getElementById('open-editor').addEventListener('click', openEditor);
  document.getElementById('open-palette').addEventListener('click', openPalette);
  document.getElementById('help-close').addEventListener('click', () =>
    document.getElementById('help').classList.add('hidden'));

  render();
  window.setInterval(refresh, POLL_MS);
  refresh();
});
