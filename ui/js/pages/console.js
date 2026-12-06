/** Page 3 — REST console with a persisted query history. */

import { h, mount, $, clear, activatable } from '../lib/dom.js';
import { bytes, num, dur, ago, dt, download } from '../lib/fmt.js';
import { state, client, activeClusters } from '../core/state.js';
import { REQUEST_PURPOSE } from '../core/es.js';
import { hideAddress } from '../core/evidence.js';
import { idb } from '../lib/idb.js';
import { MAX_TABS, initialState, addTab, closeTab, updateTab, activeTab, tabTitle, tabLabel, toStored, fromStored } from '../core/console-tabs.js';
import { savedQueries, loadSavedQueries, saveQuery, deleteSavedQuery, ownQuery, filterQueries } from '../core/saved-queries.js';
import { parseRequestText, recognisedLabel } from '../core/console-paste.js';
import { responseStatus, responseSize } from '../core/response-status.js';
import { modal, field, text as textField, checkbox, val, checked } from '../ui/modal.js';
import { popover, closePopover } from '../ui/menu.js';

/**
 * Write to the query history, and carry on if it cannot be written.
 *
 * The history is a convenience; the response is the point. These calls were awaited
 * bare, so a browser with no IndexedDB — a private window, site data blocked — rejected
 * inside the click handler and the response that had already arrived was never drawn.
 * Pressing Run appeared to do nothing at all.
 */
function remember(fn) {
  // Deliberately not awaited by its callers and deliberately not returning anything to
  // await: IndexedDB can hang rather than fail, and nothing on this page may wait on
  // storage to finish before showing what the cluster said.
  try {
    const p = fn();
    if (p && typeof p.catch === 'function') p.catch(() => { /* no history; the request still ran */ });
  } catch (_) { /* storage unavailable */ }
}
import { jsonView } from '../lib/jsonview.js';
import { empty, pill, table } from './common.js';
import { isSnapshotMode } from '../core/snapshot.js';
import { intent, navigateTo } from '../core/intent.js';
import { writesUnlocked, writesAllowed, syncWrites, setWritesUnlocked, ensureWrites, roleMayWrite } from '../core/writes.js';
import { confirmDialog, inputDialog } from '../ui/modal.js';
import { toast } from '../ui/menu.js';

/**
 * Common requests, grouped. `w: true` marks one that changes the cluster — it needs the
 * write unlock, and the picker marks it so nobody runs one by accident.
 */
const SNIPPETS = [
  // ---------------------------------------------------------------- diagnostics
  { g: 'Health & diagnostics', m: 'GET', p: '/_cluster/health?pretty' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cluster/health?level=indices&pretty' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cat/nodes?v&h=name,node.role,master,heap.percent,ram.percent,cpu,load_1m,disk.used_percent' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cat/allocation?v&bytes=gb' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cat/shards?v&s=state,index&h=index,shard,prirep,state,unassigned.reason,node,store' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cluster/allocation/explain?pretty',
    b: '{\n  "index": "my-index",\n  "shard": 0,\n  "primary": true\n}' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cat/thread_pool/write,search?v&h=node_name,name,active,queue,rejected' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_cat/pending_tasks?v' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_tasks?actions=*search&detailed' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_nodes/stats/jvm,fs,os?human' },
  { g: 'Health & diagnostics', m: 'GET', p: '/_nodes/hot_threads' },

  // ---------------------------------------------------------------- indices
  { g: 'Indices', m: 'GET', p: '/_cat/indices?v&s=store.size:desc&bytes=gb' },
  { g: 'Indices', m: 'GET', p: '/_cat/indices/logstash-*?v&s=index:desc&h=health,status,index,pri,rep,docs.count,store.size' },
  { g: 'Indices', m: 'GET', p: '/my-index/_settings?flat_settings=true&pretty' },
  { g: 'Indices', m: 'GET', p: '/my-index/_mapping?pretty' },
  { g: 'Indices', m: 'GET', p: '/_cat/aliases?v' },
  { g: 'Indices', m: 'POST', p: '/my-index/_open', w: true },
  { g: 'Indices', m: 'POST', p: '/my-index/_close', w: true },
  { g: 'Indices', m: 'DELETE', p: '/my-index', w: true },
  { g: 'Indices', m: 'POST', p: '/my-index/_refresh', w: true },
  { g: 'Indices', m: 'POST', p: '/my-index/_flush', w: true },
  { g: 'Indices', m: 'POST', p: '/my-index/_forcemerge?max_num_segments=1&wait_for_completion=false', w: true },
  { g: 'Indices', m: 'POST', p: '/my-index/_cache/clear', w: true },
  { g: 'Indices', m: 'POST', p: '/_aliases', w: true,
    b: '{\n  "actions": [\n    { "add":    { "index": "my-index-000002", "alias": "my-alias" } },\n' +
       '    { "remove": { "index": "my-index-000001", "alias": "my-alias" } }\n  ]\n}' },

  // ---------------------------------------------------------------- shards & replicas
  { g: 'Shards & replicas', m: 'PUT', p: '/my-index/_settings', w: true,
    b: '{\n  "index": {\n    "number_of_replicas": 1\n  }\n}' },
  { g: 'Shards & replicas', m: 'PUT', p: '/logstash-*/_settings', w: true,
    b: '{\n  "index": {\n    "number_of_replicas": 1\n  }\n}' },
  { g: 'Shards & replicas', m: 'PUT', p: '/_cluster/settings', w: true,
    b: '{\n  "persistent": {\n    "cluster.max_shards_per_node": 2000\n  }\n}' },
  { g: 'Shards & replicas', m: 'PUT', p: '/my-index/_settings', w: true,
    b: '{\n  "index": {\n    "routing.allocation.total_shards_per_node": 3\n  }\n}' },
  // The shard count of an existing index cannot be changed in place — split or shrink it.
  { g: 'Shards & replicas', m: 'POST', p: '/my-index/_split/my-index-split', w: true,
    b: '{\n  "settings": {\n    "index.number_of_shards": 6\n  }\n}' },
  { g: 'Shards & replicas', m: 'POST', p: '/my-index/_shrink/my-index-shrunk', w: true,
    b: '{\n  "settings": {\n    "index.number_of_shards": 1,\n    "index.number_of_replicas": 1\n  }\n}' },
  { g: 'Shards & replicas', m: 'POST', p: '/_cluster/reroute?retry_failed=true', w: true },
  { g: 'Shards & replicas', m: 'POST', p: '/_cluster/reroute', w: true,
    b: '{\n  "commands": [\n    {\n      "move": {\n        "index": "my-index",\n        "shard": 0,\n' +
       '        "from_node": "node-1",\n        "to_node": "node-2"\n      }\n    }\n  ]\n}' },

  // ---------------------------------------------------------------- disk watermarks
  // Nested: with flat_settings=true a filter_path on these names matches nothing (core/disk-balance.js CLUSTER_SETTINGS_PATH).
  { g: 'Disk watermarks', m: 'GET', p: '/_cluster/settings?include_defaults=true&filter_path=*.cluster.routing.allocation.disk.watermark' },
  { g: 'Disk watermarks', m: 'PUT', p: '/_cluster/settings', w: true,
    b: '{\n  "persistent": {\n    "cluster.routing.allocation.disk.watermark.low": "85%",\n' +
       '    "cluster.routing.allocation.disk.watermark.high": "90%",\n' +
       '    "cluster.routing.allocation.disk.watermark.flood_stage": "95%"\n  }\n}' },
  // After a flood-stage lock the indices stay read-only until this is cleared.
  { g: 'Disk watermarks', m: 'PUT', p: '/_all/_settings', w: true,
    b: '{\n  "index.blocks.read_only_allow_delete": null\n}' },
  { g: 'Disk watermarks', m: 'PUT', p: '/_cluster/settings', w: true,
    b: '{\n  "persistent": {\n    "cluster.routing.allocation.disk.watermark.low": null,\n' +
       '    "cluster.routing.allocation.disk.watermark.high": null,\n' +
       '    "cluster.routing.allocation.disk.watermark.flood_stage": null\n  }\n}' },

  // ---------------------------------------------------------------- ILM
  { g: 'ILM', m: 'GET', p: '/_ilm/status' },
  { g: 'ILM', m: 'GET', p: '/_ilm/policy?pretty' },
  { g: 'ILM', m: 'GET', p: '/*/_ilm/explain?only_errors=true&only_managed=true' },
  { g: 'ILM', m: 'PUT', p: '/_ilm/policy/logs-retention', w: true,
    b: '{\n  "policy": {\n    "phases": {\n      "hot": {\n        "actions": {\n' +
       '          "rollover": { "max_primary_shard_size": "50gb", "max_age": "1d" },\n' +
       '          "set_priority": { "priority": 100 }\n        }\n      },\n' +
       '      "warm": {\n        "min_age": "7d",\n        "actions": {\n' +
       '          "forcemerge": { "max_num_segments": 1 },\n          "shrink": { "number_of_shards": 1 },\n' +
       '          "set_priority": { "priority": 50 }\n        }\n      },\n' +
       '      "delete": {\n        "min_age": "30d",\n        "actions": { "delete": {} }\n      }\n    }\n  }\n}' },
  { g: 'ILM', m: 'PUT', p: '/_index_template/logs-template', w: true,
    b: '{\n  "index_patterns": ["logstash-*"],\n  "template": {\n    "settings": {\n' +
       '      "index.lifecycle.name": "logs-retention",\n      "index.number_of_shards": 1,\n' +
       '      "index.number_of_replicas": 1\n    }\n  }\n}' },
  { g: 'ILM', m: 'POST', p: '/my-index/_ilm/retry', w: true },
  { g: 'ILM', m: 'POST', p: '/_ilm/start', w: true },
  { g: 'ILM', m: 'POST', p: '/_ilm/stop', w: true },
  { g: 'ILM', m: 'DELETE', p: '/_ilm/policy/logs-retention', w: true },

  // ---------------------------------------------------------------- snapshots & SLM
  { g: 'Snapshots & SLM', m: 'GET', p: '/_snapshot?pretty' },
  { g: 'Snapshots & SLM', m: 'GET', p: '/_cat/snapshots/my-repo?v&s=start_epoch:desc' },
  { g: 'Snapshots & SLM', m: 'GET', p: '/_slm/policy?human' },
  { g: 'Snapshots & SLM', m: 'GET', p: '/_slm/stats?human' },
  { g: 'Snapshots & SLM', m: 'PUT', p: '/_snapshot/my-repo', w: true,
    b: '{\n  "type": "fs",\n  "settings": {\n    "location": "/mnt/es-backups",\n    "compress": true\n  }\n}' },
  { g: 'Snapshots & SLM', m: 'PUT', p: '/_snapshot/my-repo/manual-snapshot?wait_for_completion=false', w: true,
    b: '{\n  "indices": "logstash-*",\n  "ignore_unavailable": true,\n  "include_global_state": false\n}' },
  { g: 'Snapshots & SLM', m: 'DELETE', p: '/_snapshot/my-repo/manual-snapshot', w: true },
  { g: 'Snapshots & SLM', m: 'PUT', p: '/_slm/policy/daily-snapshots', w: true,
    b: '{\n  "schedule": "0 30 1 * * ?",\n  "name": "<daily-{now/d}>",\n  "repository": "my-repo",\n' +
       '  "config": {\n    "indices": ["logstash-*"],\n    "ignore_unavailable": true,\n' +
       '    "include_global_state": false\n  },\n' +
       '  "retention": {\n    "expire_after": "30d",\n    "min_count": 7,\n    "max_count": 60\n  }\n}' },
  { g: 'Snapshots & SLM', m: 'POST', p: '/_slm/policy/daily-snapshots/_execute', w: true },

  // ---------------------------------------------------------------- search
  { g: 'Search', m: 'POST', p: '/logstash-*/_search',
    b: '{\n  "size": 5,\n  "sort": [{ "@timestamp": "desc" }],\n  "query": { "match_all": {} }\n}' },
  { g: 'Search', m: 'POST', p: '/logstash-*/_count', b: '{\n  "query": { "match_all": {} }\n}' },

  // ---------------------------------------------------------------- cluster settings
  { g: 'Cluster settings', m: 'GET', p: '/_cluster/settings?include_defaults=false&flat_settings=true' },
  { g: 'Cluster settings', m: 'PUT', p: '/_cluster/settings', w: true,
    b: '{\n  "transient": {\n    "cluster.routing.allocation.enable": "all"\n  }\n}' },
  { g: 'Cluster settings', m: 'PUT', p: '/_cluster/settings', w: true,
    b: '{\n  "persistent": {\n    "indices.recovery.max_bytes_per_sec": "80mb"\n  }\n}' },
];

let host = null;
const METHODS = ['GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE'];

/** The response gets the larger share — see the comment where the columns are built. */
const DEFAULT_SPLIT = 35;

const ui = { method: 'GET', path: '/_cluster/health', body: '', res: null, raw: false,
             filter: '', showFav: false,
             split: DEFAULT_SPLIT,   // percent of the row given to the query pane
             find: '',               // search within the response
             findAt: 0,              // which match is current
             findTotal: 0,
             full: false };          // response filling the window
let history = [];

/* ----------------------------------- tabs ----------------------------------- */
//
// Up to ten queries open side by side (core/console-tabs.js). `ui.method/path/body` are the
// active tab's fields; switching writes them back to it and reads the next one's. Each
// tab's last response is kept for this visit only; the queries are remembered across
// reloads in this browser — with password, token and key fields redacted, never a secret.
let tabs = initialState({ method: ui.method, path: ui.path, body: ui.body });
const tabRes = new Map();
const TABS_KEY = 'console.tabs';
let saveTimer = null;

function syncFromUi() { tabs = updateTab(tabs, tabs.active, { method: ui.method, path: ui.path, body: ui.body }); }
function scheduleSave() {
  syncFromUi();
  clearTimeout(saveTimer);
  saveTimer = setTimeout(() => remember(() => idb.setKV(TABS_KEY, toStored(tabs))), 400);
}
function loadActive() {
  const t = activeTab(tabs);
  ui.method = t.method; ui.path = t.path; ui.body = t.body;
  ui.res = tabRes.get(t.id) || null; ui.find = ''; ui.findAt = 0; ui.findTotal = 0;
}
function switchTab(id) {
  if (id === tabs.active) return;
  syncFromUi(); tabRes.set(tabs.active, ui.res);
  tabs = { ...tabs, active: id }; loadActive(); scheduleSave(); draw();
}
function newTab(from) {
  syncFromUi(); tabRes.set(tabs.active, ui.res);
  const r = addTab(tabs, from || { method: 'GET', path: '/', body: '' });
  if (!r.added) { toast(`${MAX_TABS} tabs is the most — close one first`, 'warn', 3500); return false; }
  tabs = r.st; loadActive(); scheduleSave(); draw();
  setTimeout(() => { const el = $('#c-path'); if (el) el.focus(); }, 0);
  return true;
}
function closeTabById(id) {
  tabRes.delete(id);
  tabs = closeTab(tabs, id); loadActive(); scheduleSave(); draw();
}
async function renameTab(t) {
  const name = await inputDialog('Name this tab', 'Name', t.name || '', { yes: 'Save', placeholder: tabTitle(t), hint: 'A dash (-) goes back to naming it after the request.' });
  // inputDialog answers '' for Cancel too, so an empty answer changes nothing.
  if (!name) return;
  tabs = updateTab(tabs, t.id, { name: name === '-' ? '' : String(name).trim().slice(0, 40) }); scheduleSave(); draw();
}

/** A tab for a handed-over request; false when all ten are open. */
function newTabQuiet(from) {
  syncFromUi(); tabRes.set(tabs.active, ui.res);
  const r = addTab(tabs, from);
  if (!r.added) return false;
  tabs = r.st; loadActive(); scheduleSave();
  return true;
}

/** The tab's tooltip: the request it holds, the name it was given, how to rename it. */
function tabTip(t) { return `${t.method} ${t.path || '/'}${t.name ? `\n${t.name}` : ''}\nDouble-click to rename`; }

/** The active tab's tooltip follows the request as it is typed, without redrawing the page. */
function refreshTabTitle() {
  const el = document.querySelector('.console-tab.on');
  if (el) el.title = tabTip({ ...activeTab(tabs), method: ui.method, path: ui.path });
}

function tabStrip() {
  const full = tabs.tabs.length >= MAX_TABS;
  return h('div.console-tabs', { role: 'tablist', 'aria-label': 'Query tabs' },
    ...tabs.tabs.map((t, i) => {
      const on = t.id === tabs.active;
      // "Page 1", "Page 2" … by position (the owner's wording); the request is the tooltip and
      // the echo line in the request card, so the strip stays the same width whatever is typed.
      return h(`div.console-tab${on ? '.on' : ''}`, { role: 'tab', 'aria-selected': on ? 'true' : 'false', title: tabTip(t) },
        h('button.console-tab-label', { onclick: () => switchTab(t.id), ondblclick: () => renameTab(t) },
          h('span.t', tabLabel(i))),
        h('button.console-tab-x', { title: tabs.tabs.length === 1 ? 'Clear this tab' : 'Close this tab', 'aria-label': 'Close tab',
          onclick: (e) => { e.stopPropagation(); closeTabById(t.id); } }, '×'));
    }),
    h('button.btn.sm.ghost.console-tab-add', {
      disabled: full, onclick: () => newTab(),
      title: full ? `${MAX_TABS} tabs is the most — close one first` : 'New tab (Alt+T)',
    }, '+'),
    h('span.muted.console-tab-count', `${tabs.tabs.length}/${MAX_TABS}`));
}

/* ------------------------------ the split handle ------------------------------ */

function setSplit(pct) {
  ui.split = Math.max(20, Math.min(70, Math.round(pct)));
  const cols = $('#c-columns');
  if (cols) cols.style.gridTemplateColumns = `minmax(0,${ui.split}fr) 6px minmax(0,${100 - ui.split}fr)`;
  try { localStorage.setItem('elasticpro.console.split', String(ui.split)); } catch (_) { /* private window */ }
}

function startDrag(e) {
  const cols = $('#c-columns');
  if (!cols) return;
  e.preventDefault();
  const rect = cols.getBoundingClientRect();
  const move = (ev) => setSplit(((ev.clientX - rect.left) / rect.width) * 100);
  const up = () => {
    window.removeEventListener('pointermove', move);
    window.removeEventListener('pointerup', up);
  };
  window.addEventListener('pointermove', move);
  window.addEventListener('pointerup', up);
}

export function render(el) {
  host = el;
  try {
    const saved = Number(localStorage.getItem('elasticpro.console.split'));
    if (isFinite(saved) && saved >= 20 && saved <= 70) ui.split = saved;
  } catch (_) { /* private window: the default is fine */ }
  const handed = intent.console ? { ...intent.console } : null;
  intent.console = null;
  idb.getKV(TABS_KEY).then((raw) => {
    const st = fromStored(raw);
    if (st) { tabs = st; loadActive(); }
    // A request handed over from another page opens in a tab of its own (or replaces the
    // active one when all ten are open), so it never overwrites what was being typed.
    if (handed && !(handed.path && newTabQuiet(handed))) { Object.assign(ui, handed); ui.res = null; scheduleSave(); }
    draw();
  }).catch(() => { if (handed) { Object.assign(ui, handed); ui.res = null; } draw(); });
  loadSavedQueries().then(() => drawSaved()).catch(() => {});
  idb.allQueries().then((q) => { history = (q || []).sort((a, b) => b.ts - a.ts); drawHistory(); })
    .catch(() => { /* no stored history to show */ });
  // The core owns the unlock, not this page — re-read it rather than trusting our copy.
  syncWrites().then(draw).catch(() => {});
  draw();
}
export function onData() {}

/** Esc leaves full screen — the way every other full-screen view behaves. */
export function onKey(e) {
  if (e.key === 'Escape' && ui.full) { ui.full = false; draw(); return true; }
  return false;
}

// Alt+T: a new tab, from anywhere on the page (Ctrl+T belongs to the browser).
document.addEventListener('keydown', (e) => {
  if (!host || !host.isConnected || !e.altKey || e.ctrlKey || e.metaKey) return;
  if (e.code === 'KeyT') { e.preventDefault(); newTab(); }
});

function cluster() { return activeClusters()[0] || null; }

function draw() {
  const c = cluster();
  if (isSnapshotMode()) return mount(host, snapshotNotice('The REST console'));
  if (!c) return mount(host, empty('No cluster selected'));

  const dl = h('datalist#ep-list', ...[...new Set(SNIPPETS.map((s) => s.p))].map((v) => h('option', { value: v })));

  // The console offers every method: this is the one page where a person types the
  // request. Whether the core accepts a write is decided by the session unlock (Run asks for
  // it, core/writes.js ensureWrites) or by readOnly:false in the config — never by which
  // options are listed here.
  const methods = METHODS;
  if (!methods.includes(ui.method)) ui.method = 'GET';
  const methodSel = h('select#c-method', { style: { width: '96px', fontWeight: 700 },
    onchange: (e) => { ui.method = e.target.value; scheduleSave(); draw(); } },
    ...methods.map((m) => h('option', m)));
  methodSel.value = ui.method;

  // The path box reads a whole request too: "post _snapshot/es_9/execute" typed or pasted
  // here sets the method and keeps the path; a pasted Kibana-style request carries its body
  // into the Query editor (core/console-paste.js). A text input drops the newlines of a
  // paste, so the paste itself is read from the clipboard before the box gets it.
  const pathInput = h('input#c-path', { type: 'text', value: ui.path, list: 'ep-list', spellcheck: false,
    placeholder: '/_cluster/health', style: { flex: '1 1 0', minWidth: '0', fontFamily: 'var(--mono)' },
    onpaste: (e) => { if (recognise(pasted(e), { fromBody: false })) e.preventDefault(); },
    oninput: (e) => {
      ui.path = e.target.value;
      if (!recognise(ui.path, { fromBody: false })) { scheduleSave(); refreshTabTitle(); refreshRunTitle(); }
    },
    onkeydown: (e) => { if (e.key === 'Enter') run(); } });

  // Grouped, so the list stays usable now that it covers ILM, watermarks and shards.
  const groups = [...new Set(SNIPPETS.map((s) => s.g))];
  const snippetSel = h('select', { style: { maxWidth: '300px' },
      onchange: (e) => {
        const s = SNIPPETS[e.target.value];
        e.target.value = '';
        if (!s) return;
        ui.method = s.m; ui.path = s.p; ui.body = s.b || '';
        scheduleSave(); draw();
      } },
    h('option', { value: '' }, 'Common requests…'),
    ...groups.map((g) => h('optgroup', { label: g },
      ...SNIPPETS.map((s, i) => [s, i]).filter(([s]) => s.g === g)
        .map(([s, i]) => h('option', { value: String(i) }, `${s.w ? '✎ ' : ''}${s.m} ${s.p}`)))));

  // ---- where this goes is said once: the cluster in the top bar's chooser, the method and
  // the path in the inputs below. The echo line that repeated them above the inputs, and the
  // "GET /…" line above the answer, went at the owner's request. This is an evidence page
  // (core/evidence.js): the cluster is a name, never a host.

  // ---- Saved queries and History open from here (owner's wording: "choose and run from here");
  // neither has a card of its own on the page any more. The counts on the buttons are the
  // panels' own figures (savedCount / historyCount), so the two can never disagree.
  const panelBtn = (id, label, count, open, title) => h(`button.btn.sm#${id}`, { 'aria-haspopup': 'dialog', 'aria-expanded': 'false', title,
    onclick: (e) => open(e.currentTarget) }, label, h('span.muted.c-count', { style: { marginLeft: '5px', fontSize: '11px' } }, String(count)));

  // ---- request line: method · path · run · status · common requests · the two panels
  const requestBar = h('section.card',
    h('div.body', { style: { display: 'grid', gap: '8px', padding: '10px 14px' } },
      // Row 1: the method and the whole path (every remaining pixel). Row 2: Run, the pickers, and at
      // the right end the HTTP status with its time and size (owner, 2026-11-16).
      h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center' } }, methodSel, pathInput),
      h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center', flexWrap: 'wrap' } },
        h('button.btn.primary#c-run', { onclick: run, style: { minWidth: '96px' }, title: runTitle() }, 'Run ▸'),
        snippetSel,
        panelBtn('c-saved-btn', 'Saved queries', savedCount(), openSavedPanel, 'Named queries kept on the server — open one, or run it from here'),
        panelBtn('c-history-btn', 'History', historyCount(), openHistoryPanel, 'What this browser has sent to this cluster — load one, or run it again'),
        h('span', { style: { flex: '1' } }),
        statusLine())));

  // ---- Query | Results
  // A whole request pasted here ("POST _x\n{…}", or a curl line) is split the same way: the
  // method and path go up to the request line, the body stays here. A body alone is a body.
  // It fills its box, and the box reaches the footer (fitColumns): nothing to drag.
  const bodyArea = h('textarea#c-body', { spellcheck: false,
    style: { width: '100%', height: '100%', minHeight: '0', fontFamily: 'var(--mono)', fontSize: '12px', resize: 'none', boxSizing: 'border-box' },
    onpaste: (e) => { if (recognise(pasted(e), { fromBody: true })) e.preventDefault(); },
    oninput: (e) => { ui.body = e.target.value; scheduleSave(); },
    onkeydown: (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); run(); } } }, ui.body);

  const query = h('section.card', { style: { display: 'flex', flexDirection: 'column', minWidth: 0, minHeight: 0 } },
    h('header', h('h2', 'Query'), h('span.sub', 'request body'),
      h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } },
        h('button.btn.sm', { onclick: format }, 'Format JSON'),
        h('button.btn.sm', { onclick: () => { ui.body = ''; $('#c-body').value = ''; scheduleSave(); } }, 'Clear'),
        h('button.btn.sm', { onclick: () => askSave(), title: 'Save this query by name — on the server, privately or shared with the team' }, '💾 Save query'),
        h('button.btn.sm.ghost', { onclick: () => saveFav(), title: 'Mark this request as a favourite in this browser\'s history' }, '★ Favourite'))),
    h('div.body', { style: { padding: '10px', flex: '1', display: 'flex', minHeight: '0' } }, bodyArea));

  // A column, so a flash() line sits above the results card rather than beside it.
  const results = h('div#c-response', { style: { minWidth: 0, minHeight: 0, display: 'flex', flexDirection: 'column' } }, responseCard());

  // 35/65. A request body is usually a few lines and a response is usually hundreds, so
  // an even split gave half the window to whitespace and made the half that matters
  // scroll. Draggable, because "usually" is not "always" — a long aggregation body wants
  // the space back, and the position is remembered.
  const split = h('div.split-handle', {
    title: 'Drag to resize · double-click to reset to 35/65',
    ondblclick: () => setSplit(DEFAULT_SPLIT),
    onpointerdown: startDrag,
  });
  // As tall as the window leaves below where it starts (fitColumns), at least 300 px; one row,
  // so both boxes take that height and a long answer scrolls inside Results.
  const columns = h('div#c-columns', {
    style: { display: 'grid', gridTemplateColumns: `minmax(0,${ui.split}fr) 6px minmax(0,${100 - ui.split}fr)`,
             gridTemplateRows: 'minmax(0, 1fr)', gap: '8px', alignItems: 'stretch', minHeight: `${MIN_COLUMNS}px` },
  }, query, split, results);

  if (ui.full) {
    // Everything else is hidden rather than scrolled past: a full-screen response that
    // still has the request bar above it is not full screen, it is a taller column.
    mount(host, dl, h('div#c-response', {
      style: { display: 'flex', flexDirection: 'column', height: 'calc(100vh - 118px)', minHeight: '0' },
    }, responseCard()));
    return;
  }
  mount(host, dl, h('div', { style: { display: 'grid', gap: '14px' } }, h('div', { style: { display: 'grid', gap: '6px' } }, tabStrip(), requestBar), columns));
  fitColumns();
  // Once more after the browser has laid the page out (the top bar and the strip settle late).
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(fitColumns);
}

/** Below this the boxes stop shrinking and the page scrolls instead: a box of three lines is no box. */
const MIN_COLUMNS = 300;

/**
 * The Query and Results boxes reach down to just above the footer (the owner, 2026-11-17).
 * Their height is the window's less where they start and what lies under them — the footer and
 * the page's bottom padding — measured rather than guessed, because the tab strip wraps (one to
 * ten tabs), the request line wraps on a narrow window and the menu sits on top or at the left.
 * A long answer scrolls inside Results; the page itself does not grow.
 */
function fitColumns() {
  const cols = $('#c-columns');
  if (!cols || !cols.isConnected) return;
  const top = cols.getBoundingClientRect().top + (window.scrollY || 0);
  const foot = document.getElementById('app-foot');
  const footH = foot ? foot.getBoundingClientRect().height : 0;
  const page = cols.closest('.page');
  const pad = page ? parseFloat(getComputedStyle(page).paddingBottom) || 0 : 0;
  // app.css: #c-columns { height: calc(100dvh - var(--c-fit)) }.
  cols.style.setProperty('--c-fit', `${Math.round(top + footH + pad)}px`);
}
// A resize moves where the boxes start (the strip and the request line wrap) as well as the window.
window.addEventListener('resize', () => { if (host && host.isConnected && !ui.full) fitColumns(); });

/* ------------------------- a request pasted or typed whole ------------------------- */

/** The plain text of a paste event, or '' when the browser gives none. */
function pasted(e) {
  const cd = e.clipboardData || window.clipboardData;
  try { return cd ? String(cd.getData('text/plain') || cd.getData('text') || '') : ''; } catch (_) { return ''; }
}

/**
 * Recognise `text` as a request and apply it in place — the method select, the path box,
 * the body editor, the echo line and the tab's tooltip are updated where they stand, so
 * the box being typed in is never rebuilt under the cursor. True when something was applied.
 * From the path box, a single line leaves the body as it is; from the body editor the body
 * becomes whatever followed the request line (nothing, when nothing did).
 */
function recognise(text, { fromBody }) {
  const r = parseRequestText(text);
  if (!r) return false;
  ui.method = r.method; ui.path = r.path;
  if (r.body || fromBody) ui.body = r.body;
  const sel = $('#c-method'); if (sel) sel.value = ui.method;
  const path = $('#c-path'); if (path) { path.value = ui.path; try { path.setSelectionRange(ui.path.length, ui.path.length); } catch (_) { /* not focused */ } }
  const body = $('#c-body'); if (body && (r.body || fromBody)) body.value = ui.body;
  refreshTabTitle(); refreshRunTitle(); scheduleSave();
  flash(recognisedLabel(r), { kind: 'ok', ms: 4000 });
  return true;
}

/**
 * The write unlock. Two states matter here:
 *  - readOnly:false in the config — writes are on everywhere, nothing to ask.
 *  - readOnly:true (the default) — Run asks to unlock writes for THIS session, and only
 *    for requests sent by hand. It is held in the core's memory, never written to
 *    disk, and gone on restart.
 */
/** The search-family POSTs the core allows even in read-only mode. */
const SEARCH_POST = /(^|\/)_(search|msearch|count|field_caps|mget|explain|validate\/query|render\/template|terms_enum|search_shards|async_search|eql\/search|sql|analyze|rank_eval|resolve\/index|knn_search|index_template\/_simulate_index|index_template\/_simulate)(\/|\?|$)/;

/** Would this request change the cluster? */
function isWrite(method, path) {
  if (method === 'GET' || method === 'HEAD') return false;
  if (method === 'POST') return !SEARCH_POST.test((path || '').split('?')[0]);
  return true;
}

/**
 * What Run will do with the request as typed — the tooltip says it before it is pressed.
 * There is no pill to read the lock off any more; a locked write is a refused action that
 * says why, here and when pressed.
 */
function runTitle() {
  if (!isWrite(ui.method, ui.path)) return 'Send the request (Ctrl/⌘+Enter runs · Enter in the path runs)';
  if (!roleMayWrite()) return `This request can change the cluster. Your role (${state.caller.role}) reads clusters only — Run refuses it; an ElasticPro admin makes changes.`;
  if (writesAllowed()) return 'This request can change the cluster: Run asks you to confirm it first.';
  return 'This request can change the cluster. Writes are locked for this session: Run asks you to allow them by hand first, then to confirm the request.';
}
function refreshRunTitle() { const b = $('#c-run'); if (b) b.title = runTitle(); }

/** Named in full, so pressing Run is never a surprise. */
function confirmWrite(c) {
  const path = ui.path.trim() || '/';
  return confirmDialog(`Send ${ui.method} to ${c.name}?`,
    `${ui.method} ${path}\n\nThis request can change the cluster.`,
    { yes: 'send it', danger: ui.method === 'DELETE' });
}

function format() {
  try { ui.body = JSON.stringify(JSON.parse(ui.body || '{}'), null, 2); $('#c-body').value = ui.body; }
  catch (e) { flash(`Not valid JSON: ${e.message}`); }
}

/**
 * A line above the results. A warning stays until the next response replaces it; a brief
 * notice (`ms`) — "Recognised POST …" — takes itself away, and a repeat replaces the one
 * showing rather than stacking under it.
 */
function flash(msg, { kind = 'warn', ms = 0 } = {}) {
  const el = $('#c-response');
  if (!el) return;
  el.querySelectorAll('.banner.c-flash').forEach((b) => b.remove());
  const b = h(`div.banner.c-flash.${kind}`, { role: 'status' }, h('div', msg));
  el.prepend(b);
  if (ms) setTimeout(() => b.remove(), ms);
}

async function run() {
  const c = cluster();
  if (!c) return;
  // A write is gated twice, here as on every page (core/writes.js): first the guard — a role
  // that reads only is refused with the reason, a read-only session is asked to allow writes
  // by hand — then the request is named in full and confirmed. Nothing is sent before both.
  if (isWrite(ui.method, ui.path)) {
    if (!(await ensureWrites())) return;
    if (!(await confirmWrite(c))) return;
  }
  const cl = client(c.id);
  // Run is disabled while the answer is awaited (there is no cancel: the core's request has
  // its own time limit); the pill beside it says Running… and counts the seconds.
  const btn = $('#c-run'); if (btn) btn.disabled = true;

  const started = Date.now();
  const sentFrom = tabs.active;   // the response belongs to the tab that sent it
  startRunning(sentFrom);
  const sent = { method: ui.method, path: ui.path, body: ui.body };
  // allowWrites is set here and nowhere else in the app; the core still refuses it
  // unless the session has been unlocked above.
  // A person typed it: sent at once, never held by the duplicate-request gap (REQUEST_PURPOSE).
  // finally: a request that throws must not leave Run disabled and the ticker running.
  let res;
  try {
    res = await cl.request(sent.method, sent.path.trim() || '/', sent.body.trim() || null,
                           { allowWrites: writesUnlocked(), purpose: REQUEST_PURPOSE.console });
  } catch (e) {
    res = { ok: false, status: 0, kind: 'error', message: String((e && e.message) || e), tookMs: Date.now() - started };
  } finally {
    stopRunning();
    const b = $('#c-run'); if (b) b.disabled = false;
  }
  // Whose answer this is stays with it: shown only while that cluster is the one on screen.
  res = { ...res, fromCluster: c.id };
  tabRes.set(sentFrom, res);
  if (tabs.active !== sentFrom) {
    // Switched tabs while it ran: the answer waits in its own tab.
    refreshStatus();
    toast(`${sent.method} ${clip(sent.path)} → ${res.status || res.kind || 'done'} (in its tab)`, res.ok ? 'ok' : 'err', 3000, { key: 'console-run' });
    return;
  }
  ui.res = res;

  const entry = {
    id: `${started}-${Math.random().toString(36).slice(2, 8)}`,
    ts: started, cluster: c.name, clusterId: c.id,
    method: sent.method, path: sent.path, body: sent.body,
    status: res.status || 0, ok: !!res.ok, tookMs: res.tookMs || 0, fav: 0,
  };
  // Show the response first. Saving it to the history is bookkeeping, and it used to be
  // awaited before the result was drawn — so a browser whose IndexedDB never answers
  // (blocked site data, some private modes) left the console reading "nothing run yet"
  // for a request that had already come back 200. It does not reject, it simply never
  // settles, which is why no catch helped.
  mount($('#c-response'), responseCard());
  refreshStatus();

  history = [entry, ...history].slice(0, 500);
  drawHistory();
  remember(() => idb.putQuery(entry));

  // The response panel sits below the fold on a small window, and a request that failed
  // looks the same as one that has not run yet until you scroll down to it. The toast
  // puts the outcome where the eye already is — on the button just pressed. Failures
  // stay up twice as long, because they are the ones worth reading.
  const took = res.tookMs ? ` · ${res.tookMs} ms` : '';
  if (res.ok) {
    toast(`${ui.method} ${clip(ui.path)} → ${res.status}${took}`, 'ok', 2600, { key: 'console-run' });
  } else {
    toast(`${ui.method} ${clip(ui.path)} → ${res.status || res.kind || 'failed'}`
        + `${res.message ? ` · ${clip(hideAddress(res.message, c), 60)}` : ''}`, 'err', 5200, { key: 'console-run' });
  }
}

/** A long path or a long error makes a toast unreadable; the panel below keeps all of it. */
function clip(v, max = 40) {
  const t = String(v || '');
  return t.length > max ? `${t.slice(0, max - 1)}…` : t;
}

async function saveFav() {
  const c = cluster();
  const entry = {
    id: `fav-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`, ts: Date.now(),
    cluster: c ? c.name : '', clusterId: c ? c.id : '', method: ui.method, path: ui.path, body: ui.body,
    status: 0, ok: true, tookMs: 0, fav: 1,
  };
  remember(() => idb.putQuery(entry));
  history = [entry, ...history];
  drawHistory();
}

/**
 * Make the response directly editable.
 *
 * `plaintext-only` where the browser has it, so pasting into a response cannot bring
 * markup with it; plain `true` elsewhere, which every current browser accepts.
 */
function editable(node) {
  node.id = 'c-out';
  node.spellcheck = false;
  try { node.contentEditable = 'plaintext-only'; } catch (_) { node.contentEditable = 'true'; }
  if (!node.isContentEditable && node.contentEditable !== 'plaintext-only') node.contentEditable = 'true';
  return node;
}

/** What is on screen now — including anything typed into it — else what came back. */
function currentText(bodyText) {
  const live = $('#c-out');
  return live ? live.textContent : bodyText;
}

/**
 * Search within the response, one match at a time.
 *
 * A count alone is not a search: "312 hits" in a 20,000-line response tells you the word
 * is in there somewhere and leaves you scrolling. So the matches are numbered, the
 * current one is marked differently from the rest, and the view moves to it.
 */
function step(by) {
  const total = ui.findTotal || 0;
  if (!total) return;
  // Wraps both ways: at the last match, next goes to the first, which is what every
  // find bar does and what the number under the cursor implies.
  ui.findAt = ((ui.findAt + by) % total + total) % total;
  mount($('#c-response'), responseCard());
  scrollToMatch();
  const el = $('#c-find'); if (el) el.focus();
}

/** Put the current match in the middle of the scroller, not just barely on screen. */
function scrollToMatch() {
  const on = $('#c-response mark.on');
  if (on && typeof on.scrollIntoView === 'function') {
    try { on.scrollIntoView({ block: 'center', inline: 'nearest' }); } catch (_) { on.scrollIntoView(); }
  }
}

function findBox(bodyText) {
  const hits = ui.find ? countHits(bodyText, ui.find) : 0;
  ui.findTotal = hits;
  if (ui.findAt >= hits) ui.findAt = 0;

  const input = h('input#c-find', {
    type: 'search', value: ui.find, placeholder: 'find in results',
    style: { width: '150px', fontSize: '11.5px' },
    oninput: (e) => {
      ui.find = e.target.value;
      ui.findAt = 0;                      // a new search starts at its first match
      mount($('#c-response'), responseCard());
      const el = $('#c-find');
      if (el) { el.focus(); el.setSelectionRange(el.value.length, el.value.length); }
      scrollToMatch();
    },
    onkeydown: (e) => {
      if (e.key !== 'Enter') return;
      e.preventDefault();
      step(e.shiftKey ? -1 : 1);          // Enter / Shift+Enter, as in every editor
    },
  });

  const nav = (label, by, title) => h('button.btn.sm.ghost', {
    disabled: !hits,
    title,
    style: { padding: '2px 7px' },
    onclick: () => step(by),
  }, label);

  return h('span', { style: { display: 'inline-flex', gap: '4px', alignItems: 'center' } },
    input,
    ui.find
      ? h('span.muted', { style: { fontSize: '11px', minWidth: '58px', fontVariantNumeric: 'tabular-nums' } },
          hits ? `${ui.findAt + 1} of ${hits}` : 'no hits')
      : null,
    ui.find ? nav('\u2039', -1, 'Previous match (Shift+Enter)') : null,
    ui.find ? nav('\u203a', 1, 'Next match (Enter)') : null);
}

function countHits(text, needle) {
  if (!needle) return 0;
  let n = 0, i = 0;
  const hay = text.toLowerCase(), q = needle.toLowerCase();
  for (;;) {
    const at = hay.indexOf(q, i);
    if (at < 0) return n;
    n += 1; i = at + q.length;
  }
}

/**
 * The response with every match marked.
 *
 * Built as nodes rather than by splicing HTML: a response body is cluster data, and
 * putting it through innerHTML would make a document containing "&lt;img onerror&gt;"
 * into markup this page executes. Searching a response must not be a way to run
 * something.
 */
function highlightFind(text) {
  if (!ui.find) return text;
  const frag = document.createDocumentFragment();
  const hay = text.toLowerCase(), q = ui.find.toLowerCase();
  let i = 0;
  let n = 0;
  for (;;) {
    const at = hay.indexOf(q, i);
    if (at < 0) { frag.append(text.slice(i)); return frag; }
    if (at > i) frag.append(text.slice(i, at));
    // The current match is a different mark, not merely a scrolled-to one: with three
    // matches on screen, "which of these am I on" has to be answerable without moving.
    frag.append(h(n === ui.findAt ? 'mark.on' : 'mark', text.slice(at, at + q.length)));
    n += 1;
    i = at + q.length;
  }
}

/**
 * The outcome, beside the Run button (owner's request: "show the result code near Run",
 * out of the output box): the status pill, then the time and size. A grey dash before
 * anything has run — unknown is not zero. One definition (core/response-status.js) with the
 * history rows. It is a kept node: run() refreshes it in place, the page is not redrawn.
 */
function statusLine() {
  // While this tab's request is in flight: a spinner and the elapsed time, ticking (owner's
  // request: "show the running status while running"). The text node is updated in place
  // every 100 ms; the pill itself is built once per state, never per tick.
  if (inFlight.tab !== null && inFlight.tab === tabs.active) {
    return h('span#c-status.c-running', { role: 'status', 'aria-live': 'polite', style: { display: 'inline-flex', gap: '7px', alignItems: 'center' }, title: 'Waiting for the cluster to answer' },
      h('span.spin', { 'aria-hidden': 'true' }),
      h('span.muted#c-status-elapsed', { style: { fontSize: '11.5px', whiteSpace: 'nowrap', fontVariantNumeric: 'tabular-nums' } }, elapsedText()));
  }
  const r = shownRes();
  const { label, tone } = responseStatus(r);
  return h('span#c-status', { role: 'status', 'aria-live': 'polite', style: { display: 'inline-flex', gap: '8px', alignItems: 'center' },
    title: r ? null : 'Nothing run yet in this tab' },
    pill(label, tone),
    r ? h('span.muted', { style: { fontSize: '11.5px', whiteSpace: 'nowrap' } }, `${dur(r.tookMs)} · ${bytes(responseSize(r))}`) : null);
}
function refreshStatus() { const el = $('#c-status'); if (el) el.replaceWith(statusLine()); }

/** The request in flight: which tab sent it, when, and the ticker that writes the elapsed time. */
const inFlight = { tab: null, since: 0, timer: null };
const elapsedText = () => `Running… ${((Date.now() - inFlight.since) / 1000).toFixed(1)} s`;
function startRunning(tab) {
  stopRunning();
  inFlight.tab = tab; inFlight.since = Date.now();
  refreshStatus();
  // Bounded: cleared the moment the answer (or the failure) lands in stopRunning().
  inFlight.timer = setInterval(() => { const el = $('#c-status-elapsed'); if (el) el.textContent = elapsedText(); }, 100);
}
function stopRunning() {
  if (inFlight.timer) clearInterval(inFlight.timer);
  inFlight.timer = null; inFlight.tab = null;
}

/** The active tab's response, only when it came from the cluster on screen (null otherwise). */
export function responseFor(res, clusterId) { return res && (res.fromCluster === undefined || res.fromCluster === clusterId) ? res : null; }
const shownRes = () => responseFor(ui.res, (cluster() || {}).id);

function responseCard() {
  const r = shownRes();
  const head = (sub, actions) => h('header', h('h2', 'Results'), sub || null,
    actions ? h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } }, ...actions) : null);
  if (!r) {
    return h('section.card', { style: { flex: '1', display: 'flex', flexDirection: 'column', minHeight: 0 } }, head(h('span.sub', ui.res ? 'not from this cluster' : 'nothing run yet')),
      h('div.body', { style: { flex: '1', minHeight: '0', overflow: 'auto' } }, empty(ui.res ? 'This tab\u2019s last response came from another cluster, so it is not shown here. Run the request again.'
        : 'Run a request — the response appears here, next to the query.')));
  }
  const bodyText = r.json !== null && r.json !== undefined ? JSON.stringify(r.json, null, 2) : (r.text || '');

  const body = r.kind === 'blocked_readonly'
    ? h('div.banner.warn', { style: { margin: 0 } },
        h('div', h('div.ttl', 'Blocked by read-only mode'), h('div', hideAddress(r.message, cluster())),
          h('div', { style: { marginTop: '8px' } },
            h('button.btn.sm.primary', { onclick: async () => { await setWritesUnlocked(true); draw(); } }, 'Allow writes'))))
    : !r.status && r.message
    ? h('div',
        h('div.banner.err', { style: { margin: 0 } }, h('div', h('div.ttl', r.kind === 'tunnel_error' ? 'Jump host' : /^tls/.test(r.kind || '') ? 'Certificate' : 'Request failed'),
          h('div', hideAddress(r.message, cluster())), r.help ? h('div.muted', { style: { fontSize: '11.5px', marginTop: '4px' } }, hideAddress(r.help, cluster())) : null)),
        /^tls|tunnel_error/.test(r.kind || '')
          ? h('button.btn.sm.primary', { style: { marginTop: '8px' }, onclick: () => navigateTo('overview') }, 'Fix on the Clusters page')
          : null)
    // Editable where it sits, with no mode to enter or leave. Changes are scratch: the
    // response that came back is still in the history, nothing is sent anywhere, and the
    // next search or re-run redraws from the original. It is for reading — widening a
    // line, deleting noise to see what is left — not for keeping.
    : ui.raw || ui.find
      ? editable(h('pre.json', { style: { margin: 0 } }, highlightFind(bodyText)))
      : editable(jsonView(bodyText));

  // The status, time and size are beside Run (statusLine), not here; the request itself is in
  // the inputs. The header is the title and the tools; the body is the answer alone.
  return h('section.card', { style: { flex: '1', display: 'flex', flexDirection: 'column', minWidth: 0, minHeight: 0 } },
    head(null, [
      findBox(bodyText),
      h('button.btn.sm', { onclick: () => { ui.raw = !ui.raw; mount($('#c-response'), responseCard()); } }, ui.raw ? 'Highlighted' : 'Raw'),
      h('button.btn.sm', { onclick: () => navigator.clipboard.writeText(currentText(bodyText)) }, 'Copy'),
      h('button.btn.sm', { onclick: () => download(`response-${Date.now()}.json`, currentText(bodyText), 'application/json') }, 'Save…'),
      h('button.btn.sm.ghost', {
        id: 'c-full',
        title: ui.full ? 'Leave full screen (Esc)' : 'Fill the window with the response',
        onclick: () => { ui.full = !ui.full; draw(); },
      }, ui.full ? '\u2715 Close' : '\u26F6 Full screen')]),
    // Beside the query pane the body fills the box down to the footer (fitColumns) and scrolls
    // inside it. In full screen there is nothing else on the page, so it takes the window — the
    // whole point of pressing the button was to stop reading a response through a letterbox.
    h('div.body', {
      style: ui.full
        ? { padding: '10px', flex: '1', minHeight: '0', height: 'calc(100vh - 150px)', overflow: 'auto' }
        : { padding: '10px', flex: '1', minHeight: '0', overflow: 'auto' },
    }, body));
}

/* ------------------------------- saved queries ------------------------------- */
//
// Named queries kept on the server (core/saved-queries.js), the person's own and the team's
// shared ones. A tab remembers which saved query it came from, so Save updates it.
const savedUi = { text: '', mine: false };

/* --------------------------- the two panels, one pattern --------------------------- */
//
// Saved queries and History each open from a button on the request line (ui/menu.js popover:
// Escape, the ×, a click outside, or choosing a request closes them). Each panel is a toolbar
// and a list; typing in the toolbar remounts the list alone, so the box being typed in stays
// the same element. `pops` holds the open one's context, so a change made elsewhere (a run
// landing in the history, a query saved) redraws the list in place.
const pops = { saved: null, history: null };

function panelOpen(which) { return !!pops[which]; }
/** Redraw the open panel's list (if open) and the count on its button. */
function refreshPanel(which, listId, listNode, count) {
  const el = $(`#${listId}`); if (el && panelOpen(which)) mount(el, listNode());
  const btn = $(which === 'saved' ? '#c-saved-btn .c-count' : '#c-history-btn .c-count'); if (btn) btn.textContent = String(count());
}
function openPanel(which, trigger, build, opts) {
  const ctx = popover(trigger, build, { ...opts, cls: 'console-pop', onClose: () => { pops[which] = null; } });
  pops[which] = ctx;   // null when the same button closed it
}

const savedCount = () => savedQueries().length;
function drawSaved() { refreshPanel('saved', 'c-saved-list', () => savedTable(savedList()), savedCount); }
function savedList() { return filterQueries(savedUi.mine ? savedQueries().filter(ownQuery) : savedQueries(), savedUi.text); }

async function askSave() {
  const t = activeTab(tabs);
  const existing = t.savedId ? savedQueries().find((q) => q.id === t.savedId && ownQuery(q)) : null;
  const ok = await modal(existing ? 'Update saved query' : 'Save query', `${ui.method} ${ui.path}`, [
    field('Name', textField('sq-name', existing ? existing.name : (t.name || tabTitle({ ...t, method: ui.method, path: ui.path })), {})),
    field('Note', textField('sq-note', existing ? (existing.note || '') : '', { placeholder: 'what it is for (optional)' })),
    checkbox('sq-shared', 'Share with the team', existing ? !!existing.shared : false,
      'Everyone signed in sees it in their Saved queries; only you (or an administrator) can change it.'),
    h('div.muted', { style: { fontSize: '11.5px', marginTop: '6px' } },
      'Kept on the server, not in this browser. Passwords, tokens and keys in the body or path are replaced with "[redacted]" before it is saved.'),
  ], (ctx) => [h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '8px' } },
    h('button.btn', { onclick: () => ctx.done(null) }, 'Cancel'),
    existing ? h('button.btn', { onclick: () => doSave(ctx, null) }, 'Save as new') : null,
    h('button.btn.primary', { onclick: () => doSave(ctx, existing ? existing.id : null) }, existing ? 'Update' : 'Save'))],
  { width: '520px' });
  if (ok) drawSaved();
}

async function doSave(ctx, id) {
  const name = val('sq-name').trim();
  if (!name) return ctx.msg('Give it a name.');
  syncFromUi();
  const res = await saveQuery({ id, name, method: ui.method, path: ui.path, body: ui.body, shared: checked('sq-shared'), note: val('sq-note') });
  if (!res || !res.ok) return ctx.msg((res && res.message) || 'Could not save the query');
  tabs = updateTab(tabs, tabs.active, { savedId: res.query.id, name: res.query.name }); scheduleSave();
  toast(`Saved "${res.query.name}"${res.query.shared ? ' — shared with the team' : ''}`, 'ok', 3000);
  ctx.done(true); draw();
}

function openSaved(q) {
  closePopover();
  // In a tab of its own, so it never overwrites what is being typed; the active tab when all ten are open.
  if (!newTabQuiet({ method: q.method, path: q.path, body: q.body })) { ui.method = q.method; ui.path = q.path; ui.body = q.body || ''; ui.res = null; }
  tabs = updateTab(tabs, tabs.active, { name: q.name, savedId: q.id }); scheduleSave(); draw();
  window.scrollTo({ top: 0 });
}

/** Open, then send — a write still asks first (run() → confirmWrite), like every other Run. */
async function runSaved(q) { openSaved(q); await run(); }

function openSavedPanel(trigger) {
  openPanel('saved', trigger, () => {
    const all = savedQueries();
    const shared = all.filter((q) => q.shared).length;
    return h('div', { style: { display: 'grid', gap: '8px' } },
      h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center', flexWrap: 'wrap' } },
        h('input#c-saved-filter', { type: 'search', placeholder: 'find by name, path, body or note…', value: savedUi.text, style: { minWidth: '200px', flex: '1' },
          oninput: (e) => { savedUi.text = e.target.value; drawSaved(); } }),
        h('label', { style: { fontSize: '12px', display: 'inline-flex', gap: '5px', alignItems: 'center' } },
          h('input', { type: 'checkbox', checked: savedUi.mine, onchange: (e) => { savedUi.mine = e.target.checked; drawSaved(); } }), 'only mine'),
        h('span.muted', { style: { fontSize: '11px', marginLeft: 'auto' } }, `${all.length} · ${shared} shared · kept on the server`)),
      h('div#c-saved-list', savedTable(savedList())));
  }, { title: 'Saved queries', sub: 'Open puts one in a tab of its own · Run sends it' });
}

async function removeSaved(q) {
  const yes = await confirmDialog(`Delete "${q.name}"?`, q.shared ? 'It is shared — it disappears for everyone.' : 'It is removed from your saved queries.', { yes: 'delete', danger: true });
  if (!yes) return;
  const res = await deleteSavedQuery(q.id);
  if (res && res.ok) { toast(`Deleted "${q.name}"`, 'ok', 2500); drawSaved(); } else toast((res && res.message) || 'Could not delete', 'err', 5000);
}

async function toggleShare(q) {
  const res = await saveQuery({ ...q, shared: !q.shared });
  if (res && res.ok) { toast(res.query.shared ? `"${q.name}" is shared with the team` : `"${q.name}" is private again`, 'ok', 2500); drawSaved(); }
  else toast((res && res.message) || 'Could not change it', 'err', 5000);
}

function savedTable(list) {
  if (!list.length) return empty(savedQueries().length ? 'No saved query matches' : 'Nothing saved yet — write a query and press 💾 Save query.');
  return table(['Name', 'Request', 'Owner', '', ''], list.slice(0, 300).map((q) => h('tr',
    h('td', h('b', q.name), q.note ? h('div.muted', { style: { fontSize: '11px' } }, q.note) : null),
    h('td.mono', { style: { fontSize: '11.5px', wordBreak: 'break-all' } }, `${q.method} ${q.path}`),
    h('td', { style: { fontSize: '12px' } }, q.owner, q.shared ? h('span.pill.grey', { style: { marginLeft: '6px' } }, 'shared') : null),
    h('td.muted', { style: { fontSize: '11px', whiteSpace: 'nowrap' } }, ago(q.updated)),
    h('td', { style: { textAlign: 'right', whiteSpace: 'nowrap' } },
      h('button.btn.sm', { onclick: () => openSaved(q), title: 'Open in a tab of its own' }, 'Open'),
      h('button.btn.sm.primary', { style: { marginLeft: '4px' }, onclick: () => runSaved(q), title: 'Open in a tab of its own and send it' }, 'Run'),
      ownQuery(q) ? h('button.btn.sm', { style: { marginLeft: '4px' }, onclick: () => toggleShare(q) }, q.shared ? 'Make private' : 'Share') : null,
      ownQuery(q) ? h('button.btn.sm.ghost', { style: { marginLeft: '4px' }, title: 'Delete', onclick: () => removeSaved(q) }, '🗑') : null))), {});
}

/* ---------------------------------- history ---------------------------------- */

const historyCount = () => mineHistory().length;
function drawHistory() { refreshPanel('history', 'c-history-list', historyTable, historyCount); }

/**
 * The console is an evidence page (core/evidence.js): its history is this cluster's alone.
 * A row recorded against another cluster would be a name, a path and a status for somebody
 * else's client in the screenshot — and "Run" would send it to this one.
 */
function mineHistory() {
  const c = cluster();
  if (!c) return [];
  return history.filter((x) => (x.clusterId ? x.clusterId === c.id : x.cluster === c.name));
}

/** Load a history row into the active tab; the panel closes, the request line has it. */
function loadHistory(x) {
  closePopover();
  ui.method = x.method; ui.path = x.path; ui.body = x.body || ''; ui.res = null; scheduleSave(); draw(); window.scrollTo({ top: 0 });
}

function openHistoryPanel(trigger) {
  openPanel('history', trigger, () => h('div#c-history', { style: { display: 'grid', gap: '8px' } },
    h('div', { style: { display: 'flex', gap: '6px', alignItems: 'center', flexWrap: 'wrap' } },
      h('input#c-histfilter', { type: 'search', placeholder: 'filter by path, method or body…', value: ui.filter, style: { flex: '1', minWidth: '180px', maxWidth: '420px' },
        oninput: (e) => { ui.filter = e.target.value; drawHistory(); } }),
      favToggle(),
      h('span', { style: { marginLeft: 'auto', display: 'inline-flex', gap: '6px' } },
        h('button.btn.sm', { onclick: () => download('rest-history.json', JSON.stringify(mineHistory(), null, 2), 'application/json') }, 'Export'),
        h('button.btn.sm.danger', { onclick: async () => {
          const own = mineHistory();
          if (!(await confirmDialog('Clear the request history?',
            'This cluster’s requests, except starred favourites, are removed from this machine. ' +
            'Other clusters’ history and every cluster itself are untouched.', { yes: 'clear it', danger: true }))) return;
          const gone = new Set(own.filter((x) => !x.fav).map((x) => x.id));
          for (const id of gone) remember(() => idb.delQuery(id));
          history = history.filter((x) => !gone.has(x.id)); drawHistory();
        } }, 'Clear'))),
    h('div#c-history-list', historyTable())),
  { title: 'History', sub: 'this cluster, this browser · a row loads it · Run sends it again' });
}

/** The favourites filter: its own look follows ui.showFav, since the toolbar is not redrawn. */
function favToggle() {
  const paint = (b) => { b.style.color = ui.showFav ? 'var(--warning-ink)' : ''; b.style.borderColor = ui.showFav ? 'var(--warning-ink)' : ''; b.setAttribute('aria-pressed', ui.showFav ? 'true' : 'false'); };
  const b = h('button.btn.sm#c-hist-fav', { onclick: (e) => { ui.showFav = !ui.showFav; paint(e.currentTarget); drawHistory(); } }, '★ favourites only');
  paint(b);
  return b;
}

function historyTable() {
  const own = mineHistory();
  let items = own;
  if (ui.showFav) items = items.filter((x) => x.fav);
  if (ui.filter.trim()) {
    const t = ui.filter.toLowerCase();
    items = items.filter((x) => (x.path + ' ' + x.method + ' ' + (x.body || '')).toLowerCase().includes(t));
  }
  const load = loadHistory;
  const rows = items.slice(0, 300).map((x) => h('tr', {
    style: { cursor: 'pointer' },
    title: 'Load this request into the editor',
    // The star is its own button inside the row; a click on it must not also load the row.
    ...activatable((e) => { if (e.target.closest && e.target.closest('button')) return; load(x); }),
  },
    h('td', h('button.btn.sm.ghost', { title: x.fav ? 'Unstar' : 'Star', style: { padding: '0 4px', color: x.fav ? 'var(--warning-ink)' : 'var(--text-muted)' },
      onclick: async () => { x.fav = x.fav ? 0 : 1; remember(() => idb.putQuery(x)); drawHistory(); } }, x.fav ? '★' : '☆')),
    h('td.muted', { style: { fontSize: '11px', whiteSpace: 'nowrap' }, title: dt(x.ts) }, ago(x.ts)),
    h('td.mono', { style: { fontSize: '11px', fontWeight: 700, color: 'var(--accent)' } }, x.method),
    h('td.mono', { style: { fontSize: '11.5px', maxWidth: '520px', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }, title: x.path + (x.body ? '\n\n' + x.body : '') }, x.path,
      x.body ? h('span.muted', { style: { marginLeft: '6px', fontSize: '10.5px' } }, `+ body ${bytes(x.body.length)}`) : null),
    // The same words and colour as the pill beside Run (core/response-status.js); a starred
    // request that was never sent (saveFav) has no status and says so.
    h('td', x.status ? pill(responseStatus(x).label, responseStatus(x).tone) : pill('saved', 'grey')),
    h('td.muted', { style: { fontSize: '11px', whiteSpace: 'nowrap' } }, x.tookMs ? dur(x.tookMs) : '–'),
    h('td', h('div', { style: { display: 'flex', gap: '4px', justifyContent: 'flex-end' } },
      h('button.btn.sm', { onclick: () => load(x) }, 'Load'),
      h('button.btn.sm', { title: 'Load and run', onclick: async () => { load(x); await run(); } }, 'Run'),
      h('button.btn.sm.ghost', { title: 'Delete', onclick: async () => { remember(() => idb.delQuery(x.id)); history = history.filter((y) => y.id !== x.id); drawHistory(); } }, '×')))));

  // No Cluster column, by design: the console is an evidence page and its history is this
  // cluster's alone (mineHistory), so naming the cluster on every row would say nothing.
  return h('div', { style: { display: 'grid', gap: '6px' } },
    h('div.muted', { style: { fontSize: '11px' } }, `${own.length} saved · ${own.filter((x) => x.fav).length} favourites${items.length !== own.length ? ` · ${items.length} shown` : ''}`),
    rows.length
      ? h('div.tbl-wrap', h('table.tbl', h('thead', h('tr', h('th', ''), h('th', 'When'), h('th', 'Method'), h('th', 'Path'), h('th', 'Status'), h('th', 'Took'), h('th', ''))),
          h('tbody', ...rows)))
      : empty(own.length ? 'No request matches' : 'No saved requests yet'));
}

function snapshotNotice(what) {
  return h('div.banner.warn', { style: { margin: 0 } },
    h('div',
      h('div.ttl', `${what} needs a live connection`),
      h('div', 'You are viewing a snapshot file collected elsewhere, so there is no cluster to query. ',
        'Everything that was collected — cluster health, disk, indices, nodes, snapshots and SLM — is on the other pages.'),
      h('div.sec', { style: { fontSize: '12px', marginTop: '5px' } },
        'To use this page, load clusters.yaml instead (Config-Management › System › Config file › Pick another file) and connect directly.')));
}
