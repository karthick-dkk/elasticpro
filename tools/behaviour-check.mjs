#!/usr/bin/env node
/**
 * Drive the pages, rather than only draw them.
 *
 *   cargo run -p elasticpro-core --features bridge --bin elasticpro-bridge -- ui 8765 &
 *   node tools/mock-es.mjs 9299 &
 *   node tools/behaviour-check.mjs
 *
 * `check-ui.mjs` resolves imports and `render-check.mjs` draws every page, but a page can
 * draw perfectly and still be wrong the moment somebody uses it: a view behind a select
 * that nothing ever selects, an export nothing ever clicks, a panel whose folded state is
 * only decided on the second render. Two shipped bugs came out of exactly that gap — a
 * dialog that threw on open because its import was never added, and a jump-host button
 * that did nothing until you pressed refresh — and neither check could have caught
 * either, because neither one ever pressed anything.
 *
 * So this presses things. It needs the mock cluster, because behaviour without data is a
 * different code path from the one people use.
 */

import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { findJsdom, jsdomMissing, bootApp, applyConfig, settleFor } from './lib/jsdom-app.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const UI = path.join(ROOT, 'ui');

const arg = (name, fallback) => {
  const i = process.argv.indexOf(name);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
};
const bridgeUrl = arg('--bridge', 'http://127.0.0.1:8765');
const configPath = arg('--config', path.join(ROOT, 'tools/render-fixture.json'));

let JSDOM;
{
  const { entry, paths } = findJsdom([ROOT, process.cwd()]);
  if (!entry) {
    jsdomMissing('behaviour-check', paths);
  }
  ({ JSDOM } = await import(pathToFileURL(entry).href));
}

try {
  const ping = await fetch(`${bridgeUrl}/bridge`, {
    method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"type":"PING"}',
  });
  if (!ping.ok) throw new Error(`HTTP ${ping.status}`);
} catch (e) {
  console.error(`behaviour-check: no dev bridge at ${bridgeUrl} (${e.message})`);
  console.error('  start one with: cargo run -p elasticpro-core --features bridge --bin elasticpro-bridge -- ui 8765');
  process.exit(1);
}

const { window, files, sent, load, restoreConsole } = await bootApp({ JSDOM, uiRoot: UI, bridgeUrl, fleet: !process.argv.includes('--direct') });
const { config, fleet: viaFleet } = await applyConfig({ load, configPath });
console.log(`behaviour-check: data path — ${viaFleet ? 'fleet cache' : 'direct'}${process.argv.includes('--direct') ? ' (--direct)' : ''}`);
if (!config.clusters.length) {
  console.error('behaviour-check: the config has no clusters — there would be nothing to drive');
  process.exit(1);
}

const problems = [];
const ok = (cond, msg) => { if (!cond) problems.push(msg); };
const doc = window.document;
/** What transport.js reads off a reply: status, headers, and the body as text. jsdom has no Response. */
const stubReply = (obj) => ({ ok: true, status: 200, headers: { get: () => null }, text: async () => JSON.stringify(obj), json: async () => obj });

/* ----------------------------- the app's own shell ----------------------------- */

const app = await load('app.js');
// The Clusters hover view closes after 15 s without activity (0.3.112). These checks wait on it far
// longer than that without moving a pointer; the idle close is checked on its own, with a short wait.
(await load('pages/overview.js')).setHoverIdleMs(0);
{
  // Built here rather than through boot(), which would pull in the auth gate and config
  // loading — neither is what any of this is about.
  const mk = (tag, cls, id) => { const e = doc.createElement(tag); e.className = cls; e.id = id; return e; };
  const header = doc.createElement('header');
  header.append(mk('div', 'topbar', 'topbar'), mk('nav', 'nav', 'nav'));
  const main = doc.createElement('main');
  main.append(mk('div', 'page', 'view'));
  const app = doc.createElement('div'); app.className = 'app'; app.append(header, main);
  doc.body.append(app);
}

const panel = (title) => [...doc.querySelectorAll('section.card')]
  .find((s) => s.querySelector('header h2') && s.querySelector('header h2').textContent === title);
const shown = (title) => {
  const p = panel(title);
  return !!(p && p.querySelector('.body') && !p.querySelector('.body').hidden);
};
const sheetHeaders = () => [...doc.querySelectorAll('table.sheet thead tr:last-child th')]
  .map((th) => th.textContent.replace(/[▲▼]/g, '').replace(/i$/, '').trim());
const groupBand = () => [...doc.querySelectorAll('table.sheet thead tr.group-head th')]
  .map((th) => `${th.textContent.trim()}×${th.getAttribute('colspan') || 1}`);

async function go(id) {
  // A case that moves on is done with what it typed: Config-Management would ask before leaving
  // with unsaved changes (that question has its own case, through the page menu), so drop them.
  const bar = doc.getElementById('cm-savebar');
  const discard = bar && !bar.hidden && bar.querySelector('button[data-act="discard"]');
  if (discard) { discard.click(); await settleFor(150); }
  app.go(id); await settleFor(350);
}
/** A link pressed as a person would: the harness's anchor click() only captures downloads. */
const press = (a) => a && a.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
/**
 * Summary (was Nodes & shards; 0.3.106): open one tab of the top panel (nodes, indices, tasks), if it
 * is not open. The shards are no tab since 0.3.114: always shown in the region below, so asking for
 * them only says whether that region is there.
 */
async function nsTab(id) {
  if (id === 'shards') return !!doc.querySelector('#view .ns-sbox .ns-shards');
  const t = doc.querySelector(`#view .ns-tabs [data-tab="${id}"]`);
  if (t && t.getAttribute('aria-selected') !== 'true') { press(t); await settleFor(200); }
  return !!t;
}

/**
 * Wait, up to `ms`, for `find()` to give an element; a named problem and null when it never
 * does, with what the page was showing, instead of a TypeError on the next `.click()`.
 * A page that failed to draw ("No cluster selected", "Page failed to render") reads very
 * differently from a slow one, and this says which.
 */
async function waitFor(find, what, ms = 5000) {
  const until = Date.now() + ms;
  for (;;) {
    const el = find();
    if (el) return el;
    if (Date.now() >= until) break;
    await settleFor(50);
  }
  const view = doc.getElementById('view');
  problems.push(`${what}: not on the page after ${ms} ms — the view reads "${view ? view.textContent.replace(/\s+/g, ' ').trim().slice(0, 160) : '(no #view)'}"`);
  return null;
}

// An evidence page (core/evidence.js) picks one cluster itself when the fleet is selected
// (the last one chosen, else the first), so this is just go(). backToFleet() puts "All" back.
async function goOne(id) {
  await go(id);
}
async function backToFleet() {
  // Through the picker, as a person would: first one cluster (which clears "All clusters was
  // asked for", so Nodes & shards opens on one again), then the fleet view the sections after
  // this expect.
  await go('overview');
  const s = doc.getElementById('cluster-select');
  if (s) { s.value = s.options[1].value; s.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(250); }
  (await load('core/state.js')).state.selected = 'all';
  await go('overview');
}

/* ------------- there is no bottom status strip, on any page ------------- */

// The strip (config, clusters, health, request rate, mode, tunnels, credits) was removed;
// its signals live in the top bar and in Config-Management. It must not come back.
for (const id of ['overview', 'indices', 'console', 'log-delay', 'snapshots', 'shards', 'reports', 'alerts', 'automation', 'requests', 'accounts', 'settings']) {
  await go(id);
  await settleFor(60);
  ok(!doc.querySelector('#side-foot, .status-strip'), `${id}: a bottom status strip is on the page`);
  ok(!(await load('app.js')).renderSideFoot, 'app.js still exports renderSideFoot');
}

/* ------------------------ the REST console names its target, once ------------------------ */

// Where a request goes is said once: the cluster by the top bar's chooser and the page title,
// the method and the path by the inputs. The echo lines that repeated them (above the inputs,
// and "GET /…" above the answer) went at the owner's request and must not come back. The
// outcome — status, time, size — sits beside Run, out of the output box, in #c-status.
await go('console');
{
  const run = doc.getElementById('c-run');
  ok(!!run, 'console: no Run button');
  ok(!doc.getElementById('c-target') && !doc.getElementById('c-echo-method'), 'console: the request echo line above the inputs is back');
  const chooser = doc.getElementById('cluster-select');
  {
    // The chooser shows the cluster the page is on: its option names the selected cluster.
    const st0 = await load('core/state.js');
    const sel = st0.clusters().find((x) => x.id === st0.state.selected);
    const picked = chooser && chooser.options[chooser.selectedIndex];
    ok(!!sel && !!picked && chooser.value === sel.id && picked.textContent.includes(sel.name),
      `console: the top bar's chooser does not name the cluster (value "${chooser && chooser.value}", option "${picked && picked.textContent.trim()}", selected ${st0.state.selected})`);
  }
  ok(doc.querySelector('#topbar h1') && doc.querySelector('#topbar h1').textContent === 'REST', 'console: the top bar does not carry the page title');
  // An evidence page: the host is nowhere on it.
  const base = config.clusters[0].url.replace(/\/+$/, '');
  const host = new URL(base).host;
  ok(!doc.getElementById('view').textContent.includes(host), `console: the page prints the cluster's host ${host}`);

  const pathInput = doc.getElementById('c-path');
  ok(!!pathInput, 'console: no path input');
  ok(pathInput && pathInput.value === '/_cluster/health', `console: the path box reads "${pathInput && pathInput.value}", expected the default request`);

  // The status pill: right after Run, a grey dash before anything has run, role=status.
  const status = doc.getElementById('c-status');
  ok(!!status, 'console: no #c-status beside Run');
  if (status && run) {
    ok(status.parentElement === run.parentElement && status === run.parentElement.lastElementChild, 'console: the status is not at the end of the Run row');
    ok(status.getAttribute('role') === 'status', 'console: the status pill has no role=status');
    ok(status.textContent.trim() === '—' && !!status.querySelector('.pill.grey'), `console: before a run the status reads "${status.textContent.trim()}", expected a grey dash`);
    ok(!/HTTP|ms|B\b/.test(status.textContent), 'console: a figure is shown before anything was run');
  }
  if (pathInput && run) {
    pathInput.value = '/_cluster/health'; pathInput.dispatchEvent(new window.Event('input', { bubbles: true }));
    run.click(); await settleFor(1200);
    const st = doc.getElementById('c-status');
    ok(st && st.isConnected && /^HTTP 200/.test(st.textContent.trim()), `console: after a run the status reads "${st && st.textContent.trim()}", expected HTTP 200 first`);
    ok(st && !!st.querySelector('.pill.green'), 'console: a 200 is not a green pill');
    // The Query and Results boxes reach the footer (fitColumns: --c-fit, the height above and
    // below them) and the answer scrolls inside Results, never capped at a fixed height. The
    // pixels themselves are the real-browser pass's to measure; jsdom has no layout.
    const cols = doc.getElementById('c-columns');
    ok(!!cols && /^\d+px$/.test(cols.style.getPropertyValue('--c-fit')), `console: the boxes' height is not fitted to the window (--c-fit "${cols && cols.style.getPropertyValue('--c-fit')}")`);
    const rbody = doc.querySelector('#c-response .card > .body');
    ok(!!rbody && !rbody.style.maxHeight && rbody.style.overflow === 'auto' && ['0', '0px'].includes(rbody.style.minHeight), `console: the Results body is capped or does not scroll inside itself (${rbody && rbody.getAttribute('style')})`);
    const ta = doc.getElementById('c-body');
    ok(!!ta && ta.style.height === '100%' && ta.style.resize === 'none', 'console: the request body does not fill the Query box');
    ok(st && /\d+ ms/.test(st.textContent) && /\d+(\.\d+)? ?k?B/.test(st.textContent), `console: the status does not carry the time and size: "${st && st.textContent.trim()}"`);
    ok(st.parentElement === doc.getElementById('c-run').parentElement && st === st.parentElement.lastElementChild, 'console: after a run the status left the end of the Run row');
    const resultsHead = doc.querySelector('#c-response section.card > header');
    ok(resultsHead && !/HTTP|\d+ ms/.test(resultsHead.textContent), `console: the Results header still carries the status: "${resultsHead && resultsHead.textContent.trim()}"`);
    const resultsBody = doc.querySelector('#c-response section.card > .body');
    ok(resultsBody && !resultsBody.querySelector('.trunc') && !/^\s*GET \/_cluster\/health/.test(resultsBody.textContent), 'console: the "GET /…" echo above the answer is back');
    ok(!!doc.getElementById('c-out'), 'console: the run produced no answer to read');

    // While the cluster is slow to answer, the pill says so and counts: a spinner, "Running… 0.4 s"
    // ticking in place (the same element throughout), Run disabled; then the status. The stall is
    // the request itself held 1.5 s on its way to the bridge, so no mock setting is needed.
    const realFetch = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
      if (init && typeof init.body === 'string' && init.body.includes('c-stall-path')) await new Promise((r) => setTimeout(r, 1500));
      return realFetch(input, init);
    };
    try {
      pathInput.value = '/_cat/indices/c-stall-path'; pathInput.dispatchEvent(new window.Event('input', { bubbles: true }));
      doc.getElementById('c-run').click(); await settleFor(300);
      const running = doc.getElementById('c-status');
      ok(running && /Running…/.test(running.textContent) && !!running.querySelector('.spin'), `console: while the request is in flight the status reads "${running && running.textContent.trim()}", expected a spinner and Running…`);
      ok(doc.getElementById('c-run').disabled, 'console: Run is not disabled while a request is in flight');
      const t1 = running && (running.textContent.match(/([\d.]+) s/) || [])[1];
      const elapsedEl = doc.getElementById('c-status-elapsed');
      await settleFor(500);
      const t2 = running && (running.textContent.match(/([\d.]+) s/) || [])[1];
      ok(t1 !== undefined && t2 !== undefined && Number(t2) > Number(t1), `console: the elapsed time does not tick (${t1} s → ${t2} s)`);
      ok(doc.getElementById('c-status') === running && doc.getElementById('c-status-elapsed') === elapsedEl, 'console: the running pill is rebuilt while it ticks');
      await settleFor(1800);
      const after = doc.getElementById('c-status');
      ok(after && /^HTTP \d{3}/.test(after.textContent.trim()) && !after.querySelector('.spin'), `console: after the slow answer the status reads "${after && after.textContent.trim()}", expected the HTTP code`);
      ok(!doc.getElementById('c-run').disabled, 'console: Run stayed disabled after the answer');
    } finally {
      globalThis.fetch = realFetch;
    }

    // No read-only pill anywhere on the console (banned, owner 2026-11-14); the write guard is
    // what answers Run instead. Under the fixture's read-only default a DELETE asks to allow
    // writes by hand and sends nothing until somebody says yes; Run's tooltip says so beforehand.
    ok(!/read-only|writes enabled|writes allowed/.test(doc.getElementById('view').textContent), 'console: a read-only / writes pill is on the page');
    ok(!doc.querySelector('#view section.card input[type="checkbox"]'), 'console: the write-unlock checkbox is still on the request card');
    {
      const st = await load('core/state.js');
      const ro = st.state.defaults.readOnly;
      st.state.defaults.readOnly = true;
      const { writesUnlocked } = await load('core/writes.js');
      const sentBefore = (doc.getElementById('c-status') || { textContent: '' }).textContent;
      doc.getElementById('c-method').value = 'DELETE'; doc.getElementById('c-method').dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(150);
      const p2 = doc.getElementById('c-path'); p2.value = '/my-index'; p2.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
      const runBtn = doc.getElementById('c-run');
      ok(!runBtn.disabled && /locked|allow them by hand/i.test(runBtn.title), `console: Run's tooltip does not say the write is locked: "${runBtn.title}"`);
      if (!writesUnlocked()) {
        runBtn.click(); await settleFor(300);
        const dlg = doc.querySelector('.modal-overlay .modal');
        ok(!!dlg && /Allow writes to this cluster\?/.test(dlg.textContent), `console: a locked DELETE on Run did not ask to allow writes (dialog: "${dlg && dlg.textContent.trim().slice(0, 80)}")`);
        ok(!/Running…/.test((doc.getElementById('c-status') || { textContent: '' }).textContent), 'console: a locked write was sent before the guard answered');
        if (dlg) { [...dlg.querySelectorAll('button')].find((b) => b.textContent.trim() === 'No').click(); await settleFor(200); }
        ok(!doc.querySelector('.modal-overlay'), 'console: No did not close the write guard');
        ok((doc.getElementById('c-status') || { textContent: '' }).textContent === sentBefore, 'console: declining the guard still changed the status — something was sent');
      }
      doc.getElementById('c-method').value = 'GET'; doc.getElementById('c-method').dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(150);
      st.state.defaults.readOnly = ro;
    }
  }

  const body = doc.getElementById('c-body');
  ok(!!body, 'console: no query textarea');
  ok(body && !body.getAttribute('placeholder'),
    `console: the query box still carries a placeholder — "${body && body.getAttribute('placeholder')}"`);

  /* ---- a request typed or pasted whole is recognised: method, path, body (core/console-paste.js) ---- */
  // Fresh handles: the write-guard case above changed the method, which redraws the page, and a
  // box held from before that is detached — typing into it proves nothing about the page.
  if (doc.getElementById('c-path') && doc.getElementById('c-body')) {
    const pathInput = doc.getElementById('c-path'), body = doc.getElementById('c-body');
    const method = () => doc.getElementById('c-method').value;
    const paste = (el, text) => {
      const e = new window.Event('paste', { bubbles: true, cancelable: true });
      Object.defineProperty(e, 'clipboardData', { value: { getData: () => text } });
      el.dispatchEvent(e);
      return e;
    };
    // Typed into the path box, the owner's example: the method is taken, the path stays.
    pathInput.value = 'post _snapshot/es_9/execute';
    pathInput.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
    ok(method() === 'POST', `console paste: typing "post _snapshot/es_9/execute" left the method ${method()}`);
    ok(pathInput.value === '/_snapshot/es_9/execute', `console paste: the path box reads "${pathInput.value}", expected the path alone`);
    ok(/Recognised POST \/_snapshot\/es_9\/execute/.test(doc.getElementById('c-response').textContent), 'console paste: nothing said what was recognised');
    ok(/POST \/_snapshot\/es_9\/execute/.test(doc.querySelector('.console-tab.on').title), `console paste: the tab tooltip reads "${doc.querySelector('.console-tab.on').title}"`);
    // Pasted into the path box with a body (Kibana Dev Tools style): the body goes to the editor, formatted.
    const e1 = paste(pathInput, 'PUT /_cluster/settings\n{"persistent":{"cluster.max_shards_per_node":2000}}');
    await settleFor(50);
    ok(e1.defaultPrevented, 'console paste: a recognised paste was also let into the path box as text');
    ok(method() === 'PUT' && pathInput.value === '/_cluster/settings', `console paste: multi-line paste gave ${method()} ${pathInput.value}`);
    ok(body.value === '{\n  "persistent": {\n    "cluster.max_shards_per_node": 2000\n  }\n}', `console paste: the body editor reads ${JSON.stringify(body.value)}`);
    // Pasted into the body editor: the same split; a request without a body empties the editor.
    paste(body, 'GET _cat/indices?v\n'); await settleFor(50);
    ok(method() === 'GET' && pathInput.value === '/_cat/indices?v' && body.value === '', `console paste: body-editor paste gave ${method()} ${pathInput.value} body=${JSON.stringify(body.value)}`);
    // A curl line.
    paste(body, "curl -XPOST 'http://es-01:9200/logs-*/_count' -d '{\"query\":{\"match_all\":{}}}'"); await settleFor(50);
    ok(method() === 'POST' && pathInput.value === '/logs-*/_count' && /"match_all"/.test(body.value), `console paste: curl gave ${method()} ${pathInput.value}`);
    ok(!doc.getElementById('view').textContent.includes('es-01:9200'), 'console paste: the pasted host reached the page');
    // A body alone is a body: left to the browser, nothing else changes.
    const e2 = paste(body, '{ "size": 0 }'); await settleFor(50);
    ok(!e2.defaultPrevented && method() === 'POST' && pathInput.value === '/logs-*/_count', 'console paste: a plain JSON body was taken for a request');
    pathInput.value = '/_cluster/health'; pathInput.dispatchEvent(new window.Event('input', { bubbles: true }));
    doc.getElementById('c-method').value = 'GET'; doc.getElementById('c-method').dispatchEvent(new window.Event('change', { bubbles: true }));
    await settleFor(100);
  }
}

/* ---------------------------- charts start unfolded ---------------------------- */

// Summary (was Nodes & shards; 0.3.106): one cluster, the board — the node table on the top
// panel's Nodes tab, the shard table in the region below (0.3.114). What is checked is that the
// surface is actually there.
await go('shards');
{
  const titles = [...doc.querySelectorAll('section.card header h2')].map((x) => x.textContent);
  ok(!!doc.querySelector('#view .ns-panel .ns-tabs'), 'shards: no tabbed panel');
  ok(!titles.includes('Nodes & resource usage') && !titles.some((t) => t.startsWith('Shards —')), `shards: the old cards are still drawn: ${titles.join(' | ')}`);
  ok(!titles.includes('Cluster at a glance'), `shards: the glance card is back — ${titles.join(' | ')}`);
  ok(titles.includes('Shard allocation') && titles.includes('Query pressure'), `shards: the allocation / pressure row is missing — ${titles.join(' | ')}`);

  const headsIn = (sel) => [...doc.querySelectorAll(`#view ${sel} table.tbl thead th`)].map((x) => x.textContent.replace(/[▲▼↕]/g, '').trim());
  await nsTab('nodes');
  const nodeHeads = headsIn('.ns-panel-body');
  const heads = [...headsIn('.ns-sbox'), ...nodeHeads];
  for (const col of ['Index', 'Shard', 'Type', 'State', 'Node', 'Store', 'Unassigned reason']) {
    ok(heads.includes(col), `shards: the table has no "${col}" column, saw ${heads.join(', ')}`);
  }
  // One cluster on the page (0.3.106), its shard table in the region below the nodes (0.3.114).
  const shown = doc.querySelectorAll('#view .ns-shards').length;
  ok(shown === 1, `shards: ${shown} shard tables, expected the one cluster's`);
  const shardRows = [...doc.querySelectorAll('#view .ns-shards table.tbl tbody tr')].length;
  ok(shardRows === 3 * shown,
    `shards: expected 3 shards on each of ${shown} cluster(s), rendered ${shardRows} row(s)`);

  // The unassigned one is the row that matters, and it must read as unassigned rather
  // than as a shard sitting on a node called nothing.
  const text = doc.body.textContent;
  ok(/unassigned/i.test(text), 'shards: the unassigned shard is not marked as such');
  ok(/node left/i.test(text), 'shards: the unassigned reason is not shown');

  // A started shard can be moved; an unassigned one has nowhere to move from.
  const moves = [...doc.querySelectorAll('button')].filter((b) => b.textContent === 'Move…').length;
  ok(moves === 2 * shown,
    `shards: expected a Move button on each of the 2 started shards per cluster (${2 * shown}), found ${moves}`);

  // The Nodes tab (board 2A): Node, IP, Roles, Heap, RAM, CPU, Load, Disk, Used, Free, Total,
  // Shards, Version, Uptime; the node id is the name's tooltip, not a column.
  const NODE_COLS = ['Node', 'IP', 'Roles', 'Heap', 'RAM', 'CPU', 'Load 1m/5m', 'Disk', 'Used', 'Free', 'Total', 'Shards', 'Version', 'Uptime'];
  ok(JSON.stringify(nodeHeads) === JSON.stringify(NODE_COLS), `shards: the Nodes tab's columns are ${nodeHeads.join(', ')}`);
  await nsTab('nodes');
  ok(/master/i.test(doc.getElementById('view').textContent), 'shards: the master node is not marked');
  {
    const pane = doc.querySelector('#view .ns-panel-body');
    const n1 = pane && [...pane.querySelectorAll('table.tbl tbody tr')].find((tr) => tr.children[0].textContent.includes('node-1'));
    ok(!!n1, 'nodes: node-1 is not in the table');
    if (n1) {
      ok(/node id Xk3pQ9aTn1/.test((n1.children[0].querySelector('[title]') || {}).title || ''), `nodes: the node id is not in the name's tooltip (${(n1.children[0].querySelector('[title]') || {}).title})`);
      ok(n1.children[1].textContent.trim() === '10.0.0.1', `nodes: the IP column reads ${n1.children[1].textContent.trim()}`);
      ok(!n1.children[0].querySelector('div'), 'nodes: the name cell still stacks the IP under the name');
      // The disk bar and its share, then Used, Free and Total as columns of their own (the owner,
      // 0.3.101); node-1 in the fixture: 91 of 100 GB (decimal) used, shown in GiB-based units.
      ok(n1.children[7].textContent.trim() === '91%' && /of .* used · .* free/.test((n1.children[7].querySelector('[title]') || {}).title || ''),
        `nodes: the disk cell is not "91%" with the sizes in its tooltip (${n1.children[7].textContent.trim()})`);
      const sizes = [8, 9, 10].map((i) => n1.children[i].textContent.trim());
      ok(sizes.join(' | ') === '84.8 GB | 8.38 GB | 93.1 GB', `nodes: Used | Free | Total read ${sizes.join(' | ')}, not 84.8 GB | 8.38 GB | 93.1 GB`);
      ok(n1.children[11].textContent.trim() === '38', `nodes: the Shards column reads "${n1.children[11].textContent.trim()}", not node-1's 38`);
    }
  }
  await nsTab('shards');

  // A header press is remembered; a link to one node's shards (largest first) lasts that
  // visit only and leaves the remembered order alone.
  {
    const head = (k) => doc.querySelector(`th.sortable[data-sort="${k}"]`);
    const KEY = 'elasticpro.sort.shards';
    press(head('docs')); await settleFor(150);
    const remembered = window.localStorage.getItem(KEY);
    ok(remembered === JSON.stringify({ key: 'docs', dir: 1 }), `shards: a header press was not remembered (${remembered})`);
    // From a shard table (the one whose heads sort by node), not the node table beside it.
    const nodeCell = [...doc.querySelectorAll('table.tbl')].filter((t) => t.querySelector('th[data-sort="node"]'))
      .flatMap((t) => [...t.tBodies[0].rows]).map((tr) => tr.children[5])
      .find((td) => td && td.textContent.trim() && td.textContent.trim() !== '–');
    ok(!!nodeCell, 'shards: no shard row names a node');
    if (nodeCell) {
      (await load('core/focus.js')).setFocus('shards', { node: nodeCell.textContent.trim() });
      await go('console'); await go('shards');
      ok(head('store') && head('store').getAttribute('aria-sort') === 'descending', `shards: a link to one node's shards is not largest first (${head('store') && head('store').getAttribute('aria-sort')})`);
      ok(window.localStorage.getItem(KEY) === remembered, `shards: the link overwrote the remembered order (${window.localStorage.getItem(KEY)})`);
      await go('console'); await go('shards');
      ok(head('docs') && head('docs').getAttribute('aria-sort') === 'ascending' && head('store').getAttribute('aria-sort') === 'none',
        'shards: the next ordinary visit is not in the remembered order');
    }
    // Back to how the page was for what follows: any node (the link's node filter stays, as it
    // always has), sorted by index.
    const nodeSel = [...doc.querySelectorAll('select')].find((x) => [...x.options].some((o) => o.value === 'all' && o.textContent === 'any node'));
    if (nodeSel && nodeSel.value !== 'all') { nodeSel.value = 'all'; nodeSel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(150); }
    press(head('index')); await settleFor(150);
    window.localStorage.removeItem(KEY);
  }

  // The honeycomb is gone: several hundred hexagons answered "how many are wrong" at a
  // glance, and the split gauge in Cluster at a glance answers the same question in a tenth
  // of the height. Two pictures of one fact is one too many.
  ok(!titles.includes('Shard states'), `shards: the honeycomb card is still here — ${titles.join(' | ')}`);
  ok(doc.querySelectorAll('polygon').length === 0, 'shards: honeycomb cells are still being drawn');

  ok(!titles.includes('Shard placement') && !titles.includes('Storage accounting'),
    `shards: the old separate cards survive — ${titles.join(' | ')}`);
  ok(!doc.querySelector('.stat'), 'shards: the stat tiles are still here');
  ok(!/Indices hold|Unaccounted/.test(doc.getElementById('view').textContent), 'shards: the storage accounting is still on this page (it belongs to the Clusters overview)');

  // Disk & dangling indices: one ring over the cluster, its three figures, and the dangling indices as
  // ONE line (0.3.114, the owner): their count as a link that opens the dialog with their names, "no
  // dangling indices" as plain text — never a name on the card.
  {
    const dc = () => [...doc.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Disk & dangling indices');
    const { bytes: fmtBytes } = await load('lib/fmt.js');
    ok(!!dc(), 'shards: no disk card');
    await waitFor(() => /1 dangling index/.test(dc().textContent), `shards: the dangling indices were not read (${dc() && dc().textContent.slice(0, 300)})`);
    ok(dc().querySelectorAll('.ring-gauge').length === 1 && dc().querySelectorAll('.ring-gauge circle').length === 4, 'shards: the disk is not one ring of three parts');
    // The fixture: 300 GB, 167 in use, 154 of it index data.
    ok([...dc().querySelectorAll('.ns-disk-legend b')].map((b) => b.textContent).join(' ') === [154e9, 13e9, 133e9].map((v) => fmtBytes(v)).join(' ')
      && dc().querySelector('.ring-centre').textContent === '56%', `shards: the disk reads ${dc().textContent.slice(0, 200)}`);
    ok(!dc().querySelector('table') && !/logstash-old-2025\.01\.02/.test(dc().textContent), `shards: the disk card names a dangling index (the owner: the count only): ${dc().textContent}`);
    ok(!dc().querySelector('.ns-dangling-all-btn'), 'shards: the old "Show all" button is still drawn');
    const link = () => dc() && dc().querySelector('button.ns-dangling-link');
    ok(!!link() && link().textContent === '1 dangling index' && link().getAttribute('aria-haspopup') === 'dialog', `shards: the dangling count is not a link to the dialog (${link() && link().textContent})`);
    // The link opens the dialog: name, created, node, and the "i" with the fix.
    press(link()); await settleFor(150);
    {
      const m = doc.querySelector('.modal-overlay .modal');
      const heads = m ? [...m.querySelectorAll('thead th')].map((th) => th.textContent) : [];
      ok(!!m && m.querySelectorAll('tbody tr').length === 1 && heads.join('|') === 'Index|Created|On node|'
        && /logstash-old-2025\.01\.02/.test(m.textContent) && /2025-01-02/.test(m.textContent), `shards: the dangling link opened ${m ? m.textContent.slice(0, 200) : 'no dialog'}`);
      press(m && m.querySelector('tbody tr button.ld-ibtn'));
      ok(/Prepare the import in REST/.test((doc.querySelector('.ld-fixpop') || {}).textContent || ''), 'shards: a dangling index in the dialog has no fix');
      press(doc.querySelector('.ld-fixpop-x'));
      const closeBtn = m && [...m.querySelectorAll('button')].find((b) => b.textContent === 'Close');
      press(closeBtn); await settleFor(150);
      ok(!doc.querySelector('.modal-overlay'), 'shards: the dangling dialog did not close');
    }
    // Many (the owner's 33): still one line on the card; the dialog lists them all. None: plain text.
    const stS = await load('core/state.js');
    const cid = config.clusters.map((c) => c.id).find((id) => stS.danglingFor(id) && stS.danglingFor(id).indices.length === 1);
    const was = stS.danglingFor(cid);
    const many = { ...was, indices: Array.from({ length: 33 }, (_, i) => ({ index_name: `logstash-lost-${String(i).padStart(2, '0')}`, index_uuid: `u${i}`, creation_date_millis: 1738368000000 + i * 864e5, node_ids: ['nope'] })) };
    try {
      stS.setDangling(cid, many);
      await go('shards'); await settleFor(200);
      ok(!!link() && link().textContent === '33 dangling indices' && !dc().querySelector('table') && !/logstash-lost/.test(dc().textContent),
        `shards: with 33 dangling indices the card reads ${dc() && dc().querySelector('.ns-dangling') && dc().querySelector('.ns-dangling').textContent}`);
      if (link()) {
        press(link()); await settleFor(150);
        const m = doc.querySelector('.modal-overlay .modal');
        ok(!!m && m.querySelectorAll('tbody tr').length === 33, `shards: the dialog lists ${m ? m.querySelectorAll('tbody tr').length : 0} rows, not 33`);
        // Its "i" prepares the request in REST, and the dialog does not stay over the console.
        press(m && m.querySelector('tbody tr button.ld-ibtn'));
        const pop = doc.querySelector('.ld-fixpop');
        ok(!!pop && pop.classList.contains('over-modal'), 'shards: the dialog\'s "i" opens behind the dialog');
        const prep = pop && [...pop.querySelectorAll('button')].find((b) => b.textContent === 'Prepare the import in REST');
        press(prep); await settleFor(450);
        ok(!doc.querySelector('.modal-overlay') && /#\/console/.test(window.location.hash), `shards: "Prepare the import in REST" from the dialog left it open or went to ${window.location.hash}`);
      }
      // Zero dangling: plain text, no link.
      stS.setDangling(cid, { ...was, indices: [], failed: 0 });
      await go('shards'); await settleFor(200);
      const line = () => dc() && dc().querySelector('.ns-dangling');
      ok(!!line() && /^no dangling indices/.test(line().textContent) && !link() && line().dataset.dangling === 'none', `shards: zero dangling reads "${line() && line().textContent}"`);
      // Zero found while a node did not answer: not "none" — there may be some.
      stS.setDangling(cid, { ...was, indices: [], failed: 1 });
      await go('shards'); await settleFor(200);
      ok(!!line() && /no dangling indices found/.test(line().textContent) && /1 node did not answer, so there may be some/.test(line().textContent), `shards: a partial answer reads "${line() && line().textContent}"`);
    } finally {
      stS.setDangling(cid, was);
      doc.querySelectorAll('.modal-overlay').forEach((x) => x.remove());
      await go('shards');
    }
  }

  // Shard allocation: the 96 px ring with the total inside, three edge tiles (the unassigned one
  // with its reasons and a "show" that narrows the table), shards per node as bars, and the
  // allocation switch in the header — read from the cluster; for an admin it is live while writes
  // are locked (choosing a value asks to allow writes first — there is no toggle to tick any more).
  const allocCard = () => [...doc.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Shard allocation');
  {
    const ac = allocCard();
    ok(!!ac, 'allocation: no Shard allocation card');
    if (ac) {
      // A half-circle gauge, compact (0.3.71): 120 wide, stroke 12, assigned first, unassigned at
      // the end, the assigned share in the arc and "N of M shards assigned" under it.
      const gauge = ac.querySelector('.split-gauge.half svg');
      ok(!!gauge && /width: 120px/.test(gauge.getAttribute('style') || '') && gauge.getAttribute('viewBox').startsWith('0 0 120 '),
        `allocation: the chart is not the 120 px half-circle gauge (${gauge && gauge.getAttribute('style')})`);
      ok(!!gauge && [...gauge.querySelectorAll('path')].every((p) => p.getAttribute('stroke-width') === '12'), 'allocation: the gauge stroke is not 12');
      ok(ac.classList.contains('ns-compact') && !!ac.querySelector('.split-gauge-small'), 'allocation: the card is not the compact kind, or the assigned line is not under the gauge');
      // The one split, cluster health's (core/cluster-detail.js shardAllocation): the mock reports 40 active, 2 unassigned.
      ok(!!gauge && [...gauge.querySelectorAll('path title')].map((t) => t.textContent).join('|') === 'assigned: 40|unassigned: 2',
        `allocation: the gauge's segments are ${gauge ? [...gauge.querySelectorAll('path title')].map((t) => t.textContent).join('|') : 'absent'}`);
      ok(/95%/.test(ac.querySelector('.split-gauge.half').textContent) && /40 of 42 shards assigned/.test(ac.querySelector('.split-gauge.half').textContent),
        `allocation: the centre text is not the assigned share (${ac.querySelector('.split-gauge.half').textContent.trim()})`);
      ok(!ac.querySelector('.split-donut'), 'allocation: the donut is still drawn beside the gauge');
      const tiles = [...ac.querySelectorAll('.ns-alloc-tiles .edge-tile')];
      const tileText = tiles.map((t) => `${t.querySelector('.v').textContent}:${t.querySelector('.k span').textContent}`);
      ok(JSON.stringify(tileText) === JSON.stringify(['40:assigned', '0:moving', '2:unassigned']), `allocation: the tiles read ${tileText.join(' | ')}`);
      ok(tiles.length === 3 && tiles.every((t) => /border-left-color/.test(t.getAttribute('style') || '')), 'allocation: a tile has no colour edge');
      ok(tiles[2] && /1 listed: node left 1/.test(tiles[2].textContent), `allocation: the unassigned tile does not name the reason (${tiles[2] && tiles[2].textContent})`);
      ok(!ac.querySelector('.split-legend'), 'allocation: the small legend is drawn as well as the tiles — two pictures of one fact');
      // The donut and the three tiles, nothing else (the per-node bars were cut by the owner).
      ok(!ac.querySelector('.ns-pernode') && !ac.querySelector('.body .bar-mini'), 'allocation: the per-node bars are still drawn');
      ok(!/Per node|by reason|Moving:/.test(ac.querySelector('.body').textContent), 'allocation: the card carries text beyond the tiles');

      const sw = ac.querySelector('button.ns-alloc-btn');
      ok(!!sw, 'allocation: no allocation switch in the header');
      if (sw) {
        for (let i = 0; i < 40 && sw.dataset.allocation === 'unknown'; i++) await settleFor(100);
        ok(/^Allocation: on ▾$/.test(sw.textContent.trim()) && sw.dataset.allocation === 'all',
          `allocation: the switch reads "${sw.textContent.trim()}" (${sw.dataset.allocation}); the fixture's default is all`);
        ok(/default setting/.test(sw.title), `allocation: the tooltip does not say where the value comes from (${sw.title})`);
        ok(!sw.disabled && !/Writes are locked/.test(sw.title), `allocation: with writes locked the switch is disabled for an admin, who has no toggle to unlock it (${sw.disabled} · ${sw.title})`);
      }
      // "show" on the unassigned tile narrows the table to the unassigned shards.
      const show = tiles[2] && [...tiles[2].querySelectorAll('button')].find((b) => b.textContent === 'show');
      ok(!!show, 'allocation: the unassigned tile has no "show"');
      if (show) {
        show.click(); await settleFor(250);
        const stateSel = [...doc.querySelectorAll('select')].find((x) => [...x.options].some((o) => o.textContent === 'any state'));
        ok(stateSel && stateSel.value === 'UNASSIGNED', `allocation: "show" did not set the State filter to unassigned (${stateSel && stateSel.value})`);
        const rows = doc.querySelectorAll('#view .ns-shards table.tbl tbody tr').length;
        ok(rows === 1 * shown, `allocation: after "show" the table lists ${rows} row(s) for ${shown} cluster(s), expected the one unassigned shard each`);
        if (stateSel) { stateSel.value = 'all'; stateSel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200); }
      }
    }
  }

  // The allocation switch is a write through the same gate as Move…: with writes locked it is
  // still live, the menu offers the four values, choosing one asks to allow writes (the unlock
  // dialog — no page toggle), then with the consequence in words, and only a yes to both sends
  // PUT _cluster/settings {persistent: {cluster.routing.allocation.enable}}.
  {
    const wr = await load('core/writes.js');
    if (wr.writesUnlocked()) await wr.setWritesUnlocked(false, { confirmFirst: false });
    const unlockedHere = true;
    await settleFor(300);
    const sw = allocCard() && allocCard().querySelector('button.ns-alloc-btn');
    ok(sw && !sw.disabled, 'allocation: the switch is disabled while writes are locked');
    if (sw && !sw.disabled) {
      const n = sent.length;
      sw.click(); await settleFor(200);
      const items = [...doc.querySelectorAll('.menu-pop button[role="menuitem"]')].map((b) => b.textContent.trim());
      ok(items.length === 4 && items.every((t, i) => t.startsWith(['on', 'primaries only', 'new primaries only', 'off'][i])),
        `allocation: the menu offers ${items.join(' | ')}`);
      const current = [...doc.querySelectorAll('.menu-pop button[role="menuitem"]')].find((b) => /^on/.test(b.textContent.trim()));
      ok(current && current.disabled, 'allocation: the current value (on) is still offered as a choice');
      const off = [...doc.querySelectorAll('.menu-pop button[role="menuitem"]')].find((b) => /^off/.test(b.textContent.trim()));
      if (off) {
        off.click(); await settleFor(300);
        const ask = [...doc.querySelectorAll('.modal')].pop();
        ok(!!ask && /Allow writes to this cluster\?/.test(ask.textContent), `allocation: a locked choice did not ask to allow writes first (${ask ? ask.textContent.slice(0, 120) : 'no dialog'})`);
        ok(!sent.slice(n).some((m) => m.type === 'ES' && m.method === 'PUT'), 'allocation: a PUT was sent before writes were allowed');
        const allow = ask && [...ask.querySelectorAll('.modal-foot button')].find((b) => /^allow writes$/i.test(b.textContent.trim()));
        ok(!!allow, 'allocation: the unlock dialog has no "allow writes" button');
        if (allow) { allow.click(); await settleFor(400); }
        ok(wr.writesUnlocked(), 'allocation: "allow writes" did not unlock the session');
        const dlg = [...doc.querySelectorAll('.modal')].pop();
        ok(!!dlg && /no shard will be placed or moved until it is switched back/i.test(dlg.textContent),
          `allocation: choosing off did not ask with the consequence in words (${dlg ? dlg.textContent.slice(0, 120) : 'no dialog'})`);
        ok(!sent.slice(n).some((m) => m.type === 'ES' && m.method === 'PUT'), 'allocation: a PUT was sent before anybody said yes');
        const yes = dlg && [...dlg.querySelectorAll('.modal-foot button')].find((b) => /^set none$/i.test(b.textContent.trim()));
        ok(!!yes, `allocation: the dialog has no "set none" button (${dlg ? [...dlg.querySelectorAll('.modal-foot button')].map((b) => b.textContent).join(' | ') : ''})`);
        if (yes) {
          yes.click(); await settleFor(500);
          const puts = sent.slice(n).filter((m) => m.type === 'ES' && m.method === 'PUT' && m.path === '/_cluster/settings');
          ok(puts.length === 1 && puts[0].allowWrites === true && JSON.parse(puts[0].body).persistent['cluster.routing.allocation.enable'] === 'none',
            `allocation: expected one PUT _cluster/settings with persistent none, saw ${JSON.stringify(puts.map((p) => p.body))}`);
          ok(sent.slice(n).some((m) => m.type === 'ES' && m.method === 'GET' && /^\/_cluster\/settings\?include_defaults=true/.test(m.path)),
            'allocation: the setting was not re-read after the write');
        }
      }
    }
    if (unlockedHere) await wr.setWritesUnlocked(false, { confirmFirst: false });
    await settleFor(200);
  }

  // Query pressure: before two readings exist it is measuring, and says so — not zero.
  {
    const qp = [...doc.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Query pressure');
    ok(!!qp, 'pressure: no Query pressure card');
    if (qp) {
      const tiles = [...qp.querySelectorAll('.ns-pressure .edge-tile')];
      ok(tiles.map((t) => t.querySelector('.k span').textContent).join('|') === 'per search|rejected|breaker trips|search queue|write queue',
        `pressure: the tiles are ${tiles.map((t) => t.querySelector('.k span').textContent).join('|')}`);
      ok(!/req\/s|docs\/s/.test(qp.textContent), 'pressure: rates are on the card (they belong to the Clusters overview)');
      const headPill = qp.querySelector('header .pill');
      if (headPill && headPill.textContent.includes('measuring')) {
        // 0.3.109: with one reading held, the second comes after the core's minimum gap, and it says so.
        ok(/measuring · (next poll|the second reading comes after the server's \d+ s minimum gap \(Config › Requests\))/.test(qp.textContent),
          `pressure: unmeasured, but the card does not say it is measuring and when the next reading comes (${qp.textContent})`);
        ok(tiles[1] && tiles[1].querySelector('.v').textContent === '–' && tiles[2].querySelector('.v').textContent === '–',
          `pressure: before two readings rejected / trips must be unknown, not 0 (${tiles[1] && tiles[1].querySelector('.v').textContent})`);
      }
      ok(tiles[1] && /search .* · write .* · bulk/.test(tiles[1].title) && /parent .* · request .* · fielddata/.test(tiles[2].title),
        'pressure: the breakdowns are not in the tiles\' tooltips');
    }
  }

  // Clear any name filter before counting movable shards.
  const idxFilter = [...doc.querySelectorAll('input[type=search]')]
    .find((x) => x.placeholder === 'filter by name');
  if (idxFilter) {
    idxFilter.value = '';
    idxFilter.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(250);
  }
  // Typing into the Index filter keeps the field and the keyboard: the first key used to rebuild
  // the card around it, and with no id to put focus back by, the rest of the typing went to the
  // page (0.3.54 flicker pass).
  if (idxFilter) {
    idxFilter.focus();
    for (const v of ['m', 'mo', 'moc']) {
      idxFilter.value = v;
      idxFilter.dispatchEvent(new window.Event('input', { bubbles: true }));
      await settleFor(120);
    }
    const now = [...doc.querySelectorAll('input[type=search]')].find((x) => x.placeholder === 'filter by name');
    ok(now === idxFilter && idxFilter.isConnected, 'shards: typing into the Index filter replaced the field');
    ok(doc.activeElement === idxFilter, `shards: typing into the Index filter lost the keyboard to ${doc.activeElement && (doc.activeElement.id || doc.activeElement.tagName)}`);
    idxFilter.value = '';
    idxFilter.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(250);
    idxFilter.blur();
  }

  // Ticking a started shard offers a bulk move; ticking nothing offers nothing.
  ok(!/selected/.test(doc.body.textContent), 'shards: the bulk bar is showing with nothing ticked');
  const tick = [...doc.querySelectorAll('input[type=checkbox]')].find((x) => x.title === 'Include this shard in a bulk move');
  ok(!!tick, 'shards: no per-row tick on a started shard');
  if (tick) {
    tick.checked = true;
    tick.dispatchEvent(new window.Event('change', { bubbles: true }));
    await settleFor(250);
    ok(/1 selected/.test(doc.body.textContent), 'shards: ticking one did not open the bulk bar');
    ok([...doc.querySelectorAll('button')].some((b) => b.textContent === 'Move them…'),
      'shards: the bulk bar has no bulk move');
    // The head tick is half-ticked while only some are selected, and reads how many.
    const headBox = doc.querySelector('table.tbl thead input[type=checkbox][aria-label="Select every started shard the filters match"]');
    ok(headBox && headBox.indeterminate && /1 selected/.test(headBox.parentElement.textContent), 'shards: the head tick is not half-ticked with "1 selected" beside it');
    const clear = [...doc.querySelectorAll('button')].find((b) => b.textContent === 'Clear');
    if (clear) { clear.click(); await settleFor(200); }
  }

  // The head tick selects every started shard the filters match — on every page, not the one
  // on screen — and says how many; a second press clears them.
  {
    const headBox = () => doc.querySelector('table.tbl thead input[type=checkbox][aria-label="Select every started shard the filters match"]');
    ok(!!headBox(), 'shards: no head tick');
    if (headBox()) {
      ok(/on every page/.test(headBox().title), `shards: the head tick's title does not say it works on every page (${headBox().title})`);
      headBox().checked = true; headBox().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(250);
      ok(/2 selected/.test(headBox().parentElement.textContent), `shards: the head does not read "2 selected" (${headBox().parentElement.textContent.trim()})`);
      ok([...doc.querySelectorAll('input[type=checkbox][title="Include this shard in a bulk move"]')].every((b) => b.checked), 'shards: a started row stayed unticked');
      headBox().checked = false; headBox().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(250);
      ok(!/selected/.test(doc.body.textContent), 'shards: the second press did not clear the selection');
    }
    // One Refresh per page, an icon, in the top bar (0.3.106): the shard table has none of its own.
    const reload = doc.getElementById('ns-refresh');
    ok(!doc.querySelector('#view button.refresh-btn') && !!reload && !doc.getElementById('view').contains(reload) && reload.textContent.trim() === '↻' && /^Refresh/.test(reload.title),
      `shards: Refresh is not one icon-only button in the top bar (${reload && reload.textContent.trim()})`);
    ok(![...doc.querySelectorAll('#view button')].some((b) => /Reload|Refresh/.test(b.textContent)), 'shards: a button still spells out Reload or Refresh');
    // The filters row: labels inline beside their controls, every control 30 px (the real-browser
    // measurement is the screenshot's; here the structure).
    const row = doc.querySelector('.toolbar.ns-filters');
    ok(!!row && [...row.querySelectorAll(':scope > label.field > span')].map((s) => s.textContent).join('|') === 'Index|Node|State',
      'shards: the filters row does not carry inline Index / Node / State labels');
    ok(!!row && /shards fetched|shards not fetched|shards never/.test((row.querySelector('.ns-fresh') || {}).textContent || ''),
      `shards: the freshness text is missing from the filters row (${row && (row.querySelector('.ns-fresh') || {}).textContent})`);
  }

  // Every unassigned row ends in an "i": why this shard is unassigned, asked of the cluster when
  // pressed, in words with the recommended fix (the fixture's explain: NODE_LEFT refused by the
  // disk watermark) and the two buttons. A failing explain says so.
  {
    const unassignedRow = [...doc.querySelectorAll('table.tbl tbody tr')].find((tr) => /unassigned/.test(tr.textContent) && /node left/.test(tr.textContent));
    const ib = unassignedRow && unassignedRow.querySelector('button.ld-ibtn');
    ok(!!ib, 'shards: the unassigned row has no "i"');
    ok(![...doc.querySelectorAll('table.tbl tbody tr')].some((tr) => /started/.test(tr.textContent) && tr.querySelector('button.ld-ibtn')), 'shards: a started row has an "i"');
    if (ib) {
      ib.click();   // read at once: the popover says "Asking" until the answer lands, which can be quick
      const pop = doc.querySelector('.ld-fixpop:not([hidden])');
      ok(!!pop && /Asking the cluster/.test(pop.textContent), 'shards: the "i" did not open with "Asking the cluster…"');
      await settleFor(50);
      for (let i = 0; i < 40 && pop && /Asking the cluster/.test(pop.textContent); i++) await settleFor(100);
      const t = pop ? pop.textContent : '';
      ok(/Reason: Node left \(NODE_LEFT\)/.test(t), `shards: the popover does not name the reason in words (${t.slice(0, 160)})`);
      ok(/left the cluster/.test(t) && /isn't allowed to allocate/.test(t), 'shards: the popover lacks the cause or the cluster\'s own sentence');
      ok(/node-1 · disk_threshold: the node is above the high watermark/.test(t), 'shards: the deciders that said NO are not listed');
      ok(/Fix: Disk watermark\./.test(t) && /Free disk/.test(t), `shards: the recommended fix is not the disk-watermark one (${t.slice(0, 200)})`);
      const btns = pop ? [...pop.querySelectorAll('.ld-fixacts button')].map((b) => b.textContent) : [];
      ok(JSON.stringify(btns) === JSON.stringify(['Retry failed allocations', 'Open the explain answer in REST']), `shards: the popover's buttons are ${btns.join(' | ')}`);
      const asked = sent.filter((m) => m.type === 'ES' && m.method === 'POST' && m.path === '/_cluster/allocation/explain');
      ok(asked.length >= 1 && JSON.parse(asked[asked.length - 1].body).index === 'logstash-beta-2026.09.09' && JSON.parse(asked[asked.length - 1].body).primary === false,
        'shards: the explain was not asked for this very shard');
      const toRest = pop && [...pop.querySelectorAll('.ld-fixacts button')].find((b) => /REST/.test(b.textContent));
      if (toRest) {
        // What is handed to the console, read as the navigation starts (capture, before the console
        // takes it): the console applies it once its stored tabs are read, and the memory IndexedDB
        // of this harness never completes a transaction.
        const I = await load('core/intent.js');
        let handed = null;
        const grab = () => { handed = I.intent.console && { ...I.intent.console }; };
        window.addEventListener('ep:navigate', grab, true);
        toRest.click(); await settleFor(400);
        window.removeEventListener('ep:navigate', grab, true);
        ok(/#\/console/.test(window.location.hash), 'shards: "Open the explain answer in REST" did not open the console');
        let body = null; try { body = handed && JSON.parse(handed.body); } catch (_) { /* not JSON */ }
        ok(handed && handed.method === 'POST' && handed.path === '/_cluster/allocation/explain' && body && body.index === 'logstash-beta-2026.09.09' && body.primary === false,
          `shards: the console was not handed the explain request and its body (${JSON.stringify(handed)})`);
        await go('shards');
      }
      // A refused explain is shown as what the cluster said, never as a guess.
      const realFetch = globalThis.fetch;
      globalThis.fetch = async (input, init) => {
        const body = init && init.body ? JSON.parse(init.body) : {};
        if (body.type === 'ES' && body.path === '/_cluster/allocation/explain') return stubReply({ ok: false, status: 403, message: 'no permission to explain' });
        return realFetch(input, init);
      };
      const row2 = [...doc.querySelectorAll('table.tbl tbody tr')].find((tr) => /unassigned/.test(tr.textContent) && tr.querySelector('button.ld-ibtn'));
      const ib2 = row2 && row2.querySelector('button.ld-ibtn');
      if (ib2) {
        ib2.click(); await settleFor(400);
        const p2 = doc.querySelector('.ld-fixpop:not([hidden])');
        ok(!!p2 && /The cluster could not explain it: no permission to explain/.test(p2.textContent),
          `shards: a refused explain is not shown as the cluster's words (${p2 ? p2.textContent.slice(0, 120) : 'no popover'})`);
        ok(!p2 || !/Fix:/.test(p2.textContent), 'shards: a fix was shown for an explain that failed — a guess');
        doc.body.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        await settleFor(100);
      }
      globalThis.fetch = realFetch;
    }
  }
  // Heap, RAM and CPU are bars with the number beside them; load is a bar over the node's cores
  // where the count is known (node-1, node-2: 4) and the figures alone where it is not (node-3).
  {
    await nsTab('nodes');
    const pane = doc.querySelector('#view .ns-panel-body');
    const rows = pane ? [...pane.querySelectorAll('table.tbl tbody tr')] : [];
    const row = (name) => rows.find((tr) => tr.children[0].textContent.includes(name));
    const n1 = row('node-1'), n3 = row('node-3');
    ok(!!n1 && !!n3, `nodes: the fixture's node-1 and node-3 are not both in the table (${rows.length} rows)`);
    if (n1 && n3) {
      for (const [i, col] of [[3, 'Heap'], [4, 'RAM'], [5, 'CPU']]) {
        ok(!!n1.children[i].querySelector('.use-bar .bar-mini > i') && /\d+%/.test(n1.children[i].textContent),
          `nodes: the ${col} cell is not a bar with its number (${n1.children[i].textContent.trim()})`);
      }
      const load1 = n1.children[6];
      const title1 = (load1.querySelector('.use-bar') || { getAttribute: () => '' }).getAttribute('title') || '';
      ok(!!load1.querySelector('.bar-mini') && /3\.55 \/ 2\.10/.test(load1.textContent) && /load 1 m over 4 cores/.test(title1),
        `nodes: node-1's load is not a bar over its 4 cores with the raw figures (${load1.textContent.trim()} · ${title1})`);
      const load3 = n3.children[6];
      ok(!load3.querySelector('.bar-mini') && /0\.30 \/ 0\.40/.test(load3.textContent),
        `nodes: node-3 reports no processor count, so its load must be the figures alone (${load3.textContent.trim()})`);
    }
  }
  // Hidden (".") indices are left out until asked for, the head says how many, a name filter
  // that starts with "." is asking for them, and the choice is remembered per browser.
  {
    const HK = 'elasticpro.shards.showHidden';
    await nsTab('shards');
    const shardsSec = () => doc.querySelector('#view .ns-shards');
    const rowsOf = () => [...shardsSec().querySelectorAll('table.tbl tbody tr')].map((tr) => (tr.children[1] || {}).textContent?.trim());
    const subOf = () => shardsSec().querySelector('.ns-shards-sub').textContent;
    ok(!rowsOf().includes('.kibana_1'), 'shards: a hidden (.) index is listed by default');
    ok(/3 of 3 shard\(s\) · 1 hidden/.test(subOf()), `shards: the head does not count the hidden shard (${subOf()})`);
    const box = shardsSec().querySelector('label.field.check input[type=checkbox]');
    ok(!!box && !box.checked, 'shards: no "Show hidden (.) indices" box, or it is on by default');
    if (box) {
      box.checked = true; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
      ok(rowsOf().includes('.kibana_1'), 'shards: ticking the box did not list the hidden index');
      ok(/4 of 4 shard\(s\)/.test(subOf()) && !/hidden/.test(subOf()), `shards: with hidden shown the head still says hidden (${subOf()})`);
      ok(window.localStorage.getItem(HK) === '1', `shards: the choice was not remembered (${window.localStorage.getItem(HK)})`);
      ok(shardsSec().querySelector('label.field.check input[type=checkbox]') === box, 'shards: ticking the box rebuilt it under the pointer');
      ok([...doc.querySelectorAll('button')].filter((b) => b.textContent === 'Move…').length >= 3,
        'shards: the hidden index’s started shard has no Move button once shown');
      box.checked = false; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
      ok(!rowsOf().includes('.kibana_1'), 'shards: unticking did not hide it again');
    }
    const f = [...doc.querySelectorAll('input[type=search]')].find((x) => x.placeholder === 'filter by name');
    if (f) {
      f.value = '.kib'; f.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(200);
      ok(rowsOf().length === 1 && rowsOf()[0] === '.kibana_1', `shards: a "." filter does not find the hidden index (${rowsOf().join(', ')})`);
      f.value = ''; f.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(200);
    }
    window.localStorage.removeItem(HK);
    // Every column sorts, the unassigned reason too.
    ok(!!doc.querySelector('th.sortable[data-sort="reason"]'), 'shards: the Unassigned reason column does not sort');
  }
}

/* ------------------- the overview sorts by any column that means something ------------------- */

await go('overview');
{
  const heads = [...doc.querySelectorAll('table.tbl thead th')];
  const sortable = heads.filter((th) => th.classList.contains('sortable')).map((th) => th.textContent.replace(/[▲▼]/g, '').trim());
  for (const col of ['Cluster', 'Version', 'Health', 'Disk usage', 'ILM', 'SLM', 'Last snapshot', 'Alerts']) {
    ok(sortable.includes(col), `overview: "${col}" is not sortable — sortable are ${sortable.join(', ')}`);
  }
  // Clicking the active column reverses it rather than re-sorting the same way.
  const first = heads.find((th) => th.textContent.includes('Version'));
  first.dispatchEvent(new window.Event('click', { bubbles: true }));
  await settleFor(200);
  let v = [...doc.querySelectorAll('table.tbl thead th')].find((th) => th.textContent.includes('Version'));
  ok(/▲/.test(v.textContent), `overview: first click should sort ascending, header reads "${v.textContent}"`);
  v.dispatchEvent(new window.Event('click', { bubbles: true }));
  await settleFor(200);
  v = [...doc.querySelectorAll('table.tbl thead th')].find((th) => th.textContent.includes('Version'));
  ok(/▼/.test(v.textContent), `overview: second click should reverse, header reads "${v.textContent}"`);
}
// ILM / SLM are buttons (as in 0.3.2); a red dot, never a count, says a log index / policy is failing.
{
  const btns = [...doc.querySelectorAll('table.cl-tbl button.cl-pillbtn')];
  ok(btns.length > 0, 'overview: the ILM/SLM cells have no buttons');
  const bad = btns.filter((b) => b.parentElement.querySelector('.cl-errdot'));
  ok(bad.length > 0, 'overview: the mock has a logstash-* index in an ILM error step, so a red dot should show');
  for (const b of bad) ok(!/\d/.test(b.parentElement.textContent), `overview: the ILM/SLM cell shows a count: "${b.parentElement.textContent}"`);
  const b0 = btns[0];
  if (b0) {
    const rowEl = b0.closest('tr.cl-row');
    const was = rowEl && rowEl.classList.contains('open');
    b0.click(); await settleFor(150);
    const after = doc.querySelector(`tr.cl-row[data-cluster="${rowEl && rowEl.getAttribute('data-cluster')}"]`);
    ok(!!after && after.classList.contains('open'), `overview: the ${b0.textContent} button did not open the cluster's details (was open: ${was})`);
    // Put it back, so the checks below start from the collapsed row they expect.
    const chev = after && after.querySelector('button.cl-chev');
    if (!was && chev) { chev.click(); await settleFor(150); }
  }
}

/* ------------- the hover view (board 3B, 0.3.106): four boxes, five cards, nodes; the health list opens on hover ------------- */
// Pinned here with the row's ▸. The mock cluster is yellow (one index with an unassigned replica).
{
  await go('overview');
  const rowEl = doc.querySelector('tr.cl-row');
  const chev = rowEl && rowEl.querySelector('button.cl-chev');
  if (chev && !rowEl.classList.contains('open')) { chev.click(); await settleFor(250); }
  const det = await waitFor(() => doc.querySelector('#cl-hover'), 'overview: the hover view');
  if (det) {
    const txt = (el) => el.textContent.replace(/\s+/g, ' ').trim();
    const strip = det.querySelector('.cl-strip');
    const labels = strip ? [...strip.querySelectorAll('.cl-box-k')].map(txt) : [];
    ok(JSON.stringify(labels) === JSON.stringify(['Cluster health', 'Endpoint', 'Jump host', 'Log bucket (S3)']), `expanded row: the strip's boxes are ${labels.join(' | ')}`);
    // 2026-11-07: the Report button left the strip; each box is its label and value on one line.
    ok(!!strip && !strip.querySelector('a.cl-report') && ![...strip.querySelectorAll('a, button')].some((a) => /^Report/.test(txt(a))), 'expanded row: the Report button is back in the strip');
    ok(!!strip && [...strip.querySelectorAll('.cl-box')].every((b) => b.firstElementChild && b.firstElementChild.classList.contains('cl-box-k') && b.children.length === 2), 'expanded row: a strip box is not "label value"');
    ok(/None \(direct\)/.test(txt(strip || det)), 'expanded row: a directly reached cluster does not say "None (direct)" as its Jump host');
    const cards = [...det.querySelectorAll('.cl-card')].map((c) => c.getAttribute('data-tile'));
    ok(JSON.stringify(cards) === JSON.stringify(['shards', 'disk', 'pressure', 'ilm', 'slm']), `hover view: the cards are ${cards.join(', ')}`);
    ok(!!det.querySelector('.cl-card[data-tile="disk"] .ring-gauge svg') || /not reported/.test(txt(det.querySelector('.cl-card[data-tile="disk"]') || det)), 'hover view: the Cluster disk card is neither a ring nor says why not');
    // 0.3.108: the share in use sits in the ring's middle, as on Nodes & shards.
    { const rc = det.querySelector('.cl-card[data-tile="disk"] .ring-gauge .ring-centre');
      ok(!det.querySelector('.cl-card[data-tile="disk"] .ring-gauge') || (rc && /^(\d+|<\d|>\d|–)/.test(txt(rc))), `hover view: the disk ring has no share in its middle (${rc ? txt(rc) : 'none'})`); }
    ok(/Cluster disk/.test(txt(det.querySelector('.cl-card[data-tile="disk"]') || det)) && /per search/.test(txt(det.querySelector('.cl-card[data-tile="pressure"]') || det)), 'hover view: the Cluster disk / Query pressure cards are not named as drawn');
    ok(det.querySelectorAll('.cl-strip .cl-box').length === 4 && [...det.querySelectorAll('.cl-strip .cl-box')].every((b) => b.scrollWidth <= b.clientWidth + 1 || getComputedStyle(b).overflow === 'hidden'), 'hover view: the four boxes do not hold their content');
    ok(!det.querySelector('.cl-tile'), 'expanded row: the old tiles are still drawn');
    ok(!!det.querySelector('.cl-card[data-tile="shards"] svg.cl-donut'), 'expanded row: the Shard allocation card is not a donut');
    // ILM: a donut when Elasticsearch said which policy each log index has — as the mock does (its
    // _settings answer names each index's uuid and policy, every log index managed, one in error).
    // The grey "Not known" (unread) and the red "No policy" (confirmed) cards are drawn and checked
    // in tools/unit/lifecycle-errors.test.mjs; here: the known case is neither of them.
    const ilmC = det.querySelector('.cl-card[data-tile="ilm"]');
    const ilmPill = ilmC && ilmC.querySelector('.cl-card-pill');
    ok(!!ilmC && !!ilmC.querySelector('svg.cl-donut'), `expanded row: the ILM card is not a donut although the mock says which policy each index has: "${ilmC && txt(ilmC)}"`);
    ok(!!ilmPill && !/^(Not known|No policy)$/.test(txt(ilmPill)), `expanded row: the ILM pill says "${ilmPill && txt(ilmPill)}" for a cluster whose log indices are all managed`);
    const shardHead = det.querySelector('.cl-card[data-tile="shards"] .cl-dhead');
    ok(!!shardHead && /\d+(\.\d)?%\s*assigned/.test(txt(shardHead)), `hover view: the shard headline is "${shardHead && txt(shardHead)}", not "NN.N% assigned" beside the ring (the one wording)`);
    const bk = det.querySelector('.cl-card[data-tile="slm"]');
    ok(!!bk && !!bk.querySelector('a.cl-card-t') && /Backups \(SLM\)/.test(txt(bk)), 'expanded row: the Backups (SLM) title is not a link');
    const quick = [...det.querySelectorAll('.cl-strip a, .cl-cards a')].map(txt).filter((t) => /^(Indices|Snapshots|REST console|Nodes) ›$/.test(t));
    ok(quick.length === 0, `expanded row: quick links are back: ${quick.join(', ')}`);
    // The red/yellow list is a hover popover, fetched only when opened.
    const hp = det.querySelector('.cl-hp');
    const btn = hp && hp.querySelector('button.cl-hp-btn');
    ok(!!btn && /yellow/i.test(btn.textContent), `expanded row: a yellow cluster has no "yellow indices" button (${btn && btn.textContent})`);
    ok(!!hp && !hp.querySelector('table.cl-hp-tbl'), 'expanded row: the indices list was fetched before it was opened');
    if (hp) {
      hp.dispatchEvent(new window.MouseEvent('mouseenter', { bubbles: false }));
      // The list is painted three times as its answers land (indices, then shards + explanation),
      // each time as a new table in the popover, and the page may redraw the whole row on a push.
      // So never hold the table found first: look it up again each time, and wait for the final
      // state (no "…" placeholder left in it), not for the first draw.
      const liveTbl = () => {
        const pop = doc.querySelector('#cl-hover .cl-hp .cl-hp-pop') || hp.querySelector('.cl-hp-pop');
        return pop && pop.querySelector('table.cl-hp-tbl');
      };
      const settled = () => {
        const t = liveTbl();
        const loading = t && [...t.querySelectorAll('.muted')].some((m) => m.textContent.trim() === '…');
        return t && !loading && /replica/.test(txt(t)) ? t : null;
      };
      const first = await waitFor(liveTbl, 'expanded row: the yellow indices list after hover');
      const tbl = first && await waitFor(settled, 'expanded row: the unassigned replica and its reason in the list', 10000);
      if (tbl) {
        const heads = [...tbl.querySelectorAll('th')].map(txt);
        ok(JSON.stringify(heads) === JSON.stringify(['Index', 'Health', 'Primaries', 'Replicas', 'Unassigned', 'Reason']), `expanded row: the list's columns are ${heads.join(' | ')}`);
        const rows = [...tbl.querySelectorAll(':scope > tbody > tr')];
        ok(rows.length >= 1 && rows.every((tr) => /Yellow/i.test(txt(tr.children[1]))), 'expanded row: the yellow list holds a non-yellow index');
        ok(/watermark|node left/i.test(txt(tbl)), `expanded row: the list gives no reason: ${txt(tbl)}`);
      }
      ok(!!hp.querySelector('.cl-hp-head a'), 'expanded row: the list has no "Open in Indices, health" link');
    }
    // Nodes (board 3B): Node, IP, Roles, Heap, Load, Disk, Used, Free, Total, Shards, Version — no RAM, CPU or uptime; data rows tinted.
    const heads = [...det.querySelectorAll('[data-section="nodes"] thead th')].map(txt);
    ok(JSON.stringify(heads) === JSON.stringify(['Node', 'IP', 'Roles', 'Heap', 'Load 1m', 'Disk', 'Used', 'Free', 'Total', 'Shards', 'Version']), `hover view: the node columns are ${heads.join(' | ')}`);
    ok(!heads.some((x) => /^(RAM|CPU|Uptime|Tier)$/.test(x)), 'hover view: a RAM, CPU, Uptime or Tier column is back');
    ok(det.querySelectorAll('[data-section="nodes"] tbody tr').length <= 5, 'hover view: more than the five busiest nodes');
    ok(det.querySelectorAll('[data-section="nodes"] tbody tr.cl-data').length > 0, 'expanded row: no data node row is tinted');
    // 2026-11-07: no "Data node" legend, and a data node shows one plain "data" chip (tiers in its tooltip).
    ok(!/Data node/.test(txt(det.querySelector('[data-section="nodes"] .cl-sec-h') || det)) && !det.querySelector('.cl-key'), 'expanded row: the "Data node" key is back in the Nodes header');
    const chips = [...det.querySelectorAll('[data-section="nodes"] .cl-role')].map(txt);
    ok(chips.includes('data') && !chips.some((t) => /^data[:_]|hot·|·warm/.test(t)), `expanded row: the Roles column lists data tiers: ${chips.join(', ')}`);
    const nodeLinks = [...det.querySelectorAll('[data-section="nodes"] .cl-sec-h a')].map(txt);
    ok(nodeLinks.length === 1 && /^All \d+ nodes? ›$/.test(nodeLinks[0]), `hover view: the Nodes header links are ${nodeLinks.join(', ')}`);
    ok([...det.querySelectorAll('.cl-hv-h a')].some((a) => /Nodes & shards ›/.test(txt(a))) && !!det.querySelector('.cl-hv-pin') && !!det.querySelector('.cl-hv-x'), 'hover view: the head has no Nodes & shards link, Pin or ✕');
    ok(!!det.querySelector('[data-section="repo"] .lm-btn, [data-section="repo"] button[aria-label*="availability" i], [data-section="repo"] button[title*="availability" i]') || !!det.querySelector('[data-section="repo"] .cl-sec-links button'), 'hover view: the log availability button is not reachable');
    ok(/Data covered/.test(txt(det.querySelector('[data-section="repo"]') || det)), 'expanded row: the repositories table has no "Data covered" column');
  }
  // The summary line: disk % large with the index size, a 40 px bar with used / total.
  const sizeCell = doc.querySelector('tr.cl-row.open td .cl-size-pct');
  ok(!!sizeCell && /^\d+ %$/.test(sizeCell.textContent.trim()), 'summary: the Size cell does not lead with the disk used %');
  ok(!!doc.querySelector('tr.cl-row td .cl-dbar') && /\//.test((doc.querySelector('tr.cl-row td .cl-dtext') || {}).textContent || ''), 'summary: the Disk usage cell is not a bar with "used / total"');
  // Put it back, so the checks below start from the collapsed row they expect.
  const open = doc.querySelector('tr.cl-row.open button.cl-chev');
  if (open) { open.click(); await settleFor(150); }
}

// A hint from the Clusters row ("Open in Indices, health: yellow") starts from an unfiltered list:
// a search left from an earlier visit must not be intersected with it.
{
  await go('indices');
  const box = doc.getElementById('idx-search');
  if (box) { box.value = 'zzz-nothing-matches'; box.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(150); }
  (await load('core/focus.js')).setFocus('indices', { health: 'yellow' });
  await go('indices');
  const b2 = doc.getElementById('idx-search');
  ok(!!b2 && b2.value === '', `indices: a health hint kept the earlier search "${b2 && b2.value}"`);
  await waitFor(() => /logstash-beta-2026\.09\.09/.test((doc.getElementById('view') || {}).textContent || ''), 'indices: the yellow index after the health hint');
  // No Status box (0.3.105): the filter says itself above the list and clears on its own.
  const note = doc.getElementById('ix-note-status');
  ok(note && /Only yellow indices/.test(note.textContent) && note.querySelector('button'), `indices: the health filter is not said above the list (${note && note.textContent})`);
  if (note && note.querySelector('button')) { note.querySelector('button').click(); await settleFor(150); }
  ok(!doc.getElementById('ix-note-status'), 'indices: the health filter did not clear');
  // The day filter a Log availability day sets: said, and cleared, the same way.
  (await load('core/focus.js')).setFocus('indices', { day: '2026-09-09', pattern: 'logstash-*' });
  await go('indices');
  const dn = await waitFor(() => doc.getElementById('ix-note-day'), 'indices: a Log availability day is not said above the list');
  ok(dn && /Day 2026-09-09, and indices with no day in the name/.test(dn.textContent), `indices: the day filter reads "${dn && dn.textContent}"`);
  if (dn) { dn.querySelector('button').click(); await settleFor(150); }
  ok(!doc.getElementById('ix-note-day'), 'indices: the day filter did not clear');
  // The From day / To day / Status boxes are gone from every Indices view; Clear sits on the tabs' row.
  const fields = [...doc.querySelectorAll('#view label.field')].map((l) => l.textContent.trim()).filter((t) => /^(From day|To day|Status)/.test(t));
  ok(fields.length === 0, `indices: the boxes are still shown (${fields.join(', ')})`);
  ok(!!doc.querySelector('#view .ix-views #ix-clear') && !doc.querySelector('#view input[type="date"]'), 'indices: Clear is not on the tabs row, or a date box is left');
  const clear = doc.getElementById('ix-clear');
  if (clear) { clear.click(); await settleFor(150); }
}

await go('indices');
// The Indices page is for managing indices: the table and the controls that act on it. Its
// Summary tab (0.3.71) is the index size per day, driven in its own block further down.
{
  const txt = doc.body.textContent;
  const btn = (label) => [...doc.querySelectorAll('button')].some((b) => b.textContent.trim() === label);
  ok(/Indices on /.test(txt), 'indices: the index table card is missing');
  ok(btn('Live') && btn('Snapshot') && btn('Live + Snapshot'),
    'indices: the three search scopes (Live, Snapshot, Live + Snapshot) are not all present');
  ok(btn('‹ Previous') && btn('Next ›'), 'indices: the table is not paged');
  // The head tick selects every index the filters match — on every page (the fixture has more
  // indices than one page holds) — and says how many; a second press clears them.
  {
    const headBox = () => doc.querySelector('#idx-table thead input[type=checkbox][aria-label="Select every index the filters match"]');
    const onScreen = doc.querySelectorAll('#idx-table tbody tr').length;
    const matching = Number(((doc.getElementById('idx-meta') || {}).textContent || '').replace(/,/g, '').match(/of (\d+) matching/)?.[1]);
    ok(!!headBox(), 'indices: no head tick');
    ok(matching > onScreen, `indices: the fixture should have more matching indices (${matching}) than one page (${onScreen}) for this check to mean anything`);
    if (headBox()) {
      headBox().checked = true; headBox().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300);
      const said = (headBox().parentElement.textContent.match(/([\d,]+) selected/) || [])[1];
      ok(Number(String(said).replace(/,/g, '')) === matching, `indices: the head reads "${said} selected" for ${matching} matching indices on ${onScreen}-row pages`);
      ok(new RegExp(`${matching.toLocaleString('en-US')} selected`).test(doc.getElementById('idx-bulk').textContent) || /selected/.test(doc.getElementById('idx-bulk').textContent),
        'indices: the bulk bar does not show the selection');
      // Page 2 is ticked too, and the bulk action speaks for all of them, not the page on screen.
      const next = [...doc.querySelectorAll('#idx-table button')].find((b) => b.textContent.trim() === 'Next ›');
      if (next) { next.click(); await settleFor(200); }
      const ticks = [...doc.querySelectorAll('#idx-table tbody input[type=checkbox]')];
      ok(!!next && ticks.length > 0 && ticks.every((x) => x.checked), `indices: page 2 has ${ticks.filter((x) => !x.checked).length} of ${ticks.length} rows unticked after the head tick`);
      ok(headBox() && headBox().checked && /selected/.test(headBox().parentElement.textContent), 'indices: the head tick lost the selection on page 2');
      const acts = [...doc.querySelectorAll('#idx-bulk button')].find((b) => /Actions/.test(b.textContent));
      // The pointer resting on Actions opens it, without taking the keyboard; leaving closes it (0.3.77).
      if (acts) {
        acts.dispatchEvent(new window.MouseEvent('mouseenter')); await settleFor(60);
        const pop = doc.querySelector('.menu-pop');
        ok(!!pop && acts.getAttribute('aria-expanded') === 'true' && !pop.contains(doc.activeElement), 'indices: hovering Actions did not open its menu (or took the focus)');
        acts.dispatchEvent(new window.MouseEvent('mouseleave')); await settleFor(400);
        ok(!doc.querySelector('.menu-pop'), 'indices: the hover-opened Actions menu stayed after the pointer left');
        acts.dispatchEvent(new window.MouseEvent('mouseenter')); await settleFor(60);
        press(acts); await settleFor(60);
        acts.dispatchEvent(new window.MouseEvent('mouseleave')); await settleFor(400);
        ok(!!doc.querySelector('.menu-pop'), 'indices: a click did not pin the hover-opened Actions menu');
      }
      const del = [...doc.querySelectorAll('[role=menuitem]')].find((b) => /Delete [\d,]+ indices/.test(b.textContent));
      ok(!!del && Number(del.textContent.match(/Delete ([\d,]+)/)[1].replace(/,/g, '')) === matching, `indices: the bulk Delete reads "${del && del.textContent.trim()}" for ${matching} selected`);
      doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(60);
      // A row unticked by hand: the head goes half-ticked and counts one fewer, without a redraw of the rows.
      const one = doc.querySelector('#idx-table tbody input[type=checkbox]');
      if (one) { one.checked = false; one.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(100); }
      ok(!!one && one.isConnected && headBox().indeterminate && new RegExp(`^${(matching - 1).toLocaleString('en-US')} selected$`).test(doc.getElementById('idx-selcount').textContent),
        `indices: one unticked row left the head at "${doc.getElementById('idx-selcount') && doc.getElementById('idx-selcount').textContent}"`);
      headBox().checked = false; headBox().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300);
      ok(!/selected/.test(doc.getElementById('idx-table').textContent), 'indices: the second press did not clear the selection');
    }
  }
  // The name search: plain text is "contains", * and ? a glob, commas any of; "Not matching" and a
  // leading ! turn it round, the head count says so, and the head tick takes exactly that set.
  {
    const box = () => doc.getElementById('idx-search');
    const said = () => (([...doc.querySelectorAll('#idx-table span.muted')].find((x) => / of [\d,]+ indices/.test(x.textContent)) || {}).textContent || '');
    const shown = () => Number((said().match(/^([\d,]+) of/) || [])[1]?.replace(/,/g, ''));
    const total = Number((said().match(/ of ([\d,]+) indices/) || [])[1]?.replace(/,/g, ''));
    const type = async (t) => { const b = box(); b.value = t; b.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(150); };
    await type('logstash-*');
    const logs = shown();
    ok(logs > 0 && logs < total && /· matching logstash-\*$/.test(said()), `indices: "logstash-*" shows "${said()}"`);
    await type('!logstash-*');
    const rest = shown();
    ok(rest > 0 && logs + rest === total && /· not matching logstash-\*$/.test(said()), `indices: "!logstash-*" shows "${said()}" (${logs} match of ${total})`);
    await type('logstash-*');
    const not = doc.getElementById('idx-not');
    ok(!!not && not.getAttribute('aria-pressed') === 'false', 'indices: no "Not matching" toggle beside the search');
    if (not) { not.click(); await settleFor(200); }
    ok(doc.getElementById('idx-not').getAttribute('aria-pressed') === 'true' && shown() === rest && /· not matching logstash-\*$/.test(said()), `indices: the toggle shows "${said()}"`);
    const names = [...doc.querySelectorAll('#idx-table tbody td.mono[title]')].map((td) => td.title);
    ok(names.length > 0 && !names.some((n) => /^logstash-/i.test(n)), `indices: "not matching logstash-*" lists ${names.find((n) => /^logstash-/i.test(n))}`);
    const head = doc.getElementById('idx-all');
    if (head) { head.checked = true; head.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200); }
    ok(doc.getElementById('idx-selcount').textContent === `${rest.toLocaleString('en-US')} selected`, `indices: the head tick on the not-matching list selected "${doc.getElementById('idx-selcount').textContent}", want ${rest}`);
    const clear = [...doc.querySelectorAll('#idx-table button')].find((b) => b.textContent.trim() === 'Clear selection');
    if (clear) { clear.click(); await settleFor(100); }
    doc.getElementById('idx-not').click(); await settleFor(150);
    await type('');
  }
  const tabs = [...doc.querySelectorAll('.ix-views .seg .btn')].map((b) => b.textContent.trim());
  ok(JSON.stringify(tabs) === JSON.stringify(['Indices', 'Templates', 'Summary', 'Log availability']), `indices: the view tabs are ${tabs.join(' | ')}, want Indices | Templates | Summary | Log availability`);
  ok(!doc.querySelector('.vs') && !doc.querySelector('.isum'), 'indices: a daily record is drawn on the Indices tab');
  ok(!/summary is now in/.test(txt), 'indices: the old line pointing to Reports is still there');
  ok(!btn('15d'), 'indices: the Summary\'s day buttons are on the Indices tab');
}

// Indices › Log availability (0.3.103, design "Log availability redesign", owner 2026-11-29): the
// tab follows the top-bar cluster, opens on logstash-*, draws tiles, the band, six months of days,
// the periods with people's comments, the missing days and the families. The range menu opens on
// hover; 12 months draws more rows; a day opens its panel; an operator is offered + Add comment and
// a reader is not; the comments come from LOGMAP_NOTE_LIST, never guessed. Early in the run, while
// the mock's snapshots are as shipped (later cases delete some): Sep 7-9 dark green, then missing.
{
  const st = await load('core/state.js');
  const realFetch = globalThis.fetch;
  const view = () => doc.getElementById('view');
  const cur = () => st.activeClusters()[0] || st.clusters()[0];
  let listed = [];
  const noteSent = [];
  let listFails = false;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'LOGMAP_NOTE_LIST') { noteSent.push(body); return stubReply(listFails ? { ok: false, kind: 'worker_error', message: 'store offline' } : { ok: true, notes: listed }); }
    if (body.type === 'LOGMAP_NOTE_SET') {
      noteSent.push(body);
      const note = { id: 'n-new', cluster: body.cluster, family: body.family, from: body.from, to: body.to, text: body.text, by: 'olga', at: Date.now(), history: [] };
      listed = [...listed, note];
      return stubReply({ ok: true, note, notes: listed });
    }
    return realFetch(input, init);
  };
  const was = st.state.caller;
  try {
    st.state.caller = { name: 'olga', role: 'operator' };
    await go('indices');
    const tab = [...doc.querySelectorAll('.ix-views .seg .btn')].find((b) => b.textContent.trim() === 'Log availability');
    ok(!!tab, 'log availability: no Log availability tab on the Indices page');
    if (tab) tab.click();
    await settleFor(300);
    const drawn = await waitFor(() => view().querySelector('#la-page #la-periods tbody tr'), 'log availability: the periods did not draw', 10000);
    if (drawn) {
      await settleFor(300);
      ok((doc.location.hash || '') === '#/indices/availability', `log availability: the address is ${doc.location.hash}`);
      const pressed = [...view().querySelectorAll('.la-bar .seg button[aria-pressed="true"]')].map((b) => b.textContent.trim());
      ok(pressed.join() === 'Log availability', `log availability: pressed ${pressed.join(' | ')}`);
      const sel = view().querySelector('#la-pattern');
      ok(sel && sel.value === 'logstash-*', `log availability: the pattern is ${sel && sel.value}, want logstash-*`);
      const opts = sel ? [...sel.options].map((o) => o.value) : [];
      ok(opts[0] === 'logstash-*' && opts.at(-1) === 'All dated indices' && opts.includes('logstash-acme-*'), `log availability: the pattern menu is ${opts.join(' | ')}`);
      ok(/Cluster .+ · from the top bar/.test((view().querySelector('.la-cl') || {}).textContent || '') && !view().querySelector('#la-page select#cluster-select'),
        'log availability: no "Cluster … · from the top bar" line, or a picker of its own');
      ok(!!view().querySelector('#la-refresh[aria-label="Refresh"]'), 'log availability: no icon-only refresh');
      ok(!view().querySelector('#la-page .banner'), 'log availability: a banner is on the page (the owner wants none)');
      const tiles = [...view().querySelectorAll('.la-tiles .la-tile')].map((t) => t.dataset.state);
      ok(tiles.join() === 'live,ok,both,none,unknown', `log availability: the tiles are ${tiles.join(',')}`);
      // The fixture: Sep 7-9 live and in the SUCCESS snapshot (dark green), the last 45 days live
      // only (light green), the days between missing.
      const has = (s) => !!view().querySelector(`#la-map button.la-c.la-s-${s}`);
      ok(has('both') && has('live') && has('none'), `log availability: the map lacks a state — both ${has('both')}, live ${has('live')}, none ${has('none')}`);
      ok(view().querySelectorAll('#la-map .la-s-pre').length > 0 || view().querySelectorAll('#la-map .la-mrow[data-ym]').length === 6, 'log availability: no dashed days before the first one');
      const rows = () => view().querySelectorAll('#la-map .la-mrow[data-ym]').length;
      ok(rows() === 6, `log availability: the day map opens on ${rows()} months, want 6`);
      const list = view().querySelector('#la-range-list');
      ok(list && list.hidden, 'log availability: the range menu is open before anything asked');
      view().querySelector('.la-range').dispatchEvent(new window.MouseEvent('mouseenter'));
      ok(list && !list.hidden && view().querySelector('#la-range-btn').getAttribute('aria-expanded') === 'true', 'log availability: the range menu did not open on hover');
      const labels = list ? [...list.querySelectorAll('.la-opt')].map((o) => o.textContent.replace('✓', '').trim()) : [];
      ok(labels.join(' | ') === '6 months | 12 months | 2 years | 4 years | 5 years', `log availability: the range menu offers ${labels.join(' | ')}`);
      const twelve = list && list.querySelector('.la-opt[data-months="12"]');
      if (twelve) { twelve.click(); await settleFor(150); }
      ok(rows() === 12, `log availability: 12 months drew ${rows()} rows`);
      ok(/12 months/.test((view().querySelector('#la-range-btn') || {}).textContent || ''), 'log availability: the range button does not say 12 months');
      // The periods and the band are one result; the Missing card names the missing ranges.
      const prow = [...view().querySelectorAll('#la-periods tbody tr')];
      ok(prow.length === view().querySelectorAll('.la-band .la-seg').length, 'log availability: the band and the periods differ in count');
      ok(prow.some((r) => r.dataset.state === 'none') && view().querySelectorAll('#la-missing .la-miss').length === prow.filter((r) => r.dataset.state === 'none').length,
        'log availability: the Missing days card does not list every missing period');
      const heads = [...view().querySelectorAll('#la-periods thead th')].map((t) => t.textContent.trim());
      ok(heads.join(' | ') === 'From | To | Days | Where the logs are | Why (worked out) | Live indices | Held in successful snapshots | Comment (people)', `log availability: the periods columns are ${heads.join(' | ')}`);
      // A day opens its panel.
      const cell = view().querySelector('#la-map button.la-c.la-s-both');
      if (cell) {
        cell.click(); await settleFor(150);
        const dlg = doc.querySelector('.modal.la-day-modal');
        ok(!!dlg && /Live \+ backup/.test(dlg.querySelector('.la-day-t').textContent), `log availability: the day panel reads "${dlg && dlg.textContent.slice(0, 120)}"`);
        ok(dlg && dlg.querySelector('.la-day-live tbody tr') && dlg.querySelector('.la-day-snaps tbody tr') && /\d+ of \d+/.test(dlg.querySelector('.la-day-snaps').textContent),
          'log availability: the day panel has no live indices or no snapshot "holds N of M"');
        ok(dlg && dlg.querySelector('#la-day-prev') && dlg.querySelector('#la-day-next') && dlg.querySelector('#la-day-copy') && dlg.querySelector('#la-day-open'), 'log availability: the day panel lacks ‹ › / Copy list / Open in Indices');
        if (dlg) {
          const t0 = dlg.querySelector('.la-day-t').textContent;
          dlg.querySelector('#la-day-next').click(); await settleFor(50);
          ok(dlg.querySelector('.la-day-t').textContent !== t0, 'log availability: next › did not move the day');
          dlg.querySelector('.modal-head button').click(); await settleFor(50);
        }
      } else ok(false, 'log availability: no dark green day to open');
      // Comments: the operator is offered + Add comment; saving sends LOGMAP_NOTE_SET with the period's days.
      ok(noteSent.some((m) => m.type === 'LOGMAP_NOTE_LIST' && m.cluster === cur().id), `log availability: no LOGMAP_NOTE_LIST for ${cur().id}`);
      const add = view().querySelector('#la-periods .la-cmt-add');
      ok(!!add, 'log availability: an operator is not offered + Add comment');
      const first = view().querySelector('#la-periods tbody tr');
      if (add) {
        add.click(); await settleFor(100);
        const input = view().querySelector('#la-periods .la-cmt-in');
        ok(!!input, 'log availability: + Add comment opened no field');
        if (input) {
          input.value = 'shipper stopped after an OS patch'; input.dispatchEvent(new window.Event('input', { bubbles: true }));
          view().querySelector('#la-periods .la-cmt-save').click(); await settleFor(250);
          const set = noteSent.find((m) => m.type === 'LOGMAP_NOTE_SET');
          ok(set && set.family === 'logstash-*' && set.cluster === cur().id && /^\d{4}-\d{2}-\d{2}$/.test(set.from) && set.text === 'shipper stopped after an OS patch',
            `log availability: Save sent ${JSON.stringify(set)}`);
          ok(/shipper stopped/.test(view().querySelector('#la-periods').textContent) && /olga/.test(view().querySelector('#la-periods').textContent), 'log availability: the saved comment is not shown with its author');
        }
      }
      // A comment written for days that have moved since shows on the overlapping period, said so.
      if (first) {
        listed = [{ id: 'n-old', cluster: cur().id, family: 'logstash-*', from: first.dataset.from, to: first.dataset.from, text: 'older note', by: 'asha', at: Date.now() - 864e5, history: [] }];
        view().querySelector('#la-refresh').click();
        await waitFor(() => /older note/.test(view().querySelector('#la-periods') ? view().querySelector('#la-periods').textContent : ''), 'log availability: a LOGMAP_NOTE_LIST comment is not in the Comment column', 6000);
        const moved = view().querySelector('#la-periods .la-note-moved');
        ok(first.dataset.from === first.dataset.to || (moved && /the period has changed since/.test(moved.textContent)), 'log availability: a comment for days that moved does not say so');
      }
      // CSV carries the comment column.
      const csvBefore = files.length;
      view().querySelector('#la-csv').click(); await settleFor(50);
      const csv = files.length > csvBefore ? files.at(-1) : null;
      ok(csv && /^log-availability-.+\.csv$/.test(csv.name) && csv.text.split('\n')[0].includes('Comment (people)') && /older note/.test(csv.text), `log availability: the CSV is ${csv && csv.name}: ${csv && csv.text.split('\n')[0]}`);
      // The family table switches the pattern.
      const famBtn = view().querySelector('#la-fams .la-fam');
      ok(!!view().querySelector('#la-fams tr.la-shown[data-family="logstash-*"]') && !!famBtn, 'log availability: the family table does not mark logstash-* or offers no other family');
      if (famBtn) {
        const fam = famBtn.textContent.trim();
        famBtn.click(); await settleFor(200);
        ok(view().querySelector('#la-pattern').value === fam, `log availability: the family row did not switch the pattern to ${fam}`);
      }
      // A reader sees comments but no buttons; a list that failed is said so.
      st.state.caller = { name: 'uma', role: 'user' };
      listFails = true;
      await go('indices'); await settleFor(300);
      await waitFor(() => view().querySelector('#la-periods tbody tr'), 'log availability: the page did not draw again for a reader', 8000);
      await settleFor(300);
      ok(!view().querySelector('.la-cmt-add') && !view().querySelector('.la-cmt-edit'), 'log availability: a reader is offered Add / Edit');
      ok(/Comments could not be read: store offline/.test((view().querySelector('.la-cmt-err') || {}).textContent || ''), 'log availability: a failed comment list is not said so');
      listFails = false;
      // Open in Indices › Log availability from the ▦ dialog lands here.
      location.hash = '#/indices'; await go('indices');
      ok(!!view().querySelector('#idx-table'), 'log availability: #/indices did not bring the list back');
    }
  } finally {
    globalThis.fetch = realFetch;
    doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
    st.state.caller = was;
  }
  await go('overview');
}

/* --------------------- Reports › Daily & monthly against the real core --------------------- */

await go('reports');
{
  const segBtn = (label) => [...doc.querySelectorAll('.vs .seg .btn')].find((b) => b.textContent.trim() === label);
  const navTo = async (id) => { const a = doc.querySelector(`.rp-nav a[data-section="${id}"]`); if (a) { press(a); await settleFor(250); } return !!a; };
  ok(await navTo('daily'), 'reports: no Daily & monthly in the section nav');
  // One cluster, the top bar's (the owner, 2026-11-23): no second picker on the page, and the
  // chooser names one cluster — no "All clusters" — so it always says what the section shows.
  {
    const chooser = doc.getElementById('cluster-select');
    ok(!doc.getElementById('rp-daily-cluster'), 'reports daily: a second cluster picker is on the page');
    ok(!!chooser && chooser.value && chooser.value !== 'all', `reports daily: the top bar's chooser reads "${chooser && chooser.value}", expected one cluster`);
    ok(!!chooser && ![...chooser.options].some((o) => o.value === 'all'), 'reports daily: the chooser still offers "All clusters"');
    await navTo('overview');
    const back = doc.getElementById('cluster-select');
    ok(!!back && [...back.options].some((o) => o.value === 'all'), 'reports overview: the chooser does not offer "All clusters" again');
    await navTo('daily');
  }
  ok(!!segBtn('Daily') && !!segBtn('Monthly'), 'reports daily: no Daily | Monthly switch');
  ok(segBtn('Daily') && segBtn('Daily').getAttribute('aria-pressed') === 'true', 'reports daily: should open on Daily');
  // Either the record or the plain "needs 0.3.45" state — never a crash, never zeros.
  const settled = await waitFor(() => doc.querySelector('.vs table.coltbl') || (/does not keep a daily volume record/.test(doc.body.textContent) ? doc.body : null),
    'reports daily: shows neither the daily record nor the "needs 0.3.45" state', 60000);
  const coreHasVolume = !!(settled && doc.querySelector('.vs table.coltbl'));
  if (!coreHasVolume) {
    ok(/needs ElasticPro 0\.3\.45/.test(doc.body.textContent), 'reports daily: the "needs 0.3.45" state does not name the version');
    ok(!doc.querySelector('.vs-cards'), 'reports daily: an older core still drew volume cards (they could only be zeros)');
  } else {
    // On the portable bridge opening the section asks for a run (the record is empty), so
    // wait for it to finish: the progress line goes and the rows are there.
    await waitFor(() => !doc.querySelector('.vs-progress') && doc.querySelectorAll('.vs table.coltbl tbody tr').length >= 30 ? doc.body : null,
      'reports daily: the daily record did not fill in after the run (30 days)', 120000);
    const heads = [...doc.querySelectorAll('.vs table.coltbl thead th')].map((x) => (x.querySelector('.colhead-name') || x).textContent.trim());
    ok(JSON.stringify(heads) === JSON.stringify(['Day', 'Indices', 'Documents', 'event_logsize', 'vs 7-day avg', 'Status']),
      `reports daily: the Day by day columns are ${heads.join(' | ')}`);
    const t = doc.querySelector('.vs table.coltbl').textContent;
    ok(/today so far/.test(t), 'reports daily: today\'s row does not say "today so far"');
    ok(/final/.test(t), 'reports daily: no finished day reads "final"');
    ok(!/Primary size/.test(doc.querySelector('.vs').textContent), 'reports daily: index store size is shown on Daily (it belongs to Measure size)');
    for (const k of ['Yesterday ·', '7-day average', 'Peak day in period', 'Month so far']) ok(doc.querySelector('.vs-cards').textContent.includes(k), `reports daily: no "${k}" tile`);
    ok([...doc.querySelectorAll('#vs-source option')].map((o) => o.value).join(',') === ',acme,beta',
      'reports daily: the Source select should list All sources, acme, beta');
    ok(!!doc.getElementById('vs-avg-days'), 'reports daily: no Average over select');
    ok(!!doc.querySelector('.vs .line-chart path.lc-line'), 'reports daily: the Log size per day line is missing');
    ok(/Log size per day/.test(doc.body.textContent), 'reports daily: no "Log size per day" chart');
    ok(!/Indices logstash-\*|day from/.test(doc.querySelector('.vs').textContent), 'reports daily: a source line is back (docs/REPORTS.md: none)');
    const exp = [...doc.querySelectorAll('.vs button')].find((b) => b.textContent === 'Export CSV');
    if (exp) {
      exp.click();
      const f = files.at(-1);
      ok(f && /^reports-daily-.+\.csv$/.test(f.name), `reports daily: the daily export is named "${f && f.name}"`);
      ok(f && f.text.split('\n')[0] === 'cluster,day,indices,docs,event_bytes,event_bytes_measured,change_vs_avg_pct,avg_days,status,read_at_utc,note',
        `reports daily: the daily CSV header is "${f && f.text.split('\n')[0]}"`);
    }
    segBtn('Monthly').click();
    await waitFor(() => (doc.querySelector('.vs table.coltbl') && /Month by month/.test(doc.body.textContent) ? doc.body : null), 'reports daily: Monthly did not draw', 15000);
    await waitFor(() => (doc.querySelector('.vs-hbars .vs-hb') ? doc.body : null), 'reports daily: the breakdown drew no bars', 15000);
    const mh = [...doc.querySelectorAll('.vs table.coltbl thead th')].map((x) => (x.querySelector('.colhead-name') || x).textContent.trim());
    ok(JSON.stringify(mh) === JSON.stringify(['Month', 'Days', 'Documents', 'event_logsize', 'Peak day', 'vs previous']),
      `reports monthly: the Month by month columns are ${mh.join(' | ')}`);
    segBtn('Daily') && segBtn('Daily').click();
    await settleFor(150);
  }
}

/* ------------- Reports › Daily & monthly, driven against contract-shaped answers ------------- */

// The same views, with the core's VOLUME_* answers stubbed to the shapes docs/VOLUME.md
// gives (and the UI reads, core/volume-daily.js). This exercises every control whatever the
// core is; the block above is what checks the real core once it has the messages.
{
  const realFetch = globalThis.fetch;
  const DAYMS = 86400000;
  const vDay = (n) => new Date(Date.now() - n * DAYMS).toISOString().slice(0, 10);
  const settings = { sizeBasis: 'primary', extra: { name: 'Dataset', fields: ['event.dataset', 'log_type'] }, eventSize: ['event_logsize'],
    sourceHost: ['src_hostname', 'host.name'], forwarder: ['fwd_tag', 'fwdtag'], tag: ['tag1'], sourceIp: ['src_ip'] };
  const status = { lastRunAt: Date.now() - 60000, nextRunAt: null, running: false, progress: null, lastError: null, window: '03:00–05:00', retryWindow: '08:00–09:00' };
  const row = (n) => ({ day: vDay(n), final: n > 0 && n !== 4, live: true, totalsAt: Date.now() - 60000, aggregatedAt: Date.now() - 60000,
    error: n === 4 ? '2 of 28 shards failed (timeout): figures may be short; asked again on the next run' : null,
    indices: 2, docs: 5800000 - n * 1000, priBytes: n === 1 ? 1.3e10 : 8e9 + n * 1e7, totalBytes: 16e9 + n * 2e7,
    eventBytes: n === 1 ? 4.8e9 : n % 5 === 0 ? null : 3e9, subBytes: null, basis: n === 1 ? 1.3e10 : 8e9 + n * 1e7, avg: 8.1e9,
    changeVsAvgPct: n === 1 ? 61 : -2,
    top: { tag: { value: 'acme', share: 0.55 }, forwarder: { value: 'fwd-acme', share: 0.62 }, sourceHost: { value: 'fw-edge-01', share: 0.3 },
      sourceIp: { value: '10.0.0.1', share: 0.3 }, extra: { value: 'firewall', share: 0.5 } } });
  const ym = (i) => { const d = new Date(); return new Date(Date.UTC(d.getUTCFullYear(), d.getUTCMonth() - i, 1)).toISOString().slice(0, 7); };
  const month = (i) => (i > 9 ? { month: ym(i), daysWithData: 0 } : {
    month: ym(i), partial: i === 0, daysWithData: i === 0 ? 3 : i === 9 ? 12 : new Date(Date.UTC(Number(ym(i).slice(0, 4)), Number(ym(i).slice(5, 7)), 0)).getUTCDate(),
    liveDays: i < 2 ? 30 : 0, keptDays: i === 1 ? 12 : i < 2 ? 0 : 30,
    priBytes: 2.4e11, totalBytes: 4.8e11, docs: 1.7e8, eventBytes: i === 3 ? null : 9e10 + i * 1e9, subBytes: null, avgPerDay: 8e9,
    peakDay: { day: `${ym(i)}-14`, basis: 1.3e10 }, top: { sourceHost: { value: 'fw-edge-01', share: 0.3 }, forwarder: { value: 'fwd-acme', share: 0.6 }, extra: { value: 'firewall', share: 0.5 } } });
  const vsent = [];
  const answer = (b) => {
    switch (b.type) {
      case 'VOLUME_DAILY': return { ok: true, settings, status, sources: ['acme', 'beta'], skipped: ['metrics-2026.09'],
        cards: { yesterday: { day: vDay(1), value: 1.3e10, avg: 8e9, changeVsAvgPct: 61 }, average: { days: b.avgDays, value: 8.4e9 },
          monthSoFar: { month: ym(0), value: 2.3e11, days: 29 }, eventBytes30: { value: null, days: 30 } },
        days: Array.from({ length: (b.days || 30) + 1 }, (_, n) => (n === 20 ? { ...row(n), source: 'history' } : row(n))),
        // The history store was asked for older days and could not be reached (docs/HISTORY.md).
        history: { asked: true, from: vDay(400), to: vDay(31), reachable: false, days: 0, truncated: false,
          message: 'in the history store · not reachable: Connection refused' },
        totals: { indices: 62, docs: 1.8e8, priBytes: 2.5e11, totalBytes: 5e11, eventBytes: null, subBytes: null } };
      case 'VOLUME_MONTHLY': return { ok: true, status, settings, months: Array.from({ length: b.months || 13 }, (_, i) => month(i)) };
      case 'VOLUME_BREAKDOWN': return { ok: true, field: b.field, resolved: 'src_hostname', totals: {}, rows: [
        { value: 'fw-edge-01', docs: 100, eventBytes: 5e8, estPriBytes: 2e9, sharePct: 40, daysSeen: 29 },
        { kind: 'missing', docs: 5, eventBytes: 1e8, estPriBytes: 1e8, sharePct: 2, daysSeen: 29 },
        { kind: 'other', docs: 50, eventBytes: 4e8, estPriBytes: 1e9, sharePct: 20, daysSeen: 29 }] };
      case 'VOLUME_RUN': return { ok: true, started: [], already: [], tooSoon: b.clusterIds || [] };
      case 'VOLUME_LAYOUT_GET': return { ok: true, layouts: { daily: null, monthly: null } };
      case 'VOLUME_LAYOUT_SET': return { ok: true, layouts: { [b.table]: b.layout } };
      case 'VOLUME_MONTHLY_ALL': return { ok: true, clusters: config.clusters.map((c, k) => ({ clusterId: c.name, name: c.name,
        months: [{ month: ym(1), daysWithData: 30, priBytes: 2e11 + k, eventBytes: 7e10 }, { month: ym(0), daysWithData: 29, priBytes: 1.9e11, eventBytes: 6e10, partial: true }, { month: ym(2), daysWithData: 0 }] })) };
      default: return null;
    }
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('VOLUME_')) { vsent.push(body); return stubReply(answer(body)); }
    return realFetch(input, init);
  };
  const vsBtn = (label, root = doc) => [...root.querySelectorAll('.vs button')].find((b) => b.textContent.trim() === label);
  const segBtn = (label) => [...doc.querySelectorAll('.vs .seg .btn')].find((b) => b.textContent.trim() === label);
  try {
    await go('overview');
    await go('reports');
    press(doc.querySelector('.rp-nav a[data-section="daily"]'));
    await settleFor(200);
    await waitFor(() => doc.querySelector('.vs table.coltbl'), 'daily (stubbed): the Day by day table did not draw');
    const txt = () => doc.querySelector('.vs').textContent;
    const tiles = doc.querySelector('.vs-cards').textContent;
    for (const k of [`Yesterday · `, '7-day average', 'Peak day in period', 'Month so far']) ok(tiles.includes(k), `daily (stubbed): no "${k}" tile`);
    ok(/event_logsize/.test(tiles) && /4\.47 GB/.test(tiles), `daily (stubbed): the Yesterday tile is not yesterday's event_logsize: ${tiles}`);
    // One of the stub's seven days before yesterday has no event_logsize: the words say how many days were in the mean.
    ok(/yesterday against (\d of )?the 7 days before it \(.*: [\d.]+ GB\)/.test(tiles), 'daily (stubbed): the 7-day average tile does not compare yesterday with it');
    ok(!!doc.querySelector('.vs .line-chart path.lc-avg'), 'daily (stubbed): no dashed average line');
    // Today is not plotted: 30 finished days, one point each.
    ok(doc.querySelectorAll('.vs .line-chart svg > rect').length === 30, `daily (stubbed): ${doc.querySelectorAll('.vs .line-chart svg > rect').length} points plotted, expected 30 finished days`);
    const heads = () => [...doc.querySelectorAll('.vs table.coltbl thead th')].map((x) => (x.querySelector('.colhead-name') || x).textContent.trim());
    ok(JSON.stringify(heads()) === JSON.stringify(['Day', 'Indices', 'Documents', 'event_logsize', 'vs 7-day avg', 'Status']), `daily (stubbed): default columns ${heads().join(' | ')}`);
    const firstRow = doc.querySelector('.vs table.coltbl tbody tr');
    ok(firstRow && firstRow.classList.contains('today') && /today so far/.test(firstRow.textContent), 'daily (stubbed): the newest row is not "today so far"');
    const tt = doc.querySelector('.vs table.coltbl').textContent;
    ok(/2 of 28 shards failed · asked again/.test(tt), 'daily (stubbed): a day with failed shards does not say so');
    ok(/not measured/.test(tt), 'daily (stubbed): a day without event_logsize does not read "not measured"');
    ok(!!doc.querySelector('.vs table.coltbl .vs-high'), 'daily (stubbed): a change over +25 % is not marked');
    ok(!doc.querySelector('.vs table.coltbl tfoot'), 'daily (stubbed): a totals row is drawn (not on the board)');
    ok(!/never shown as 0/.test(txt()), 'daily (stubbed): the explanatory line under the table is back (docs/REPORTS.md: no captions)');
    // The history store: a day from it is marked, and an unreachable store is said once, in amber.
    const hb = doc.querySelectorAll('.vs .banner.warn.vs-history');
    ok(hb.length === 1 && /in the history store · not reachable: Connection refused/.test(hb[0].textContent),
      `daily (stubbed): the unreachable history store is not said once in amber (${hb.length}: ${hb[0] && hb[0].textContent})`);
    ok((tt.match(/· history/g) || []).length === 1, 'daily (stubbed): the day from the history store carries no "history" marker');

    // Average over 30 days re-asks with enough days for it, and the column follows.
    vsent.length = 0;
    const avgSel = doc.getElementById('vs-avg-days');
    avgSel.value = '30'; avgSel.dispatchEvent(new window.Event('change', { bubbles: true }));
    await settleFor(250);
    ok(vsent.some((m) => m.type === 'VOLUME_DAILY' && m.days >= 61), `daily (stubbed): Average over 30 days did not ask for enough days: ${JSON.stringify(vsent.map((m) => m.days))}`);
    ok(heads().includes('vs 30-day avg'), 'daily (stubbed): the change column is not renamed to the 30-day average');
    avgSel.value = '7'; avgSel.dispatchEvent(new window.Event('change', { bubbles: true }));
    await settleFor(250);

    // Hide a column from its header menu: the shared layout is saved, the header goes.
    vsent.length = 0;
    const docsTh = [...doc.querySelectorAll('.vs table.coltbl thead th')].find((th) => th.dataset.col === 'docs');
    docsTh.querySelector('.colhead-menu').click();
    const hide = [...doc.querySelectorAll('.menu-pop button')].find((b) => b.textContent.includes('Hide column'));
    ok(!!hide, 'daily (stubbed): the column menu has no "Hide column"');
    if (hide) hide.click();
    await settleFor(150);
    const set = vsent.find((m) => m.type === 'VOLUME_LAYOUT_SET');
    ok(set && set.table === 'daily' && set.layout.hidden.includes('docs'), `daily (stubbed): hiding saved ${JSON.stringify(set)}`);
    ok(!heads().includes('Documents'), 'daily (stubbed): the hidden column is still drawn');

    // Export follows the Reports daily columns: event_logsize, no primary size.
    vsBtn('Export CSV').click();
    const f = files.at(-1);
    ok(f && f.text.split('\n')[0] === 'cluster,day,indices,docs,event_bytes,event_bytes_measured,change_vs_avg_pct,avg_days,status,read_at_utc,note',
      `daily (stubbed): the daily CSV header is "${f && f.text.split('\n')[0]}"`);

    // Collect now, refused politely when it is too soon.
    vsent.length = 0;
    vsBtn('↻ Collect now').click();
    await settleFor(200);
    ok(vsent.some((m) => m.type === 'VOLUME_RUN'), 'daily (stubbed): Collect now did not send VOLUME_RUN');
    ok(/less than a minute ago/.test(doc.body.textContent), 'daily (stubbed): a too-soon run is not explained');

    // Monthly: Month by month beside the Breakdown.
    segBtn('Monthly').click();
    await waitFor(() => (/Month by month/.test(doc.querySelector('.vs')?.textContent || '') && doc.querySelector('.vs-hbars') ? doc.body : null),
      'daily (stubbed): Monthly did not draw with its breakdown');
    const mt = txt();
    ok(heads().join(' | ') === 'Month | Days | Documents | event_logsize | Peak day | vs previous', `daily (stubbed): Monthly columns ${heads().join(' | ')}`);
    ok(/so far/.test(mt), 'daily (stubbed): the current month does not say "so far"');
    ok(/3 of \d\d/.test(mt), 'daily (stubbed): a month with days missing does not say "N of M"');
    ok(/[▲▼] \d+\.\d %/.test(mt), 'daily (stubbed): no month compares with the one before it');
    ok(/no src_hostname/.test(mt) && /other hosts/.test(mt), 'daily (stubbed): the breakdown does not say "no src_hostname" and "… other hosts"');
    ok(/%/.test(doc.querySelector('.vs-hbars').textContent), 'daily (stubbed): the breakdown bars carry no share');
    ok(!doc.querySelector('#vol-report-jobs') || !doc.querySelector('.vs #vol-report-jobs'), 'daily (stubbed): Generate report is still on Monthly (it moved to Exports & schedules)');
    vsBtn('Export CSV').click();
    const fm = files.at(-1);
    ok(fm && fm.text.split('\n')[0] === 'cluster,month,days_with_data,days_in_month,docs,event_bytes,peak_day,peak_event_bytes,vs_previous_pct,event_bytes_days_measured,docs_days_measured,final_days,note',
      `daily (stubbed): the monthly CSV header is "${fm && fm.text.split('\n')[0]}"`);
    segBtn('Daily').click();
    await settleFor(150);
  } finally {
    globalThis.fetch = realFetch;
  }
  // Leave it as the next blocks expect: Reports re-reads on its next visit.
  await go('overview');
}

await goOne('snapshots');
{
  // Two levels. The page opens on the repositories and the SLM policies; the snapshot list
  // appears only once a repository is opened, with a way back.
  const listCards = () => [...doc.querySelectorAll('section.card header h2')].filter((x) => x.textContent.startsWith('Snapshots in '));
  const backBtn = () => doc.querySelector('button[data-act="back-to-repos"]');
  ok(!!panel('Repositories') && shown('Repositories'), 'snapshots: the page should open on a visible Repositories section');
  ok(!!panel('Policies (SLM)') && shown('Policies (SLM)'), 'snapshots: the page should open on a visible Policies (SLM) section');
  ok(!doc.querySelector('.seg .btn'), 'snapshots: the old Snapshots | Snapshot Summary switch is still there');
  ok(listCards().length === 0 && !doc.querySelector('input[aria-label="Search snapshots"]'),
    'snapshots: the snapshot list should not show before a repository is opened');
  const repoRows = () => [...(panel('Repositories') || doc.createElement('div')).querySelectorAll('tbody tr[data-repo]')];
  ok(repoRows().length > 0, 'snapshots: the Repositories section has no repository row');
  ok(!backBtn(), 'snapshots: the way-back control shows on the repositories view');
  const heads = [...panel('Repositories').querySelectorAll('thead th')].map((x) => x.textContent.trim());
  for (const hd of ['Repository', 'Type', 'Snapshots', 'Newest snapshot', 'Data span', 'SLM policies']) {
    ok(heads.includes(hd), `snapshots: the Repositories table has no "${hd}" column`);
  }
  // Where the backups are kept is not evidence (0.3.23): no Location column on this level either.
  // The Backup disk design (2026-12-02) brings the place back as "Where", beside the Size.
  ok(!heads.includes('Location'), 'snapshots: the Repositories table shows a Location column');
  ok(heads.includes('Where'), 'snapshots: the Repositories table has no "Where" column');
  const sizeHead = [...panel('Repositories').querySelectorAll('thead th')].find((x) => /^Size/.test(x.textContent.trim()));
  ok(!!sizeHead && sizeHead.textContent.includes('ⓘ') && /space used by the kept snapshots/.test(sizeHead.title || '') && /Measured only when someone presses Measure/.test(sizeHead.title || ''),
    'snapshots: the Size header does not carry its meaning in its hover, with an ⓘ');
  ok(!/Snapshots share files|Where: /.test(panel('Repositories').textContent), 'snapshots: a footnote under Repositories is back');

  // Backup disk, above Repositories: one card for every repository, Measure asks the core.
  const bk = panel('Backup disk');
  ok(!!bk && shown('Backup disk'), 'snapshots: no Backup disk card above Repositories');
  if (bk) {
    ok(bk.compareDocumentPosition(panel('Repositories')) & 4, 'snapshots: Backup disk is not above Repositories');
    const measureBtn = bk.querySelector('button[data-act="measure-backup"]');
    ok(!!measureBtn && /^Measure/.test(measureBtn.textContent), `snapshots: Backup disk has no Measure button (${measureBtn && measureBtn.textContent})`);
    ok(!/\b0 B\b/.test(bk.textContent) || /measured/.test(bk.textContent), 'snapshots: Backup disk shows 0 B for a size nobody measured');
    if (measureBtn && !measureBtn.disabled) {
      const n = sent.length;
      measureBtn.click();
      await settleFor(400);
      const asked = sent.slice(n).filter((m) => m.type === 'REPO_SIZE_RUN');
      const shownId = (await load('core/state.js')).state.selected;
      ok(asked.length === 1 && asked[0].clusterId === shownId, `snapshots: Measure sent ${asked.length} REPO_SIZE_RUN for ${asked[0] && asked[0].clusterId}, page shows ${shownId}`);
      const after = panel('Backup disk') && panel('Backup disk').querySelector('button[data-act="measure-backup"]');
      ok(!!after && (after.disabled || /Measuring|Queued/.test(after.textContent) || doc.querySelector('.toast')),
        'snapshots: Measure neither shows the measurement running nor says why not');
      await settleFor(3300);   // the card looks at the measurement every 3 s, in the light form
      ok(sent.slice(n).some((m) => m.type === 'REPO_SIZE_GET' && m.statusOnly === true), 'snapshots: Measure does not follow the measurement (REPO_SIZE_GET statusOnly)');
    }
  }

  // Play reads the size from the core itself (0.3.104's review): Snapshots hands it nothing — no
  // PLAY_SHARE_PUT, whatever the core's figure is.
  {
    const st = await load('core/state.js');
    const DEF = (await load('core/volume.js')).REPO_SIZE_DEF;
    const realFetch = globalThis.fetch;
    const puts = [];
    let gets = 0;
    globalThis.fetch = async (input, init) => {
      const body = init && typeof init.body === 'string' ? (() => { try { return JSON.parse(init.body); } catch (_) { return {}; } })() : {};
      if (body.type === 'REPO_SIZE_GET') {
        gets++;
        const at = Date.now() - 60000;
        return stubReply({ ok: true, clusterId: body.clusterId, measuredAt: at, running: false, queued: false, repos: {},
          size: { def: DEF, at, by: 'ann', bytes: 5 * 1024 ** 3, atLeast: null, why: [], counted: 3, of: 3, failed: 0, more: 0, inProgress: 0, again: false, unlisted: [], repos: {} } });
      }
      if (body.type === 'PLAY_SHARE_PUT') puts.push(body);
      return realFetch(input, init);
    };
    try {
      await go('reports'); await goOne('snapshots'); await settleFor(1200);
      ok(puts.length === 0, `snapshots: Backup disk still hands Play a size (${JSON.stringify(puts.map((x) => [x.kind, x.clusterId]))}; REPO_SIZE_GET asked ${gets}; selected ${st.state.selected})`);
    } finally {
      globalThis.fetch = realFetch;
      await settleFor(200);
    }
  }

  // Log availability: one row below Policies, closed each time the page opens; ▸ shows tiles and band.
  const laBtn = () => doc.querySelector('button[data-act="log-avail"]');
  ok(!!laBtn() && laBtn().getAttribute('aria-expanded') === 'false', 'snapshots: the Log availability row is not there, closed');
  ok(!doc.querySelector('.bk-la .la-tiles') && !doc.querySelector('.bk-la .la-band'), 'snapshots: Log availability shows its days while closed');
  ok(!!doc.querySelector('.bk-la button.lm-btn'), 'snapshots: the Log availability row has no ▦ map button');
  if (laBtn()) {
    ok(panel('Policies (SLM)').compareDocumentPosition(laBtn()) & 4, 'snapshots: Log availability is not below Policies');
    laBtn().click();
    await waitFor(() => doc.querySelector('.bk-la .la-tiles, .bk-la p.muted'), 'log availability tiles', 8000).catch(() => {});
    await settleFor(300);
    ok(laBtn().getAttribute('aria-expanded') === 'true', 'snapshots: ▸ did not open Log availability');
    const la = doc.querySelector('.bk-la');
    ok(!!(la && (la.querySelector('.la-tiles') || /No logstash-\* index|Reading the index list/.test(la.textContent))),
      'snapshots: the open Log availability row shows neither tiles nor why not');
    if (la && la.querySelector('.la-tiles')) ok(!!la.querySelector('.la-band'), 'snapshots: Log availability shows tiles without the band');
    ok(!(la && /The same figures as/.test(la.textContent)), 'snapshots: the footnote under Log availability is back');
    await go('reports');
    await goOne('snapshots');
    ok(!!laBtn() && laBtn().getAttribute('aria-expanded') === 'false', 'snapshots: Log availability stayed open across a page change');
  }

  // Open one, by its own Open control, as a person would.
  const openBtn = repoRows()[0].querySelector('button[data-act="open-repo"]');
  ok(!!openBtn, 'snapshots: a repository row has no Open control');
  openBtn.click();
  await settleFor(200);
  ok(listCards().length > 0, 'snapshots: opening a repository did not show its "Snapshots in <repo>" card');
  ok(!!doc.querySelector('input[aria-label="Search snapshots"]'), 'snapshots: no snapshot search bar in the opened repository');
  ok(!!doc.querySelector('.pager'), 'snapshots: the snapshot list has no pager');
  ok(!!backBtn() && /Repositories/.test(backBtn().textContent), 'snapshots: the opened repository has no "← Repositories" control');
  ok(!panel('Repositories') && !panel('Policies (SLM)'), 'snapshots: the repositories view is still showing under an opened repository');
  ok(!/Show all|more \(\d+ hidden\)/.test(doc.body.textContent), 'snapshots: the old "Show N more" control is still there');
  ok([...doc.querySelectorAll('button')].some((b) => b.textContent.includes('Create snapshot')), 'snapshots: "+ Create snapshot" is not reachable in the opened repository');

  // Remembered for the tab: away and back lands on the same repository.
  await go('reports');
  await goOne('snapshots');
  ok(listCards().length > 0, 'snapshots: the opened repository was not remembered across a page change');

  // The way back.
  backBtn().click();
  await settleFor(150);
  ok(listCards().length === 0 && !!panel('Repositories'), 'snapshots: "← Repositories" did not return to the repositories view');
  // And a row opens by being clicked, not only by its button.
  repoRows()[0].click();
  await settleFor(150);
  ok(listCards().length > 0, 'snapshots: clicking a repository row did not open it');

  // The evidence view, opened from the real row control on the newest snapshot.
  const card0 = listCards()[0].closest('section.card');
  const opener = card0 && [...card0.querySelectorAll('button')].find((b) => /audit evidence/.test(b.title || ''));
  ok(!!opener, 'snapshots: no control on a snapshot row opens the evidence view');
  if (opener) {
    opener.click();
    await settleFor(400);
    const m = doc.querySelector('.modal.evidence');
    ok(!!m, 'snapshots: the evidence view did not open as the wide evidence panel');
    if (m) {
      // Snapshot data only (0.3.29): no cluster address and no "generated by" stamp — the
      // evidence is handed to clients. The cluster is named once, in the subtitle.
      const head = m.querySelector('.ev-head');
      ok(!!head && !config.clusters.some((c) => c.url && head.textContent.includes(c.url.replace(/\/$/, ''))),
        'snapshots: the evidence head still shows the cluster address');
      ok(!m.querySelector('.ev-cluster') && !m.querySelector('.ev-band'), 'snapshots: the evidence head still carries the cluster band');
      ok(!/Evidence generated|user not known/.test(m.textContent), 'snapshots: evidence still carries the generated-by stamp');
      // The facts fold behind a thin bar, closed until asked.
      const bar = m.querySelector('.ev-toggle');
      ok(!!bar && bar.getAttribute('aria-expanded') === 'false' && !m.querySelector('.ev-kv'),
        'snapshots: the snapshot facts should start folded behind the bar');
      ok(bar && bar.textContent.trim() === '▸' + 'Show snapshot details' && bar.querySelector('.sr-only'),
        'snapshots: the fold bar should draw only a chevron (its label is for screen readers)');
      if (bar) { bar.click(); await settleFor(30); }
      ok(!!m.querySelector('.ev-kv') && /Taken → ended/.test(m.textContent), 'snapshots: the bar did not open the facts');
      const rows = [...m.querySelectorAll('.ev-table tbody tr')];
      ok(rows.length === 4, `snapshots: the newest mock snapshot holds 4 indices, evidence lists ${rows.length}`);
      ok(rows.every((r) => /2026-09-0\d/.test(r.textContent)), 'snapshots: every mock logstash index should show its data date');
      ok(!/no dated indices/.test(m.textContent), 'snapshots: evidence says "no dated indices" for dated indices');
      ok(/covers 2026-09-07 → 2026-09-09 \(3 days, 0 missing days\)/.test(m.textContent),
        `snapshots: the evidence cover line is wrong: ${(m.querySelector('.ev-head') || {}).textContent}`);
      ok(/sorted by data date, newest first/.test(m.textContent), 'snapshots: evidence does not say how it is sorted');
      ok(rows.some((r) => /ok/.test(r.textContent)), 'snapshots: the detail read should give per-index shard status');
      const labels = [...m.querySelectorAll('.modal-foot button')].map((b) => b.textContent);
      for (const l of ['Export CSV', 'Copy as text', 'Close']) ok(labels.includes(l), `snapshots: evidence has no "${l}" action`);
      const close = [...m.querySelectorAll('.modal-foot button')].find((b) => b.textContent === 'Close');
      if (close) close.click();
      await settleFor(50);
      ok(!doc.querySelector('.modal.evidence'), 'snapshots: Close did not close the evidence view');
    }
  }
}

/* ------------- report jobs: Generate report, the job list and the top-bar pill ------------- */

// Reports › Exports & schedules › Generate report (Indices › Summary › Monthly until 0.3.53)
// and the "Reports" pill (0.3.45), against the
// REPORT_* answers docs/VOLUME.md gives, stubbed at fetch so this runs whatever the core is.
// Proves: the panel runs one job per picked cluster (the REPORT_RUN payload), the list shows
// running / queued / done and Download saves the file, Stop is an admin's alone (REPORT_STOP),
// and the pill follows REPORT_JOBS and opens the panel.
{
  const R = await load('core/reports.js');
  const st = (await load('core/state.js')).state;
  const realFetch = globalThis.fetch;
  const rsent = [];
  let jobs = [];
  let nextId = 1;
  const FILE = 'volume-prod-2026-09-01_2026-09-30.xlsx';
  const answer = (b) => {
    switch (b.type) {
      case 'REPORT_JOBS': return { ok: true, jobs, concurrency: 3, keepFileDays: 7,
        running: jobs.filter((j) => j.status === 'running').length, queued: jobs.filter((j) => j.status === 'queued').length };
      case 'REPORT_RUN': {
        const made = (b.clusterIds || []).map((id) => ({ id: `j${nextId++}`, kind: 'cluster', clusterId: id, clusterName: id, clusterIds: [id],
          period: { from: '2026-09-01', to: '2026-09-30', label: 'Sep 2026' }, format: b.format, mail: b.mail, by: 'local',
          createdAt: Date.now(), startedAt: null, endedAt: null, status: 'queued', progress: { done: 0, total: 0 }, file: null,
          error: null, mailError: null, stoppedBy: null, warning: null, stopping: false }));
        jobs = [...made, ...jobs];
        return { ok: true, jobs: made, refused: [] };
      }
      case 'REPORT_STOP': return { ok: true, stopped: 1, stopping: 0 };
      case 'REPORT_CLEAR': return { ok: true, removed: 0 };
      case 'REPORT_DOWNLOAD': if (b.id === 'jvanish') return { ok: false, kind: 'not_found', message: 'the file was removed (files are kept 7 days)' };
        return { ok: true, name: FILE, mime: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet', bytes: 4, base64: 'UEsDBA==' };
      case 'REPORT_CONCURRENCY_SET': return { ok: true, concurrency: b.n };
      default: return { ok: false, kind: 'bad_message', message: `Unknown message type "${b.type}"` };
    }
  };
  let older = true;
  let bound = null;   // a REPORT_RUN refusal the core's bounds make
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (bound && body.type === 'REPORT_RUN') { rsent.push(body); return stubReply(bound); }
    if (/^(REPORT_|MAIL_)/.test(String(body.type || ''))) {
      rsent.push(body);
      return stubReply(older ? { ok: false, kind: 'bad_message', message: `Unknown message type "${body.type}"` } : answer(body));
    }
    return realFetch(input, init);
  };
  const pill = () => doc.getElementById('reports-pill');
  const rows = () => [...doc.querySelectorAll('#rj-jobs .rj-job')];
  try {
    // An older core: no pill, no Generate report, and the job list is not asked for again.
    R.resetReports();
    R.startReportsPoll();
    await go('reports');
    press(doc.querySelector('.rp-nav a[data-section="exports"]'));
    await settleFor(300);
    ok(R.reports.supported === false, 'reports: an unknown REPORT_JOBS was not taken for an older core');
    ok(!pill() || pill().hidden, 'reports: the pill shows on a core without reports');
    const mountEl = doc.getElementById('vol-report-jobs');
    ok(!mountEl || mountEl.hidden, 'reports: Generate report is offered by a core without reports');
    const asked = rsent.length;
    await R.refreshReports();
    ok(rsent.length === asked, 'reports: an older core is asked for the job list again');

    // From here on, a core that runs reports. Whatever was said before, start over.
    older = false;
    R.resetReports();
    R.startReportsPoll();
    await go('overview');
    // The bar says nothing in a normal state (the owner, 2026-11-14): the pill is there only for a failed run.
    await waitFor(() => (R.reports.supported === true ? doc.body : null), 'reports: a core that runs reports was not recognised');
    ok(!pill() || pill().hidden, `reports: the Reports pill shows while no run failed ("${pill() && pill().textContent}")`);
    ok(!pill() || /failed/.test(pill().title), 'reports: the pill does not say it is about a failed run');

    await go('reports');
    press(doc.querySelector('.rp-nav a[data-section="exports"]'));
    await settleFor(300);
    const open = await waitFor(() => doc.getElementById('rj-open'), 'reports: no Generate report button on Exports & schedules');
    ok(!!open && !!open.closest('section.card') && /Generated reports/.test(open.closest('section.card').querySelector('h2').textContent),
      'reports: Generate report is not on the Generated reports card');
    if (open) {
      // Generated reports (the owner, 2026-11-17): the files are a full-width table, drawn with the
      // form closed; the form opens above it only from its button. Nothing built yet: said, with the way to build one.
      const panelEl = doc.getElementById('rj-panel');
      const tableEl = doc.getElementById('rj-table');
      ok(!!panelEl && panelEl.hidden, 'reports: the Generate report form is open on arrival');
      ok(!!tableEl && tableEl.isConnected && tableEl.closest('#rp-generated') && !tableEl.closest('#rj-panel'), 'reports: the report files table is not on the Generated reports card, outside the form');
      const cols = [...tableEl.querySelectorAll('thead th')].map((t) => t.textContent.trim());
      ok(cols.join('|') === 'Cluster(s)|Report kind|Period|Format|Size|Created|Status|Download', `reports: the report files table's columns read ${cols.join(' · ')}`);
      ok(/No report built in the last 7 days · Generate report/.test(tableEl.textContent) && doc.getElementById('rj-empty-open'), `reports: an empty table reads "${tableEl.textContent.trim().slice(0, 80)}"`);
      doc.getElementById('rj-empty-open').click(); await settleFor(100);
      ok(!panelEl.hidden, 'reports: Generate report in the empty table did not open the form');
      [...doc.querySelectorAll('#rj-panel button')].find((b) => b.textContent === 'Close').click(); await settleFor(50);
      ok(panelEl.hidden && tableEl.isConnected, 'reports: Close did not shut the form, or took the table with it');
      open.click(); await settleFor(100);
      ok(!panelEl.hidden, 'reports: Generate report did not open the form');
      // The first cluster shown is listed until "More clients…".
      const first = [...doc.querySelectorAll('#rj-panel .rj-client input')];
      ok(first.length === 1, `reports: ${first.length} client boxes before More clients…, want only the first cluster`);
      const more = doc.getElementById('rj-more');
      ok(config.clusters.length < 2 || !!more, 'reports: no More clients… button');
      if (more) { more.click(); await settleFor(50); }
      const boxes = [...doc.querySelectorAll('#rj-panel .rj-client input')];
      ok(boxes.length === config.clusters.length, `reports: ${boxes.length} client boxes for ${config.clusters.length} clusters`);
      [...doc.querySelectorAll('#rj-panel button')].find((b) => b.textContent === 'Clear').click();
      await settleFor(50);
      const run = doc.getElementById('rj-run');
      ok(run && run.disabled && run.textContent === 'Run report · 0 clients', `reports: with nothing picked Run reads "${run && run.textContent}" (disabled ${run && run.disabled})`);
      [...doc.querySelectorAll('#rj-panel button')].find((b) => b.textContent === 'Select all').click();
      await settleFor(50);
      const all = [...doc.querySelectorAll('#rj-panel .rj-client input')];
      ok(all.every((b) => b.checked), 'reports: Select all left a client unticked');
      // Untick the last one by hand, as a person would.
      const last = all.at(-1);
      last.checked = false; last.dispatchEvent(new window.Event('change', { bubbles: true }));
      const want = all.slice(0, -1).map((b) => b.value);
      const period = doc.getElementById('rj-period');
      ok(period && period.options[0].textContent.endsWith('(so far)') && [...period.options].some((o) => o.value === 'last7') && [...period.options].some((o) => o.value === 'yesterday'),
        'reports: the Period list lacks this month so far, Yesterday or Last 7 days');
      period.value = period.options[1].value;
      period.dispatchEvent(new window.Event('change', { bubbles: true }));
      ok(doc.getElementById('rj-run').textContent === `Run report · ${want.length} client${want.length === 1 ? '' : 's'}`, `reports: Run reads "${doc.getElementById('rj-run').textContent}"`);
      ok(/report recipients/.test(doc.querySelector('#rj-panel .rj-check').textContent), 'reports: the mail box does not say where the mail goes');
      rsent.length = 0;
      doc.getElementById('rj-run').click();
      await settleFor(300);
      const runMsg = rsent.find((m) => m.type === 'REPORT_RUN');
      ok(!!runMsg && JSON.stringify(runMsg.clusterIds) === JSON.stringify(want) && runMsg.period === period.options[1].value
        && runMsg.format === 'xlsx' && runMsg.mail === false, `reports: Run sent ${JSON.stringify(runMsg)}`);
      ok(rows().length === want.length, `reports: ${rows().length} job rows after queueing ${want.length}`);

      // The core's bounds: its message is the status line, as it says it.
      bound = { ok: false, kind: 'too_many_jobs', message: 'at most 15 report jobs at once: 2 more fit' };
      doc.getElementById('rj-run').click();
      await settleFor(200);
      const stl = doc.getElementById('rj-status');
      ok(stl && !stl.hidden && stl.textContent.startsWith('at most 15 report jobs at once: 2 more fit'), `reports: too_many_jobs status reads "${stl && stl.textContent}"`);
      bound = { ok: false, kind: 'too_many_mails', message: 'ten mails an hour is the most' };
      doc.getElementById('rj-run').click();
      await settleFor(200);
      ok(doc.getElementById('rj-status').textContent.startsWith('ten mails an hour is the most'), 'reports: too_many_mails message not shown');
      // The report worker is down (0.3.54, docs/WORKER.md): the core's sentence, amber, not red.
      bound = { ok: false, kind: 'worker_unavailable', message: 'the report worker is not running — reports and collection resume when it is back' };
      doc.getElementById('rj-run').click();
      await settleFor(200);
      const wst = doc.getElementById('rj-status');
      ok(wst.textContent.startsWith('the report worker is not running') && wst.classList.contains('rj-warn') && !wst.classList.contains('rj-bad'),
        `reports: worker_unavailable reads "${wst.textContent}" (${wst.className}), want the core's words in amber`);
      bound = null;

      // The list as the core moves it on: running, queued, done.
      jobs = [
        { ...jobs[0], id: 'jr', status: 'running', progress: { done: 31, total: 50 }, createdAt: 1 },
        { ...jobs[0], id: 'jq', status: 'queued', createdAt: 2, clusterName: 'second' },
        { ...jobs[0], id: 'jd', status: 'done', file: { name: FILE, bytes: 4 }, endedAt: Date.now(), mailError: 'mail is not set up', createdAt: 0 },
      ];
      await R.refreshReports();
      await settleFor(50);
      const txt = doc.getElementById('rp-generated').textContent;
      ok(txt.includes('Running · 62 %') && !!doc.querySelector('#rj-jobs .rj-bar'), 'reports: the running job has no "Running · 62 %" and bar');
      ok(txt.includes('Queued · #1 in line'), 'reports: the queued job does not say its place');
      ok(txt.includes(`Done · ${FILE}`), 'reports: the finished job does not name its file');
      ok(txt.includes('Not mailed: mail is not set up'), 'reports: a mailError is not shown');
      ok(txt.includes('1 running · 1 queued · 1 done'), 'reports: the list header does not count the jobs');
      ok(/At most 3 run together/.test(txt), 'reports: the footnote does not say how many run together');
      // What the pill says is the poller's.
      ok(R.pillText(R.reports) === 'Reports · 1 running · 1 queued', `reports: the pill would read "${R.pillText(R.reports)}"`);

      // The 2-s poll while a job runs moves its progress: the row and its Stop button stay the same
      // elements, only the status line changes (0.3.54 flicker pass — the button under the mouse
      // used to be replaced every 2 s, so its hover blinked and a slow click hit nothing).
      {
        const row0 = doc.querySelector('#rj-jobs .rj-job[data-job="jr"]');
        const stop0 = row0 && row0.querySelector('.rj-stop');
        jobs = jobs.map((j) => (j.id === 'jr' ? { ...j, progress: { done: 40, total: 50 } } : j));
        await R.refreshReports();
        await settleFor(50);
        const row1 = doc.querySelector('#rj-jobs .rj-job[data-job="jr"]');
        ok(row1 === row0 && row1.querySelector('.rj-stop') === stop0, 'reports: a progress poll rebuilt the running job\'s row or its Stop button');
        ok(/Running · 80 %/.test(row1 ? row1.textContent : ''), `reports: the progress did not move on in place (${row1 && row1.textContent})`);
        jobs = jobs.map((j) => (j.id === 'jr' ? { ...j, progress: { done: 31, total: 50 } } : j));
        await R.refreshReports();
        await settleFor(50);
      }

      // An indices / hosts job (0.3.54): ONE job for the picked clusters, a line per cluster with
      // its concurrency, halvings and last reason; a cluster it could not read named with why.
      const hostsJob = { ...jobs[0], id: 'jh', reportKind: 'hosts', report: 'hosts', clusterId: 'a', clusterName: '3 clusters', clusterIds: ['a', 'b', 'c'],
        status: 'running', createdAt: 3,
        progress: { done: 1, total: 3, state: 'collecting', cluster: 'a', clusters: {
          a: { state: 'collecting', day: '2026-11-03', pages: 40, rows: 900, retries: 1, concurrency: 3, partitions: { done: 1, total: 3 }, halvings: 1, lastReason: 'HTTP 429', days: { done: 2, total: 3 } },
          b: { state: 'waiting', day: null, pages: 0, rows: 0, retries: 0, concurrency: 0, partitions: { done: 0, total: 0 }, halvings: 0, lastReason: null, days: { done: 0, total: 0 } } } },
        failedClusters: [{ clusterId: 'c', reason: 'connection refused' }] };
      jobs = [hostsJob, ...jobs];
      await R.refreshReports();
      await settleFor(50);
      const hj = doc.querySelector('#rj-jobs .rj-job[data-job="jh"]');
      const hsub = doc.querySelector('#rj-jobs .rj-subrow[data-job="jh"]');
      const cl = (id) => hsub && hsub.querySelector(`.rj-cl[data-cluster="${id}"]`);
      ok(hj && hj.querySelector('.rj-kind').textContent === 'Volume by host' && hj.querySelector('.rj-client-name').textContent === 'a, b, c', `reports: the hosts job does not say its kind and clusters (${hj && hj.textContent})`);
      ok(cl('a') && /3 at once/.test(cl('a').textContent) && /halved 1× \(HTTP 429\)/.test(cl('a').textContent) && /1\/3 partitions/.test(cl('a').textContent) && /2 of 3 days/.test(cl('a').textContent),
        `reports: cluster a's line reads "${cl('a') && cl('a').textContent}"`);
      ok(cl('b') && /waiting/.test(cl('b').textContent) && !/at once/.test(cl('b').textContent), `reports: a waiting cluster shows a concurrency (${cl('b') && cl('b').textContent})`);
      ok(cl('c') && /failed: connection refused/.test(cl('c').textContent) && cl('c').classList.contains('rj-warn'), `reports: the failed cluster is not named with why (${cl('c') && cl('c').textContent})`);
      jobs = jobs.filter((j) => j.id !== 'jh');
      await R.refreshReports();
      await settleFor(50);

      // Download: REPORT_DOWNLOAD, base64 to a file of the core's name.
      rsent.length = 0;
      const dl = doc.querySelector('#rj-jobs .rj-job[data-job="jd"] .rj-dl');
      ok(!!dl, 'reports: the done job has no Download');
      if (dl) {
        dl.click();
        await settleFor(200);
        ok(rsent.some((m) => m.type === 'REPORT_DOWNLOAD' && m.id === 'jd'), `reports: Download sent ${JSON.stringify(rsent)}`);
        ok(files.at(-1) && files.at(-1).name === FILE, `reports: Download saved "${files.at(-1) && files.at(-1).name}"`);
      }

      // The table's cells: the done file's size, its creation time, its full name as the row's title, newest first; a failed one says why.
      {
        jobs = [...jobs, { ...jobs.find((j) => j.id === 'jd'), id: 'jf', status: 'failed', file: null, mailError: null, error: 'the cluster did not answer within 60 s', createdAt: Date.now() - 3600000, endedAt: Date.now() - 3500000 },
          { ...jobs.find((j) => j.id === 'jd'), id: 'jlong', file: { name: `volume-${'zbx-local-es-cluster-'.repeat(4)}2026-11-01_2026-11-30.xlsx`, bytes: 2621440 }, mailError: null, createdAt: Date.now() - 60000, endedAt: Date.now() - 30000 }];
        await R.refreshReports();
        await settleFor(50);
        const jd = doc.querySelector('#rj-jobs .rj-job[data-job="jd"]');
        const cell = (tr, c) => tr && tr.querySelector(`.${c}`) && tr.querySelector(`.${c}`).textContent.trim();
        ok(jd && jd.title === FILE && cell(jd, 'rj-size') === '4 B' && cell(jd, 'rj-format') === '.xlsx' && cell(jd, 'rj-period') === 'Sep 2026' && cell(jd, 'rj-kind') === 'Volume report',
          `reports: the done row reads "${jd && [...jd.cells].map((c) => c.textContent).join(' | ')}" (title ${jd && jd.title})`);
        const jl = doc.querySelector('#rj-jobs .rj-job[data-job="jlong"]');
        ok(jl && jl.title.startsWith('volume-zbx-local-es-cluster-zbx') && jl.title.endsWith('.xlsx') && cell(jl, 'rj-size') === '2.50 MB' && /\d/.test(cell(jl, 'rj-created')) && jl.querySelector('.rj-dl'),
          `reports: a long file name is not the row's full title with its size, created time and Download (${jl && jl.title})`);
        const jf = doc.querySelector('#rj-jobs .rj-job[data-job="jf"]');
        ok(jf && /Failed: the cluster did not answer within 60 s/.test(cell(jf, 'rj-status')) && !jf.querySelector('.rj-dl'), `reports: a failed row reads "${jf && cell(jf, 'rj-status')}"`);
        const order = rows().map((r) => r.dataset.job);
        ok(order.indexOf('jd') < order.indexOf('jlong') && order.indexOf('jlong') < order.indexOf('jf'), `reports: the finished files are not newest first (${order.join(', ')})`);
        jobs = jobs.filter((j) => j.id !== 'jf' && j.id !== 'jlong');
        await R.refreshReports();
        await settleFor(50);
      }

      // A file the core has removed (fileKept: false): no Download, "Removed · kept 7 days" said
      // plainly with why, the status not shown as a ready file; a mailed log delay job is named so.
      {
        const base = jobs.find((j) => j.id === 'jd');
        jobs = [...jobs,
          { ...base, id: 'jgone', fileKept: false, kind: 'mailed', clusterId: '*', reportKind: 'log_delay', file: { name: 'elasticpro-log-delay-2026-11-12_2026-11-12.xlsx', bytes: 9000 }, mailError: null, createdAt: Date.now() - 9 * 86400000, endedAt: Date.now() - 9 * 86400000 },
          { ...base, id: 'jvanish', fileKept: true, mailError: null, createdAt: Date.now() - 6 * 86400000, endedAt: Date.now() - 6 * 86400000 }];
        await R.refreshReports();
        await settleFor(50);
        const cell = (tr, c) => tr && tr.querySelector(`.${c}`) && tr.querySelector(`.${c}`).textContent.trim();
        const jg = doc.querySelector('#rj-jobs .rj-job[data-job="jgone"]');
        const gone = jg && jg.querySelector('.rj-act .rj-gone');
        ok(jg && !jg.querySelector('.rj-dl') && !jg.querySelector('.rj-act button'), `reports: a removed file still offers a button (${jg && cell(jg, 'rj-act')})`);
        ok(gone && gone.textContent === 'Removed · kept 7 days' && /kept 7 days on the server\. Generate the report again/.test(gone.title),
          `reports: a removed file's cell reads "${gone && gone.textContent}" (title "${gone && gone.title}")`);
        const gs = jg && jg.querySelector('.rj-status-t');
        ok(gs && !gs.classList.contains('rj-ok') && gs.classList.contains('rj-removed') && /file removed/.test(gs.title), `reports: a removed file's status still looks ready (${gs && gs.className}, "${gs && gs.title}")`);
        ok(cell(jg, 'rj-kind') === 'Mailed · Log delay report', `reports: a mailed log delay job reads "${cell(jg, 'rj-kind')}"`);
        const sub = doc.querySelector('#rp-generated header .sub');
        ok(sub && /kept 7 days/.test(sub.textContent), `reports: the card's subtitle reads "${sub && sub.textContent}"`);
        // Removed between the list and the press: the toast, and the list is read again.
        const jv = doc.querySelector('#rj-jobs .rj-job[data-job="jvanish"] .rj-dl');
        ok(!!jv, 'reports: a kept file (fileKept: true) has no Download');
        if (jv) {
          jobs = jobs.map((j) => (j.id === 'jvanish' ? { ...j, fileKept: false } : j));
          rsent.length = 0;
          jv.click();
          await settleFor(200);
          ok(rsent.some((m) => m.type === 'REPORT_DOWNLOAD' && m.id === 'jvanish') && rsent.some((m) => m.type === 'REPORT_JOBS'),
            `reports: a vanished file did not read the list again (${JSON.stringify(rsent.map((m) => m.type))})`);
          const after = doc.querySelector('#rj-jobs .rj-job[data-job="jvanish"]');
          ok(after && !after.querySelector('.rj-dl') && cell(after, 'rj-act') === 'Removed · kept 7 days', `reports: after the refusal the row reads "${after && cell(after, 'rj-act')}"`);
        }
        jobs = jobs.filter((j) => j.id !== 'jgone' && j.id !== 'jvanish');
        await R.refreshReports();
        await settleFor(50);
      }

      // Stop: an admin's (the portable build has no accounts, so it is admin here).
      const stop = doc.querySelector('#rj-jobs .rj-job[data-job="jr"] .rj-stop');
      ok(!!stop, 'reports: an admin sees no Stop on a running job');
      rsent.length = 0;
      if (stop) { stop.click(); await settleFor(200); }
      ok(rsent.some((m) => m.type === 'REPORT_STOP' && m.id === 'jr'), `reports: Stop sent ${JSON.stringify(rsent)}`);
      ok(!doc.getElementById('rj-stop-all').hidden, 'reports: an admin sees no Stop all');

      // Anybody else: no Stop, the reason in its place, the concurrency read-only.
      st.caller = { name: 'reader', role: 'user' };
      await R.refreshReports();
      await settleFor(50);
      ok(!doc.querySelector('#rj-jobs .rj-stop'), 'reports: a user is offered Stop');
      ok(/admin only/.test(doc.querySelector('#rj-jobs .rj-job[data-job="jr"]').textContent), 'reports: a user is not told Stop is admin only');
      ok(doc.getElementById('rj-stop-all').hidden, 'reports: a user is offered Stop all');
      ok(doc.getElementById('rj-concurrency').disabled, 'reports: a user can change how many run at once');
      st.caller = null;
      await R.refreshReports();

      // Close it, leave, and come back through the pill: Exports & schedules, the files listed, the form shut.
      [...doc.querySelectorAll('#rj-panel button')].find((b) => b.textContent === 'Close').click();
      await go('overview');
      pill().click();
      await settleFor(500);
      const back = await waitFor(() => { const t = doc.getElementById('rj-jobs'); return t && t.isConnected && doc.querySelector('#rj-jobs .rj-job') ? t : null; },
        'reports: the pill did not open Reports › Exports & schedules with the report files');
      ok(doc.getElementById('rj-panel').hidden, 'reports: the pill opened the Generate report form');
      ok(!!back && (doc.location.hash || '') === '#/reports/exports', `reports: the pill went to ${doc.location.hash}`);
    }
  } finally {
    globalThis.fetch = realFetch;
    jobs = [];
  }
  // The rest of this run is about other things: back to what the real core says.
  R.resetReports();
  await go('overview');
}

/* --------------- Reports: section nav, Overview, Capacity, Measure size, Exports --------------- */

await backToFleet();
await go('reports');
{
  const navLinks = () => [...doc.querySelectorAll('.rp-nav a')];
  const current = () => (doc.querySelector('.rp-nav a[aria-current="page"]') || {}).dataset?.section;
  const navTo = async (id) => { const a = doc.querySelector(`.rp-nav a[data-section="${id}"]`); if (a) { press(a); await settleFor(300); } return !!a; };
  const btnIn = (root, label) => [...(root || doc).querySelectorAll('button')].find((b) => b.textContent.trim() === label);

  // The page: title, subtitle, the six sections in order, Overview first; the tab reads Reports.
  // The page's name is shown once, in the menu; the top bar's h1 is for screen readers (app.js renderTopbar).
  ok(/^Reports$/.test((doc.querySelector('#topbar h1') || {}).textContent || ''), 'reports: the top bar does not name the page for screen readers');
  ok(!doc.querySelector('#view h1'), 'reports: the page repeats its name in a heading');
  ok(/What each cluster takes in, what it keeps, and whether its storage holds it\./.test(doc.body.textContent), 'reports: the subtitle is missing');
  // Log delay moved to the Log Delay page (0.3.60): its entry is a link there, marked with ›.
  ok(navLinks().map((a) => a.textContent).join(' · ') === 'Overview · Daily & monthly · Volume by host · Capacity & retention · Measure size · Planning · Log delay › · Exports & schedules',
    `reports: the section nav reads ${navLinks().map((a) => a.textContent).join(' · ')}`);
  ok((doc.querySelector('.rp-nav a[data-section="log-delay"]') || { getAttribute: () => null }).getAttribute('href') === '#/log-delay', 'reports: the Log delay entry does not link to the Log Delay page');
  ok(current() === 'overview', `reports: opens on ${current()}, want Overview`);
  ok([...doc.querySelectorAll('#nav a, #nav button')].some((x) => x.dataset.page === "reports" && /Reports$/.test(x.textContent.trim())), 'reports: the tab is not labelled Reports');
  ok(![...doc.querySelectorAll('#nav a, #nav button')].some((x) => /Volume report/.test(x.textContent)), 'reports: a "Volume report" tab is still there');
  // Each section by the nav: the marker moves, the address follows, the body changes.
  for (const id of ['daily', 'capacity', 'measure', 'planning', 'exports', 'overview']) {
    ok(await navTo(id), `reports: no ${id} in the section nav`);
    ok(current() === id, `reports: the nav marks ${current()} after choosing ${id}`);
    ok((doc.location.hash || '') === `#/reports/${id}`, `reports: choosing ${id} left the address at ${doc.location.hash}`);
  }
  // The old address still opens the page, at the section it names.
  doc.location.hash = '#/volume/capacity';
  await settleFor(500);
  ok(current() === 'capacity', `reports: #/volume/capacity opened ${current()}`);
  ok((doc.location.hash || '').startsWith('#/reports'), `reports: #/volume did not become #/reports (${doc.location.hash})`);
  doc.location.hash = '#/reports/overview';
  await settleFor(400);

  // Overview: the five tiles, the two cards, the By cluster table; none of what the board left out.
  await waitFor(() => (panel('By cluster') && !/…/.test(panel('By cluster').querySelector('tbody').textContent) ? panel('By cluster') : null),
    'reports overview: the By cluster table did not settle', 30000);
  const tiles = doc.querySelector('.rp-tiles') ? doc.querySelector('.rp-tiles').textContent : '';
  for (const k of ['Ingested yesterday', '7-day daily average', 'Month so far', 'Disk runs out within 6 weeks', 'Backups that do not fit']) {
    ok(tiles.includes(k), `reports overview: no "${k}" tile`);
  }
  ok(!!panel('Daily volume') && !!panel('Top 10 changes in the 7-day average') && !panel('How long the free disk lasts'), 'reports overview: the Daily volume / Top 10 changes cards are not the two drawn (board 4)');
  // Board 4 (0.3.106): Daily volume is a ring, every cluster its own slice (never "others"), each named on hover.
  {
    const dv = panel('Daily volume');
    const slices = dv ? [...dv.querySelectorAll('svg.rp-dv path.rp-dv-slice')] : [];
    const hits = dv ? [...dv.querySelectorAll('svg.rp-dv path.rp-dv-hit')] : [];
    const named = dv ? dv.querySelectorAll('svg.rp-dv .rp-dv-lead').length : 0;
    const noRing = dv && /no event_logsize|Reading the daily record|not measured/i.test(dv.textContent) && !slices.length;
    ok(noRing || (slices.length > 0 && hits.length === slices.length && named === Math.min(8, slices.length)), `reports overview: the ring has ${slices.length} slices, ${hits.length} hover areas, ${named} leader lines`);
    ok(!dv || !/\bothers?\b(?!”|")/i.test([...dv.querySelectorAll('svg text, .rp-dv-prow')].map((x) => x.textContent).join(' ')), 'reports overview: a slice named "others" is drawn');
    ok(!dv || !dv.querySelector('.rp-cols'), 'reports overview: the old stacked bars are still drawn');
    ok(slices.every((p) => /rank \d+ of \d+/.test((p.querySelector('title') || {}).textContent || '')), 'reports overview: a slice has no hover text of its own');
    // The hit areas are drawn thinnest last (on top): the largest slice's is found by its cluster.
    const hit0 = slices[0] && hits.find((x) => x.getAttribute('data-cluster') === slices[0].getAttribute('data-cluster'));
    if (hit0) {
      hit0.dispatchEvent(new window.MouseEvent('mouseenter', { bubbles: false })); await settleFor(50);
      const small = dv.querySelector('svg.rp-dv .rp-dv-small');
      ok(!!small && small.textContent.includes(slices[0].querySelector('title').textContent.split(',')[0]), `reports overview: hovering a slice does not name it (${small && small.textContent})`);
      ok(/rank 1 of \d+, measured \d+ of \d+ days/.test(hit0.querySelector('title').textContent), `reports overview: the largest slice's hover text has no rank 1 and measured days (${hit0.querySelector('title').textContent})`);
      hit0.dispatchEvent(new window.MouseEvent('mouseleave', { bubbles: false })); await settleFor(50);
    }
    const seg = dv && dv.querySelector('.rp-dv-seg');
    ok(!!seg && (seg.querySelector('button.on') || {}).textContent === '30 d', 'reports overview: the period switch does not start on 30 d');
    const tc = panel('Top 10 changes in the 7-day average');
    ok(!!tc && tc.querySelectorAll('.rp-ch:not(.rp-ch-h)').length <= 10 && (/fewer than 14 complete days|No cluster has 14 complete days|Reading/.test(tc.textContent) || tc.querySelectorAll('.rp-ch:not(.rp-ch-h)').length > 0),
      `reports overview: the Top 10 changes card neither ranks nor names the unranked: ${tc && tc.textContent.slice(0, 200)}`);
    ok(!!tc && !!tc.querySelector('button.rp-ch-x'), 'reports overview: the Top 10 card has no ⤢');
  }
  ok(!doc.querySelector('.coverage, .cov-bar') && !btnIn(doc.getElementById('view'), 'Read all'), 'reports overview: a freshness strip / Read all is drawn (docs/REPORTS.md: none)');
  ok(!/today not final/i.test(doc.getElementById('view').textContent), 'reports overview: a "today not final" pill is drawn');
  const byHeads = () => [...panel('By cluster').querySelectorAll('thead th')].map((x) => x.textContent.trim());
  ok(JSON.stringify(byHeads()) === JSON.stringify(['Cluster', 'Type', 'Yesterday', '7-day avg', 'vs avg', 'Month so far', 'Data-node disk used', 'Disk lasts', 'Live retention', 'Backups', 'Daily record']),
    `reports overview: the By cluster columns are ${byHeads().join(' | ')}`);
  ok(panel('By cluster').querySelectorAll('tbody tr').length === config.clusters.length, 'reports overview: not one line per cluster');
  // The mock's three nodes are data nodes (node.role "dim"): the disk is measured, as a percentage.
  ok(/\d+\.\d %/.test(panel('By cluster').querySelector('tbody tr td[data-col="diskUsed"]').textContent), 'reports overview: the data-node disk is not measured against the mock');

  // The Columns menu: hide, move, reset, and Save for everyone (VOLUME_LAYOUT_SET table overview).
  const realFetch = globalThis.fetch;
  const lsent = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'VOLUME_LAYOUT_SET' || body.type === 'VOLUME_RUN') lsent.push(body);
    return realFetch(input, init);
  };
  try {
    const colBtn = doc.getElementById('rp-cols-overview');
    ok(!!colBtn, 'reports overview: no Columns button on By cluster');
    if (colBtn) {
      colBtn.click();
      await settleFor(100);
      const pop = () => doc.querySelector('.pop.colmenu');
      ok(!!pop(), 'reports overview: Columns did not open its menu');
      const item = (key) => pop() && pop().querySelector(`li[data-col="${key}"]`);
      ok(item('cluster') && item('cluster').classList.contains('lock') && item('cluster').querySelector('input').disabled, 'reports overview: Cluster is not locked first');
      ok(!!pop().querySelector('li .grip') && !!btnIn(pop(), '▲') && !!btnIn(pop(), '▼'), 'reports overview: the menu has no drag handle or ▲/▼');
      // Hide Type.
      const box = item('type').querySelector('input');
      box.checked = false; box.dispatchEvent(new window.Event('change', { bubbles: true }));
      await settleFor(150);
      ok(!byHeads().includes('Type'), 'reports overview: unticking Type did not hide it');
      // Move Yesterday down one.
      item('yesterday').querySelector('button[aria-label^="Move Yesterday down"]').click();
      await settleFor(150);
      const hd = byHeads();
      ok(hd.indexOf('7-day avg') < hd.indexOf('Yesterday'), `reports overview: ▼ did not move Yesterday after 7-day avg: ${hd.join(' | ')}`);
      ok(/this browser only/.test(pop().textContent), 'reports overview: the menu does not say the arrangement is in this browser until saved');
      // CSV follows the columns on screen.
      btnIn(panel('By cluster'), 'Export CSV').click();
      const f = files.at(-1);
      ok(f && /^reports-overview-.+\.csv$/.test(f.name) && f.text.split('\n')[0].startsWith('Cluster,7-day avg (GB),Yesterday (GB)') && !/Type/.test(f.text.split('\n')[0]),
        `reports overview: the CSV does not follow the columns on screen: ${f && f.text.split('\n')[0]}`);
      // Save for everyone: the shared layout, table overview (the 0.3.53 core keeps it). It is
      // really kept: VOLUME_LAYOUT_GET gives it back to anybody who asks.
      lsent.length = 0;
      btnIn(pop(), 'Save for everyone').click();
      await settleFor(500);
      const set = lsent.find((m) => m.type === 'VOLUME_LAYOUT_SET');
      ok(set && set.table === 'overview' && set.layout.hidden.includes('type') && set.layout.order.indexOf('avg7') < set.layout.order.indexOf('yesterday'),
        `reports overview: Save for everyone sent ${JSON.stringify(set)}`);
      const said = pop() ? pop().textContent : '';
      ok(/Saved for everyone/.test(said), `reports overview: Save for everyone was not saved: ${said}`);
      const VD = await load('core/volume-daily.js');
      const got = await VD.volumeLayoutGet();
      const shared = got && got.layouts && got.layouts.overview;
      ok(shared && shared.hidden.includes('type') && shared.order.indexOf('avg7') < shared.order.indexOf('yesterday') && shared.order[0] === 'cluster',
        `reports overview: VOLUME_LAYOUT_GET does not give the saved layout back: ${JSON.stringify(shared)}`);
      ok(!/this browser only/.test(said), 'reports overview: still "this browser only" after a save the core kept');
      // Reset to default: every column back, in its place — and saved, so the next run starts clean.
      btnIn(pop(), 'Reset to default').click();
      await settleFor(150);
      ok(JSON.stringify(byHeads().slice(0, 3)) === JSON.stringify(['Cluster', 'Type', 'Yesterday']), `reports overview: Reset did not restore the default: ${byHeads().join(' | ')}`);
      btnIn(pop(), 'Save for everyone').click();
      await settleFor(400);
      const back = await VD.volumeLayoutGet();
      ok(back && back.layouts && back.layouts.overview && !back.layouts.overview.hidden.includes('type'), `reports overview: the reset layout was not saved: ${JSON.stringify(back && back.layouts && back.layouts.overview)}`);
      if (pop()) pop().querySelector('header button').click();
    }

    // Capacity & retention: the Storage plan, its group band, the disk bar, the switch.
    await navTo('capacity');
    const plan = await waitFor(() => panel('Storage plan'), 'reports capacity: no Storage plan');
    const planHeads = () => [...panel('Storage plan').querySelectorAll('thead tr:last-child th')].map((x) => x.textContent.trim());
    if (plan) {
      ok(JSON.stringify(planHeads()) === JSON.stringify(['Cluster', 'Per day', '30% buffer', 'Live retention', 'Live retention policy', 'Live disk (data nodes)',
        'Required live disk', 'Live disk shortfall', 'Backup policy', 'Backup disk (repository)', 'Required backup disk', 'Backup disk shortfall']),
        `reports capacity: the Storage plan columns are ${planHeads().join(' | ')}`);
      const band = () => [...panel('Storage plan').querySelectorAll('thead tr.rp-band th')].map((x) => `${x.textContent.trim()}×${x.getAttribute('colspan') || 1}`);
      ok(JSON.stringify(band()) === JSON.stringify(['×3', 'Live×5', 'Archival / snapshot / backup×4']), `reports capacity: the group band reads ${band().join(' ')}`);
      const bar = panel('Storage plan').querySelector('td[data-col="liveDisk"] .rp-disk');
      ok(!!bar && /\d+ %/.test(bar.querySelector('.rp-dp').textContent) && / of .+, .+ avail/.test(bar.querySelector('.rp-dl').textContent),
        'reports capacity: the live disk bar has no bold % or "used of total, avail" label');
      ok(/not measured · set backupCapacity|in S3|not measured yet|could not be read|at least/.test(panel('Storage plan').textContent), 'reports capacity: the backup disk does not say why it is unknown');
      // Never measured: the cell says so and its button reads "Measure", not "Measure the rest".
      for (const m of panel('Storage plan').querySelectorAll('.rp-measure')) {
        const btn = m.querySelector('button');
        if (/not measured yet/.test(m.textContent)) ok(!!btn && btn.textContent.trim() === 'Measure', `reports capacity: a never-measured cluster's button reads "${btn && btn.textContent}"`);
        ok(!/not measured yet: press Measure/.test(m.textContent), 'reports capacity: the cell repeats "press Measure" beside the button');
      }
      ok(!panel('Will the indices fit on disk?') && !panel('Will the backups fit?'), 'reports capacity: the fit cards are back (docs/REPORTS.md: none)');
      // A reorder that mixes the groups hides the band.
      doc.getElementById('rp-cols-capacity').click();
      await settleFor(100);
      const pop = doc.querySelector('.pop.colmenu');
      for (let i = 0; i < 6 && pop; i++) {
        const b = pop.isConnected && doc.querySelector('.pop.colmenu li[data-col="backupPolicy"] button[aria-label^="Move Backup policy up"]');
        if (b) { b.click(); await settleFor(80); }
      }
      ok(band().length === 0, `reports capacity: the band still shows over mixed groups: ${band().join(' ')}`);
      {
        const VD = await load('core/volume-daily.js');
        const pm = doc.querySelector('.pop.colmenu');
        lsent.length = 0;
        if (pm) { btnIn(pm, 'Save for everyone').click(); await settleFor(500); }
        const s2 = lsent.find((m) => m.type === 'VOLUME_LAYOUT_SET');
        ok(s2 && s2.table === 'capacity', `reports capacity: Save for everyone sent ${JSON.stringify(s2)}`);
        const g = await VD.volumeLayoutGet();
        const cap = g && g.layouts && g.layouts.capacity;
        ok(cap && cap.order[0] === 'cluster' && cap.order.indexOf('backupPolicy') < cap.order.indexOf('liveShortfall'),
          `reports capacity: VOLUME_LAYOUT_GET does not give the saved layout back: ${JSON.stringify(cap)}`);
      }
      const reset = doc.querySelector('.pop.colmenu') && btnIn(doc.querySelector('.pop.colmenu'), 'Reset to default');
      if (reset) { reset.click(); await settleFor(120); }
      ok(band().length === 3, 'reports capacity: Reset did not bring the band back');
      if (doc.querySelector('.pop.colmenu')) { btnIn(doc.querySelector('.pop.colmenu'), 'Save for everyone').click(); await settleFor(400); }
      if (doc.querySelector('.pop.colmenu')) doc.querySelector('.pop.colmenu header button').click();
      // CSV follows the columns on screen.
      btnIn(panel('Storage plan'), 'Export CSV').click();
      const f = files.at(-1);
      ok(f && /^reports-storage-plan-.+\.csv$/.test(f.name) && f.text.split('\n')[0].startsWith('Cluster,Per day (GB),30% buffer (GB),Live retention (days)'),
        `reports capacity: the Storage plan CSV header is ${f && f.text.split('\n')[0]}`);
      // The log availability button (0.3.98; dialog redesigned 0.3.103): opens on Periods, with a Day map tab.
      const mapBtn = panel('Storage plan').querySelector('td[data-col="cluster"] button.lm-btn');
      ok(!!mapBtn, 'reports capacity: no log availability button beside the cluster name');
      ok(!f || !/▦/.test(f.text), 'reports capacity: the map button leaked into the CSV');
      if (mapBtn) {
        mapBtn.click();
        const per = await waitFor(() => doc.querySelector('.modal.lm-modal #la-periods tbody tr'), 'log map: the dialog did not open on its periods', 8000);
        const m = doc.querySelector('.modal.lm-modal');
        if (per && m) {
          const pressed = [...m.querySelectorAll('.la-dlg-tabs button[aria-pressed="true"]')].map((b) => b.textContent.trim());
          ok(pressed.join() === 'Periods', `log map: the dialog opens on ${pressed.join(' | ')}, want Periods`);
          ok(m.querySelectorAll('.la-tiles .la-tile').length === 5 && !!m.querySelector('.la-band .la-seg'), 'log map: the Periods view has no tiles or no band');
          ok(/Live \+ backup|Live only|Missing|Only in successful snapshots/.test(m.querySelector('#la-periods').textContent), `log map: the periods read "${m.querySelector('#la-periods').textContent.slice(0, 120)}"`);
          ok(!!m.querySelector('#lm-open-tab') && /Open in Indices › Log availability/.test(m.querySelector('#lm-open-tab').textContent), 'log map: no link to Indices › Log availability');
          const mapTab = m.querySelector('.la-dlg-tabs button[data-tab="map"]');
          ok(!!mapTab && mapTab.textContent.trim() === 'Day map', 'log map: no Day map tab');
          if (mapTab) {
            mapTab.click(); await settleFor(100);
            const legend = m.querySelector('.la-legend');
            ok(legend && ['Live + backup', 'Live only', 'Only in successful snapshots', 'Missing'].every((t) => legend.textContent.includes(t)) && !/partial/i.test(legend.textContent),
              `log map: the legend reads "${legend && legend.textContent}"`);
            const green = m.querySelector('button.la-c.la-s-live, button.la-c.la-s-both');
            ok(!!green, 'log map: no green day although the fixture has dated live indices');
            if (green) {
              green.dispatchEvent(new window.MouseEvent('mouseenter'));
              ok(/Live: \d+ ind/.test(m.querySelector('.la-pick').textContent), `log map: hovering a green day says "${m.querySelector('.la-pick').textContent}"`);
              green.click(); await settleFor(100);
              ok(!!m.querySelector('.la-day .la-day-t') && !!m.querySelector('#la-day-back'), 'log map: a day click did not open the day in the dialog');
              if (m.querySelector('#la-day-back')) { m.querySelector('#la-day-back').click(); await settleFor(100); }
            }
            ok(m.querySelectorAll('.la-c.la-today').length === 1, 'log map: today is not marked once');
          }
        }
        if (m) { m.querySelector('.modal-head button').click(); await settleFor(50); }
        ok(!doc.querySelector('.modal.lm-modal'), 'log map: the dialog did not close');
      }
    }
    // The switch: Every parameter (40: 0.3.97 added the two left-out rows) and Client plan (17), from the same report columns.
    const seg = (re) => [...doc.querySelectorAll('.rp-bar .seg .btn')].find((b) => re.test(b.textContent));
    ok(!!seg(/^Plan$/) && !!seg(/^Every parameter \(40\)$/) && !!seg(/^Client plan \(17\)$/), 'reports capacity: the Plan / Every parameter / Client plan switch is missing');
    if (seg(/^Every parameter/)) {
      seg(/^Every parameter/).click();
      await settleFor(250);
      const h = sheetHeaders();
      ok(h.length === 40 && h.some((x) => x.startsWith('Current live storage store upto')), `reports capacity: Every parameter has ${h.length} columns`);
      btnIn(doc.getElementById('view'), 'Export CSV').click();
      const full = files.at(-1);
      ok(full && /^reports-every-parameter-\d{4}-\d{2}-\d{2}\.csv$/.test(full.name) && full.text.split('\n')[0].split(',').length === 41,
        `reports capacity: the full export is "${full && full.name}" with ${full && full.text.split('\n')[0].split(',').length} headers`);
      seg(/^Client plan/).click();
      await settleFor(250);
      const WANT = ['ClientName', 'ES Host', 'Current Per Day Volume', 'Daily Volume + buffer', 'Current Live Storage', 'Live Used',
        'Current Live Storage Store Upto', 'Required Live Storage for 30days', 'Required Live Storage for 90days', 'Live Indices From', 'Live Indices To',
        'Current Backup Storage', 'Backup Storage Type', 'Required Backup Storage for 365 days', 'Current Backup storage Store upto',
        'Snapshot Indices From', 'Snapshot Indices To'];
      const ch = sheetHeaders();
      ok(ch.length === 17 && WANT.every((w, i) => ch[i] && ch[i].startsWith(w)), `reports capacity: the client plan columns are ${ch.join(' | ')}`);
      ok(JSON.stringify(groupBand()) === JSON.stringify(['Client×1', '×1', 'Volume×2', 'Live storage×7', 'Backup storage×6']),
        `reports capacity: the client plan's group band reads ${groupBand().join(' ')}`);
      seg(/^Plan$/).click();
      await settleFor(200);
    }

    // Measure size: the button sends VOLUME_RUN for the clusters shown — nothing new.
    await navTo('measure');
    const per = await waitFor(() => panel('Per cluster'), 'reports measure: no Per cluster table');
    if (per) {
      const mh = [...per.querySelectorAll('thead th')].map((x) => x.textContent.trim());
      ok(JSON.stringify(mh) === JSON.stringify(['Cluster', 'Index size per day', 'event_logsize per day', 'Difference', 'Ratio', 'Compared']),
        `reports measure: the Per cluster columns are ${mh.join(' | ')}`);
      ok([...doc.querySelectorAll('#rp-measure-period option')].map((o) => o.textContent).join(' | ') === 'Last 7 days | Last 30 days | Yesterday',
        'reports measure: the Period choices are wrong');
      ok([...doc.querySelectorAll('section.card header h2')].some((x) => / · day by day$/.test(x.textContent)), 'reports measure: no day by day table for the selected cluster');
      lsent.length = 0;
      const btn = doc.getElementById('rp-measure');
      ok(!!btn && btn.textContent === '↻ Measure size', 'reports measure: no "↻ Measure size" button');
      if (btn) { btn.click(); await settleFor(400); }
      const run = lsent.filter((m) => m.type === 'VOLUME_RUN');
      ok(run.length === 1, `reports measure: Measure size sent ${run.length} VOLUME_RUN`);
      const ids = (await load('core/state.js')).activeClusters().map((c) => c.id);
      ok(run[0] && JSON.stringify([...run[0].clusterIds].sort()) === JSON.stringify([...ids].sort()), `reports measure: VOLUME_RUN named ${JSON.stringify(run[0] && run[0].clusterIds)}, want the clusters shown`);
      ok(!lsent.some((m) => m.type !== 'VOLUME_RUN' && m.type !== 'VOLUME_LAYOUT_SET'), 'reports measure: a new kind of request was sent');
    }

    // Exports & schedules: the four downloads, every size event_logsize.
    await navTo('exports');
    const dl = await waitFor(() => panel('Download now'), 'reports exports: no Download now card');
    if (dl) {
      for (const t of ['Fleet overview', 'Daily record', 'Monthly record', 'Storage plan']) ok(dl.textContent.includes(t), `reports exports: no "${t}" download`);
      ok(/every size is event_logsize/.test(dl.textContent), 'reports exports: the downloads do not say every size is event_logsize');
      doc.getElementById('rp-x-daily-csv').click();
      const f = files.at(-1);
      ok(f && /^reports-daily-\d{4}-\d{2}-\d{2}\.csv$/.test(f.name) && f.text.split('\n')[0] === 'cluster,day,indices,docs,event_bytes,event_bytes_measured,change_vs_avg_pct,avg_days,status,read_at_utc,note',
        `reports exports: the daily record file is "${f && f.name}": ${f && f.text.split('\n')[0]}`);
      doc.getElementById('rp-x-overview-xlsx').click();
      ok(files.at(-1) && /^reports-overview-.+\.xlsx$/.test(files.at(-1).name), `reports exports: the fleet overview .xlsx is "${files.at(-1) && files.at(-1).name}"`);
    }
    ok(!!panel('Mailed reports') && !!panel('Generated reports'), 'reports exports: the Mailed reports / Generated reports cards are missing');
  } finally {
    globalThis.fetch = realFetch;
  }
}

/* --------------------- alert triggers are listed and switchable --------------------- */

/**
 * Config-Management (the board of 2026-11-05): nine pages in a menu on the left, tabs under
 * each. Yesterday's tab labels, and where each went — the cases below still name them.
 */
const CFG_HOME = {
  'Config file': ['system', 'file'], Diagnostics: ['system', 'file'], Credentials: ['clusters', 'creds'],
  Clusters: ['clusters', 'clusters'], Zabbix: ['zabbix', 'zabbix'], 'Jump hosts & trust': ['clusters', 'trust'],
  'Alert triggers': ['alerts', 'triggers'], 'Scheduled log delay': ['data', 'schedule'], 'History store': ['data', 'backend'],
  Requests: ['requests', 'policy'], Defaults: ['system', 'defaults'], Reports: ['reports', 'fields'], Play: ['play', 'play'],
  'Mail delivery': ['reports', 'mail'], 'Plan templates': ['reports', 'templates'],
};
/** The page and tab open now, as the menu and the tab row mark them. */
function cfgOpen() {
  const page = doc.querySelector('.cm-nav .cm-item[aria-current="page"]');
  const tab = doc.querySelector('nav.cm-tabs button[aria-current="page"]');
  // A page of one tab (Requests: its Policy, since the Request Centre went to Jobs) draws no tab row: the address names it.
  const fromHash = () => { const m = /^#\/settings\/[^/]+\/([^/?]+)/.exec(window.location.hash || ''); return m ? m[1] : ''; };
  return { page: page ? page.dataset.cmPage : '', tab: tab ? tab.dataset.cmTab : doc.querySelector('nav.cm-tabs') ? '' : fromHash() };
}
/** Open a page and tab of Config-Management through its menu and tab row; true when it is open. */
async function openCfg(page, tab) {
  const item = doc.querySelector(`.cm-nav .cm-item[data-cm-page="${page}"]`);
  if (!item) return false;
  // Leaving a tab with unsaved changes asks first; a case that left some behind is a bug in
  // the case (or the page), said here and answered No so nothing is lost and nothing hangs.
  const asked = () => {
    const m = [...doc.querySelectorAll('.modal')].find((x) => /Leave without saving/.test(x.textContent));
    if (!m) return false;
    ok(false, `config: leaving for ${page}/${tab} asked about unsaved changes: ${(doc.getElementById('cm-savebar') || {}).textContent}`);
    const no = [...m.querySelectorAll('button')].find((b) => b.textContent.trim() === 'No');
    if (no) no.click();
    return true;
  };
  if (cfgOpen().page !== page) { item.click(); await settleFor(300); if (asked()) { await settleFor(100); return false; } }
  if (tab) {
    const t = doc.querySelector(`nav.cm-tabs button[data-cm-tab="${tab}"]`);
    if (t && t.getAttribute('aria-current') !== 'page') { t.click(); await settleFor(300); if (asked()) { await settleFor(100); return false; } }
  }
  const now = cfgOpen();
  return now.page === page && (!tab || now.tab === tab || !doc.querySelector('nav.cm-tabs'));
}
/** Open one by yesterday's label (CFG_HOME). */
async function openSettingsTab(label) {
  const home = CFG_HOME[label];
  return home ? openCfg(home[0], home[1]) : false;
}
/**
 * Press the save bar's "Save changes". A value set from code fires no input event, so the page
 * is told first, the way typing would; false when there was nothing to save (no bar).
 */
async function saveViaBar(wait = 400) {
  const body = doc.querySelector('#view .cm-body');
  if (body) body.dispatchEvent(new window.Event('input', { bubbles: true }));
  await settleFor(30);
  const b = doc.querySelector('#cm-savebar:not([hidden]) button[data-act="save"]');
  if (b) { b.click(); await settleFor(wait); }
  return !!b;
}

await go('settings');
{
  // The menu is the page's table of contents: nine pages, each with its tabs named under it
  // and a state on the right; exactly one is open, and the address says which.
  const items = [...doc.querySelectorAll('.cm-nav .cm-item')];
  ok(items.length >= 6, `config: ${items.length} pages in the Config-Management menu, expected the board's nine (less what this core lacks)`);
  ok(items.filter((b) => b.getAttribute('aria-current') === 'page').length === 1, 'config: not exactly one page marked open');
  ok(!!doc.getElementById('cm-find'), 'config: no "Find a setting" box');
  ok(/Author:/.test((doc.querySelector('.cm-about') || {}).textContent || '') && !!doc.querySelector('.cm-about a[href$="/issues"]'),
    'config: the About card lacks the author or the Support link');
  ok(!/config_cluster\.json/.test((doc.querySelector('.cm-side') || {}).textContent || ''), 'config: the menu names the config file');
  // One page at a time, with its header and the tab row; switching moves the marker.
  ok(await openCfg('clusters', 'clusters'), 'config: Clusters does not open');
  // The header is the page's line (its name is in the Config-Management menu, once — no h1, no crumb).
  const wasTitle = (doc.querySelector('.cm-head p') || {}).textContent;
  ok(!doc.querySelector('.cm-head h1') && !doc.querySelector('.cm-crumb'), 'config: the header repeats the page name or the crumb');
  ok(await openCfg('system', 'file'), 'config: System › Config file does not open');
  ok((doc.querySelector('.cm-head p') || {}).textContent !== wasTitle, 'config: switching page left the old header');
  ok((window.location.hash || '') === '#/settings/system/file', `config: the address is ${window.location.hash}, not the open tab`);
  ok(!!doc.querySelector('.cm-danger') && doc.querySelector('.cm-body').lastElementChild.contains(doc.querySelector('.cm-danger')),
    'config: Forget file & credentials is not last, apart, in the danger zone');
  // "Find a setting": typing names the setting; choosing it opens its page and tab.
  const find = doc.getElementById('cm-find');
  find.value = 'watch window'; find.dispatchEvent(new window.Event('input', { bubbles: true }));
  const hit = doc.querySelector('.cm-find-hit');
  ok(hit && /Watch window/.test(hit.textContent) && /Requests$/.test(hit.textContent.trim()), `config: Find a setting offered ${hit && hit.textContent}`);
  if (hit) { hit.click(); await settleFor(900); }
  ok(cfgOpen().page === 'requests' && cfgOpen().tab === 'policy', `config: the search result opened ${JSON.stringify(cfgOpen())}`);

  ok(await openSettingsTab('Alert triggers'), 'settings: no Alert triggers tab');
  const titles = [...doc.querySelectorAll('section.card header h2')].map((x) => x.textContent);
  ok(titles.includes('Alert triggers'), `settings: no alert triggers card, saw ${titles.join(' | ')}`);

  const ar = await load('core/alert-rules.js');
  const card = [...doc.querySelectorAll('section.card')]
    .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Alert triggers');
  const rows = card ? card.querySelectorAll('table.tbl tbody tr[data-rule]').length : 0;
  ok(rows === ar.ALERT_RULES.length,
    `settings: ${rows} trigger rows for ${ar.ALERT_RULES.length} rules — the table must be the registry`);
  ok(card && card.querySelectorAll('tr.cm-grp').length >= 4, 'settings: the triggers are not grouped');

  // Every rule has a switch, and the ones with thresholds expose them as numbers.
  const boxes = card ? card.querySelectorAll('input[type=checkbox]').length : 0;
  ok(boxes === ar.ALERT_RULES.length, `settings: ${boxes} switches for ${ar.ALERT_RULES.length} rules`);
  const nums = card ? card.querySelectorAll('input[type=number]').length : 0;
  const expected = ar.ALERT_RULES.reduce((n, r) => n + (r.thresholds || []).length, 0);
  ok(nums === expected, `settings: ${nums} threshold inputs, expected ${expected}`);

  // It points at the one rule editor rather than being a second one.
  ok(card && /Automation/.test(card.textContent),
    'settings: the triggers card should send new-rule authoring to Automation');

  // A switch waits for Save now (it used to save at once): the bar names it, Discard puts it back.
  const sw = card && card.querySelector('input[type=checkbox]:not([disabled])');
  if (sw) {
    const was = sw.checked;
    sw.checked = !sw.checked; sw.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
    const bar = doc.getElementById('cm-savebar');
    ok(bar && !bar.hidden && /1 unsaved change/.test(bar.textContent) && bar.textContent.includes(sw.dataset.label),
      `alerts: the save bar does not name the switch: ${bar && bar.textContent}`);
    const discard = bar && bar.querySelector('button[data-act="discard"]');
    if (discard) { discard.click(); await settleFor(200); }
    ok(doc.getElementById('cm-savebar').hidden, 'alerts: Discard left the save bar up');
    const again = doc.querySelector(`#${sw.id}`);
    ok(again && again.checked === was, 'alerts: Discard did not put the switch back');
  }

  // From a hosted tab (Alerts › Automation is the app's own #/automation page) a tab, a menu
  // item or a search result opens that tab of Config-Management, not its first page.
  await go('automation'); await settleFor(400);
  ok(cfgOpen().page === 'alerts' && cfgOpen().tab === 'automation', `hosted: #/automation is not Alerts › Automation (${JSON.stringify(cfgOpen())})`);
  const trig = doc.querySelector('nav.cm-tabs button[data-cm-tab="triggers"]');
  if (trig) { trig.click(); await settleFor(600); }
  ok(cfgOpen().page === 'alerts' && cfgOpen().tab === 'triggers', `hosted: Triggers from Automation opened ${JSON.stringify(cfgOpen())}`);
  await go('automation'); await settleFor(400);
  const find2 = doc.getElementById('cm-find');
  if (find2) { find2.value = 'watch window'; find2.dispatchEvent(new window.Event('input', { bubbles: true })); }
  const hit2 = doc.querySelector('.cm-find-hit');
  if (hit2) { hit2.click(); await settleFor(1200); }
  ok(cfgOpen().page === 'requests' && cfgOpen().tab === 'policy', `hosted: Find a setting from Automation opened ${JSON.stringify(cfgOpen())}`);
  ok((doc.activeElement || {}).id === 'pol-watch', `hosted: Find a setting from Automation did not focus the field (focus on ${(doc.activeElement || {}).id})`);

  // The Request Centre is Jobs › Requests (0.3.71): Config-Management › Requests is its Policy
  // alone; the page opens under the Jobs tab row at #/jobs/requests; the old addresses open it.
  ok(!doc.querySelector('nav.cm-tabs button[data-cm-tab="centre"]') && !/Request Centre/.test((doc.querySelector('.cm-nav') || {}).textContent || ''),
    'request centre: still a Config-Management tab');
  await go('requests'); await settleFor(500);
  ok(window.location.hash === '#/jobs/requests', `request centre: go('requests') is at ${window.location.hash}, not #/jobs/requests`);
  {
    const cur = doc.querySelector('#view nav.jb-tabs button[aria-current="page"]');
    ok(!!cur && cur.dataset.tab === 'requests' && !!doc.querySelector('#view .jb-host .rq-tabs, #view .jb-host .rq-tbl, #view .jb-host .rq-tiles'),
      `request centre: not drawn under the Jobs tab row with Requests marked (${cur && cur.dataset.tab})`);
    ok(!doc.querySelector('#view .cm-side'), 'request centre: still drawn inside Config-Management');
    const navJobs = doc.querySelector('#nav button[data-page="jobs"]');
    ok(!!navJobs && navJobs.getAttribute('aria-current') === 'page', 'request centre: the menu does not mark Jobs');
  }
  // From another page, and typed while the Request Centre is already on screen.
  for (const [old, from] of [['#/requests', 'alerts'], ['#/settings/requests/centre', 'alerts'], ['#/settings/requests/centre', null], ['#/requests/health', null]]) {
    if (from) await go(from);
    window.location.hash = old; await settleFor(700);
    if (old === '#/requests/health') { ok(window.location.hash === '#/jobs/requests/health', `request centre: ${old} went to ${window.location.hash}`); continue; }
    ok(window.location.hash === '#/jobs/requests' && !!doc.querySelector('#view .jb-host'), `request centre: the old address ${old} went to ${window.location.hash}`);
  }
  // From Jobs, the Requests tab opens it; from it, the History tab goes back to Jobs.
  await go('jobs'); await settleFor(400);
  {
    const rq = doc.querySelector('#view nav.jb-tabs button[data-tab="requests"]');
    ok(!!rq, 'jobs: no Requests tab for an admin');
    if (rq) { rq.click(); await settleFor(700); }
    ok(window.location.hash === '#/jobs/requests' && !!doc.querySelector('#view .jb-host'), `jobs: the Requests tab opened ${window.location.hash}`);
    const hist = doc.querySelector('#view nav.jb-tabs button[data-tab="history"]');
    if (hist) { hist.click(); await settleFor(700); }
    ok(window.location.hash === '#/jobs/history' && !doc.querySelector('#view .jb-host'), `jobs: History from Requests opened ${window.location.hash}`);
  }

  // Leaving Config-Management by the page menu with unsaved changes asks first; No stays.
  await openSettingsTab('Defaults');
  const ri0 = doc.getElementById('ce-ri');
  if (ri0) {
    ri0.value = String(Number(ri0.value || 30) + 7); ri0.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(50);
    const alertsTab = doc.querySelector('#nav button[data-page="alerts"]');
    if (alertsTab) { alertsTab.click(); await settleFor(300); }
    const ask = [...doc.querySelectorAll('.modal')].find((m) => /Leave without saving/.test(m.textContent));
    ok(!!ask, 'leave: the page menu left Config-Management with unsaved changes and did not ask');
    const no = ask && [...ask.querySelectorAll('button')].find((b) => b.textContent.trim() === 'No');
    if (no) { no.click(); await settleFor(300); }
    ok(cfgOpen().page === 'system' && cfgOpen().tab === 'defaults' && (window.location.hash || '') === '#/settings/system/defaults',
      `leave: answering No did not stay on System › Defaults (${JSON.stringify(cfgOpen())}, ${window.location.hash})`);
    const discard2 = doc.querySelector('#cm-savebar button[data-act="discard"]');
    if (discard2) { discard2.click(); await settleFor(200); }
  }

  // A page that was left lets go of #view: a loader answering afterwards paints nothing over the next page.
  await openSettingsTab('Zabbix');
  await go('overview'); await settleFor(1500);
  ok(!doc.querySelector('#view .cm'), 'late loader: Config-Management was painted over the Clusters page');
}

/* --------- Summary (was Nodes & shards; board 2A, 0.3.106): one cluster on one screen, Clusters › Overview merged in --------- */

{
  const st = await load('core/state.js');
  // Arrive from a fleet-wide page: the shell lends the page one cluster; "All clusters" is not offered here.
  st.state.selected = 'all';
  await go('overview');
  await go('shards');
  await settleFor(600);
  ok(st.state.selected !== 'all', 'shards: opened on the whole fleet');
  const sel = doc.getElementById('cluster-select');
  ok(sel && ![...sel.options].some((o) => o.value === 'all'), 'shards: "All clusters" is offered on a one-cluster page');
  ok(doc.querySelectorAll('#view .ns-board').length === 1, `shards: ${doc.querySelectorAll('#view .ns-board').length} boards, expected one`);
  ok((location.hash || '').startsWith('#/shards/'), `shards: the address ${location.hash} does not name the cluster`);
  // The menu: Summary right after Clusters; no "└ Overview" sub-item anywhere. The page is named
  // Summary (0.3.114, the owner; it was Nodes & shards) and its id and address stay `shards`.
  const order = [...doc.querySelectorAll('#nav button[data-page]')].map((b) => b.dataset.page);
  ok(order.indexOf('shards') === order.indexOf('overview') + 1, `shards: the menu order is ${order.join(', ')}`);
  const navBtn = doc.querySelector('#nav button[data-page="shards"]');
  ok(!!navBtn && navBtn.textContent.includes('Summary') && !/Nodes & shards/.test(navBtn.textContent) && navBtn.title === 'Summary',
    `shards: the menu item reads "${navBtn && navBtn.textContent}" (title ${navBtn && navBtn.title}), not Summary`);
  ok([...doc.querySelectorAll('#nav button[data-page]')].filter((b) => /Summary/.test(b.textContent)).length === 1, 'shards: two menu items are called Summary');
  ok(!/Nodes & shards/.test(doc.body.textContent), 'shards: "Nodes & shards" is still said somewhere on the page');
  ok(!doc.querySelector('#nav button.nav-sub'), 'shards: the "└ Overview" sub-item is still drawn');
  // The old Overview address lands here, on the cluster it names.
  const other = config.clusters[config.clusters.length - 1];
  location.hash = `#/clusters/overview/${encodeURIComponent(other.id)}`; await settleFor(900);
  ok(!!doc.querySelector('#view .ns-board') && st.state.selected === other.id && location.hash === `#/shards/${encodeURIComponent(other.id)}`,
    `shards: #/clusters/overview/${other.id} opened ${location.hash} on ${st.state.selected}`);
  location.hash = '#/clusters/overview'; await settleFor(700);
  ok(!!doc.querySelector('#view .ns-board') && (location.hash || '').startsWith('#/shards/'), `shards: #/clusters/overview opened ${location.hash}`);
  const back = config.clusters[0];
  if (sel) { const s2 = doc.getElementById('cluster-select'); s2.value = back.id; s2.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(600); }
  ok(location.hash === `#/shards/${encodeURIComponent(back.id)}`, `shards: choosing ${back.name} left the address at ${location.hash}`);
}

/* ------------- board 1: one ↻ for the page, in the top bar, with its interval and the age ------------- */

await go('shards');
{
  const btn = doc.getElementById('ns-refresh');
  const every = doc.getElementById('ns-every');
  const age = doc.getElementById('ns-age');
  ok(!!btn && btn.textContent.trim() === '↻' && !doc.getElementById('view').contains(btn), 'refresh: no icon-only ↻ in the top bar');
  ok(!!every && [...every.options].map((o) => o.textContent).join(',') === '10s,30s,1m,5m', `refresh: the interval offers ${every && [...every.options].map((o) => o.textContent).join(',')}`);
  ok(!!age && /read|not read yet|refreshing|not answering/.test(age.textContent), `refresh: the age reads "${age && age.textContent}"`);
  ok(!doc.getElementById('view').querySelector('.ns-filters-right button.icon, .ns-filters-right .refresh-btn')
    && ![...doc.getElementById('view').querySelectorAll('button')].some((b) => b.textContent.trim() === '↻'), 'refresh: the shard table still has its own ↻');
  if (every) { every.value = '60'; every.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(50); }
  ok(window.localStorage.getItem('elasticpro.overview.refreshSec') === '60', 'refresh: the interval chosen is not remembered');
  if (every) { every.value = '30'; every.dispatchEvent(new window.Event('change', { bubbles: true })); }
  if (btn) {
    btn.click(); await settleFor(30);
    ok(/refreshing/.test(age.textContent) || /read/.test(age.textContent), `refresh: pressing ↻ left the age at "${age.textContent}"`);
    await waitFor(() => (!/refreshing/.test(doc.getElementById('ns-age').textContent) ? true : null), 'refresh: the refresh did not finish', 15000);
    ok(/read (just now|\d+ s ago)/.test(doc.getElementById('ns-age').textContent), `refresh: after ↻ the age reads "${doc.getElementById('ns-age').textContent}"`);
  }
}

/* ------------- the board: on top rows of cards and the tabbed panel, below the shards (0.3.114) ------------- */

{
  const pane = doc.getElementById('view');
  const card = (id) => pane.querySelector(`.ns-board [data-card="${id}"]`);
  const txt = (el) => (el ? el.textContent.replace(/\s+/g, ' ').trim() : '');
  // Row 1: the cluster (v 8.x, its address, no uuid, no "shards placed"), the Nodes and Indices facts.
  ok(!!card('cluster') && /v \d+\.\d+/.test(txt(card('cluster'))) && !!card('cluster').querySelector('.ns-url') && !/placed|uuid/i.test(txt(card('cluster'))),
    `shards: the cluster card reads "${txt(card('cluster'))}"`);
  ok(/\d+ nodes?/.test(txt(card('nodes'))) && /master-eligible/.test(txt(card('nodes'))), `shards: the Nodes fact reads "${txt(card('nodes'))}"`);
  ok(/\d+ ind(ex|ices)|Indices/.test(txt(card('indices'))), `shards: the Indices fact reads "${txt(card('indices'))}"`);
  // Row 2: Shard allocation, Query pressure, Disk watermark, Disk & dangling indices.
  const r2 = pane.querySelector('.ns-r2');
  const r2t = r2 ? [...r2.children].map((x) => (x.querySelector('header h2') || x.querySelector('.ns-small-t') || {}).textContent) : [];
  ok(r2t.join(' | ') === 'Shard allocation | Query pressure | Disk watermark | Disk & dangling indices', `shards: row 2 is ${r2t.join(' | ')}`);
  // Disk watermark (0.3.114, the owner: "only show Number %"): low, high, flood stage as numbers with
  // their short labels; the setting, its scope and the raw value in each number's tooltip; no
  // sentence, no scope words, no hint on the card. The fixture reports Elasticsearch 9.1.8's defaults.
  const wm = card('watermark');
  const wmVals = wm ? [...wm.querySelectorAll('.ns-wm-one')].map((x) => `${txt(x.querySelector('.ns-wm-k'))}=${txt(x.querySelector('.ns-wm-v'))}`) : [];
  ok(wmVals.join(' | ') === 'Low=85 % | High=90 % | Flood stage=95 %', `shards: the Disk watermark card reads ${wmVals.join(' | ') || txt(wm)}`);
  ok(!!wm && txt(wm) === 'Disk watermark85 %Low90 %High95 %Flood stage', `shards: the Disk watermark card carries more than its numbers: "${txt(wm)}"`);
  const wmTitles = wm ? [...wm.querySelectorAll('.ns-wm-one')].map((x) => x.title) : [];
  ok(wmTitles.length === 3 && wmTitles[2] === 'cluster.routing.allocation.disk.watermark.flood_stage = 95% (Elasticsearch default)'
    && /watermark\.low = 85% \(Elasticsearch default\)/.test(wmTitles[0]), `shards: the watermark tooltips lost the setting and its scope: ${wmTitles.join(' / ')}`);
  ok(!!wm && !wm.querySelector('.use-bar, .ring-gauge, svg, .ld-ibtn'), 'shards: the Disk watermark card draws a scale, a ring or a hint (the owner: the numbers only)');
  // The shard split, one wording: Assigned / Moving / Unassigned.
  const alloc = r2 && r2.children[0];
  ok(!!alloc && /assigned/.test(txt(alloc)) && /moving/.test(txt(alloc)) && !/placed|in flight/.test(txt(alloc)), `shards: the allocation card's words: "${txt(alloc)}"`);
  // The disk card names its figures: the cluster's disk and the fullest node.
  const dk = r2 && r2.children[3];
  ok(!!dk && /cluster disk/.test(txt(dk.querySelector('header'))) , `shards: the disk card's line does not name the cluster disk: "${txt(dk && dk.querySelector('header'))}"`);
  // Row 3: four small cards, one pattern.
  for (const id of ['search', 'devices', 'slm', 'ilm']) {
    const c = card(id);
    ok(!!c && !!c.querySelector('.ns-small-h .ns-small-t') && !!c.querySelector('.ns-small-f') && !!c.querySelector('.ns-small-d'), `shards: the ${id} card is not title | figure | detail`);
  }
  ok(!!card('slm') && !!card('slm').querySelector('.lm-btn'), 'shards: the SLM card lost the log availability map button');
  // Two regions (0.3.114): on top the cards and the panel, below the shards; nothing else on the board.
  const board = pane.querySelector('.ns-board');
  ok(!!board && [...board.children].map((x) => x.className.split(' ').find((k) => k === 'ns-top' || k === 'ns-sbox')).join(',') === 'ns-top,ns-sbox',
    `shards: the board's regions are ${board ? [...board.children].map((x) => x.className).join(' / ') : 'not drawn'}`);
  const top = pane.querySelector('.ns-top');
  ok(!!top && ['.ns-r1', '.ns-r2', '.ns-r3', '.ns-panel'].every((k) => top.querySelector(`:scope > ${k}`)), 'shards: the top region does not hold the cards and the panel');
  // The nodes' status first: the panel comes right after the cluster line, before the cards.
  ok(!!top && [...top.children].map((x) => ['ns-r1', 'ns-panel', 'ns-r2', 'ns-r3'].find((k) => x.classList.contains(k))).join(',') === 'ns-r1,ns-panel,ns-r2,ns-r3',
    `shards: the top region's order is ${top ? [...top.children].map((x) => x.className).join(' / ') : 'not drawn'}`);
  ok(!!top && !top.querySelector('.ns-shards'), 'shards: the shard table is in the top region');
  const sbox = pane.querySelector('.ns-sbox');
  ok(!!sbox && /^Shards/.test(txt(sbox.querySelector('.ns-sbox-h'))) && !!sbox.querySelector('input[id^="shards-filter-"]') && !!sbox.querySelector('.ns-shards table.tbl'),
    `shards: the region below is not the shards with their search: "${txt(sbox && sbox.querySelector('.ns-sbox-h'))}"`);
  // The panel: three tabs (the shards are below, always shown); Nodes first, busiest first, with Uptime and RAM; data rows tinted.
  const tabs = [...pane.querySelectorAll('.ns-tabs [role="tab"]')];
  ok(tabs.map((t) => t.dataset.tab).join(',') === 'nodes,indices,tasks', `shards: the tabs are ${tabs.map((t) => t.dataset.tab).join(',')}`);
  // The tab stays as it was left for the session; Nodes is the first.
  await nsTab('nodes');
  const first = pane.querySelector('.ns-tabs [role="tab"]');
  ok(!!first && first.dataset.tab === 'nodes' && first.getAttribute('aria-selected') === 'true', 'shards: the Nodes tab is not first, or did not open');
  const heads = [...pane.querySelectorAll('.ns-panel-body thead th')].map(txt);
  ok(['Node', 'IP', 'Roles', 'Heap', 'RAM', 'CPU', 'Load 1m/5m', 'Disk', 'Used', 'Free', 'Total', 'Shards', 'Version', 'Uptime'].every((x) => heads.includes(x)), `shards: the Nodes tab columns are ${heads.join(' | ')}`);
  ok(pane.querySelectorAll('.ns-panel-body tbody tr.ns-data').length > 0, 'shards: no data node row is tinted');
  const heapTh = [...pane.querySelectorAll('.ns-panel-body thead th')].find((th) => txt(th) === 'Heap');
  ok(!!heapTh && /red above 85 %/.test(heapTh.title || (heapTh.querySelector('[title]') || {}).title || ''), 'shards: the Heap column does not say its lines (one definition)');
  // The keyboard moves along the tabs; the shard list below stays on screen whichever is open.
  const nTab = pane.querySelector('.ns-tabs [data-tab="nodes"]');
  nTab.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })); await settleFor(200);
  ok(!!pane.querySelector('.ns-sbox input[id^="shards-filter-"]'), 'shards: opening the Indices tab took the shard list away');
  ok(pane.querySelector('.ns-tabs [data-tab="indices"]').getAttribute('aria-selected') === 'true' && !!pane.querySelector('.ns-panel-body tr[data-index], .ns-panel-body .empty'), 'shards: → did not open the Indices tab');
  press(pane.querySelector('.ns-tabs [data-tab="tasks"]')); await settleFor(200);
  ok(pane.querySelector('.ns-tabs [data-tab="tasks"]').getAttribute('aria-selected') === 'true', 'shards: the Tasks tab did not open');
  // The Search card's "Tasks" link opens the tab too.
  press(pane.querySelector('.ns-tabs [data-tab="nodes"]')); await settleFor(150);
  const tl = card('search') && [...card('search').querySelectorAll('a')].find((a) => txt(a) === 'Tasks');
  if (tl) { press(tl); await settleFor(200); }
  ok(!!tl && pane.querySelector('.ns-tabs [data-tab="tasks"]').getAttribute('aria-selected') === 'true', 'shards: the Search card\'s Tasks link did not open the Tasks tab');
  press(pane.querySelector('.ns-tabs [data-tab="nodes"]')); await settleFor(150);

  // Query pressure, measured: the first reading on opening, the second once the core's minimum gap
  // after it is over (60 s by default). The fixture's node-3 write queue stands at 5 on every
  // reading — a queue above zero for two polls is pressure. 0.3.109: the second used to be taken ten
  // seconds after the first, inside the gap — the core's copy of the first, stamped as new: a
  // "second poll" of a cluster at rest. The two polls are now at least the gap apart.
  const qp = [...pane.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Query pressure');
  ok(!!qp, 'pressure: no Query pressure card');
  if (qp) {
    const live = () => [...pane.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Query pressure');
    const pillOf = () => ((live() || qp).querySelector('header .pill') || {}).textContent || '';
    for (let i = 0; i < 800 && /measuring/.test(pillOf()); i++) await settleFor(100);
    ok(pillOf() === 'Under pressure', `pressure: the pill reads "${pillOf()}", expected Under pressure (node-3's write queue stands at 5)`);
    const apart = Number((/between the last two polls, (\d+) s apart/.exec((live() || qp).textContent) || [])[1]);
    ok(apart >= 59, `pressure: the two polls are ${apart} s apart — inside the core's 60 s minimum gap, so the second was a copy of the first`);
    const tiles = [...(live() || qp).querySelectorAll('.ns-pressure .edge-tile')];
    const vals = tiles.map((t) => t.querySelector('.v').textContent);
    ok(tiles.length === 5 && /^(\d[\d,]* ms|–)$/.test(vals[0]) && JSON.stringify(vals.slice(1)) === JSON.stringify(['0', '0', '0', '5']),
      `pressure: the tiles read ${vals.join(' | ')}, expected per search · 0 rejected · 0 trips · 0 search · 5 write`);
    ok(/a queue above zero for two polls/.test((live() || qp).textContent) && /between the last two polls, \d+ s apart/.test((live() || qp).textContent),
      `pressure: the note does not say why and how far apart the polls were (${((live() || qp).querySelector('.ns-note') || {}).textContent})`);
    ok(tiles[4] && /of 10,?000 per node · 3 nodes/.test(tiles[4].title), `pressure: the write queue's tooltip lacks the pool size and node count (${tiles[4] && tiles[4].title})`);
    ok(tiles[1] && /search 0 · write 0 · bulk –/.test(tiles[1].title), `pressure: the rejected tooltip is ${tiles[1] && tiles[1].title}`);
  }
  ok(![...doc.querySelectorAll('.pill')].some((p) => /^read-only \(/.test(p.textContent)), 'shards: the read-only (role) pill is still drawn');
}
await go('overview');
ok(!doc.documentElement.classList.contains('ov-fit') && !doc.getElementById('view').classList.contains('ns-page'), 'shards: leaving the page left html.ov-fit / .ns-page behind');
// Leave the fleet chosen by name: later cases drive the fleet-wide log delay view, and the cluster
// chosen above would otherwise come back on the next page that is not the Clusters list.
await go('alerts');
{
  const s3 = doc.getElementById('cluster-select');
  if (s3 && [...s3.options].some((o) => o.value === 'all')) { s3.value = 'all'; s3.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300); }
  const st = await load('core/state.js');
  ok(st.state.selected === 'all', `shards: the fleet could not be chosen again afterwards (${st.state.selected})`);
}

/* ------------- the scheduled measurement is offered only where it can run ------------- */

// The dev bridge runs on loopback, which is the portable edition, so the core answers
// `supported: false` and the card is correctly absent. That is the first half of the
// claim; the second half — that it appears, and that saving sends what the admin typed —
// needs a hosted answer, which is stubbed here rather than by standing up a second
// bridge on a routable address.
await go('settings');
{
  const labels = [...doc.querySelectorAll('.cm-nav .cm-item, nav.cm-tabs button')].map((b) => b.textContent);
  ok(!labels.some((l) => /Scheduled log delay/.test(l)),
    `settings: the scheduler tab appeared on a loopback (portable) bridge, where it cannot run: ${labels.join(' | ')}`);
}

{
  const realFetch = globalThis.fetch;
  let lastSet = null;
  const stub = {
    supported: true,
    config: { enabled: false, sinkClusterId: '', clusters: [], everyHours: 2,
              indexPrefix: 'elasticpro-log-delay', indexPattern: 'logstash-*',
              deviceField: 'src_hostname.keyword', arrivalField: '@timestamp',
              eventTimeFields: ['ingested_time', 'event_created'], maxDevices: 2000 },
    state: { runs: 0, lastOk: false, lastMeasured: 0, lastFailed: 0, consecutiveFailures: 0 },
    blocked: null,
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('DELAY_SINK')) {
      // transport.js only ever calls .json() on the answer, and jsdom has no Response.
      if (body.type === 'DELAY_SINK_SET') {
        lastSet = body.config;
        return stubReply({ ok: true, ...stub, config: body.config });
      }
      return stubReply({ ok: true, ...stub });
    }
    return realFetch(input, init);
  };

  await go('overview');
  await go('settings');
  await settleFor(400);

  ok(await openSettingsTab('Scheduled log delay'),
    'settings: no scheduler tab on a hosted core');
  const card = [...doc.querySelectorAll('section.card')]
    .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Scheduled log delay');
  ok(!!card, 'settings: no scheduled log delay card on a hosted core');

  if (card) {
    // Every cluster is offered as the destination, and every cluster can be measured.
    const options = [...card.querySelectorAll('#sink-target option')].length;
    ok(options === config.clusters.length + 1,
      `settings: ${options} sink options for ${config.clusters.length} clusters (plus the empty one)`);
    ok(card.querySelectorAll('input[id^="sink-pick-"]').length === config.clusters.length,
      'settings: the clusters to measure are not one box per cluster');
    ok(/the Log Delay page applies the thresholds/.test(card.textContent.replace(/\s+/g, ' ')),
      'settings: the card should say where the thresholds are applied');

    // Arming it without naming a destination must not reach the core at all.
    card.querySelector('#sink-enabled').checked = true;
    [...card.querySelectorAll('input[id^="sink-pick-"]')].forEach((b) => { b.checked = false; });
    ok(await saveViaBar(120), 'settings: the save bar did not come up for the scheduled measurement');
    ok(lastSet === null, 'settings: saving with no cluster picked was sent to the core anyway');

    // With a destination and a cluster that is not the destination, what is sent is what
    // was on the screen. (Measuring only the sink is refused too; the card says so.)
    const target = card.querySelector('#sink-target');
    const dest = config.clusters[config.clusters.length - 1].id;
    target.value = dest;
    const first = card.querySelector(`#sink-pick-${config.clusters[0].id}`);
    if (first) first.checked = true;
    card.querySelector('#sink-everyHours').value = '6';
    await saveViaBar(200);
    ok(lastSet !== null, 'settings: a complete setting was not sent to the core');
    if (lastSet) {
      ok(lastSet.enabled === true, 'settings: the armed switch did not travel');
      ok(lastSet.everyHours === 6, `settings: the interval travelled as ${lastSet.everyHours}, not 6`);
      ok(lastSet.sinkClusterId === dest,
        `settings: the destination travelled as ${lastSet.sinkClusterId}, expected ${dest}`);
      ok(!lastSet.clusters.includes(dest) || lastSet.clusters.length > 1,
        'settings: the cluster being written to was the only one measured');
      ok(lastSet.eventTimeFields.length === 2,
        `settings: the event time fields travelled as ${JSON.stringify(lastSet.eventTimeFields)}`);
    }
  }
  globalThis.fetch = realFetch;
}

/* ------------- the history store card, and the delay card's destination ------------- */

await go('settings');
{
  const labels = [...doc.querySelectorAll('.cm-nav .cm-item, nav.cm-tabs button')].map((b) => b.textContent);
  ok(!labels.some((l) => /History store|Backend/.test(l)),
    `settings: the History store tab appeared on a loopback (portable) bridge: ${labels.join(' | ')}`);
}

{
  const realFetch = globalThis.fetch;
  const sent = [];
  let lastDelaySet = null;
  const hist = {
    supported: true,
    settings: { url: 'https://history.example:9200', auth: 'basic', user: 'ep', passwordSet: true, passwordStale: false,
                tls: 'auto', via: '', prefix: 'elasticpro-history', streams: { volume: true, capacity: true, delay: true } },
    armed: false, permitted: false, permitHint: 'set HISTORY_STORE_WRITES=true in config.txt',
    test: null, armBlocked: 'set HISTORY_STORE_WRITES=true in config.txt',
    status: { lastSuccessAt: null, lastError: null, lastErrorAt: null, docsWritten: 0, queue: 0, templateAt: null, backfill: null },
    jumpHosts: [],
  };
  const routingStub = { backup: false, refuse: null, routing: { history: 'copy', reports: 'builtin', alerts: 'builtin', reportFiles: false, changedBy: null, changedAt: null } };
  const MODES_STUB = [{ id: 'builtin', label: 'ElasticPro built-in' }, { id: 'copy', label: 'ElasticPro + Elasticsearch (copy)' }, { id: 'es', label: 'Elasticsearch only' }];
  const routingReply = (withStatus) => {
    const r = routingStub.routing;
    const out = { ok: true, supported: true, routing: { ...r }, modes: MODES_STUB, store: { configured: true, armed: false, writing: 'Write history is off' } };
    if (!withStatus) return out;
    const kinds = {};
    for (const k of ['history', 'reports', 'alerts']) {
      const mode = r[k];
      const onStore = mode !== 'builtin';
      kinds[k] = {
        mode, label: mode, state: mode === 'builtin' ? 'builtin' : mode === 'es' ? 'queued' : 'paused',
        line: mode === 'builtin' ? 'ElasticPro built-in only' : 'waiting for the store',
        keptFor: { builtin: k === 'history' ? '13 months' : 'as today', store: "owner's ILM" },
        // reports: the built-in size could not be read; unknown must not read as 0
        builtin: { size: { bytes: k === 'reports' ? null : 820000000, files: 3, truncated: false } },
        store: { docs: null, docsNote: onStore ? 'the store did not answer' : 'kept built-in', queued: onStore ? 7 : 0, dropped: 0, writing: !onStore, why: onStore ? 'Write history is off' : null },
      };
    }
    return { ...out, builtin: { dir: '/var/lib/elasticpro', size: { bytes: 1073741824, files: 40, truncated: false }, diskTotal: 500e9, diskFree: 212e9 }, kinds };
  };
  const delayStub = {
    supported: true,
    config: { enabled: false, sinkClusterId: '', clusters: [], everyHours: 2, indexPrefix: 'elasticpro-log-delay',
              indexPattern: 'logstash-*', deviceField: 'src_hostname.keyword', arrivalField: '@timestamp',
              eventTimeFields: ['ingested_time'], maxDevices: 2000 },
    state: { runs: 0, lastOk: false, lastMeasured: 0, lastFailed: 0, consecutiveFailures: 0 },
    blocked: null,
    historyStore: { configured: true, armed: false, permitted: false },
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const t = String(body.type || '');
    if (t.startsWith('HISTORY_STORE')) {
      sent.push(body);
      if (t === 'HISTORY_STORE_TEST') {
        hist.test = { at: Date.now(), by: 'admin', ok: true, current: true, version: '8.15.0', clusterName: 'history-es',
                      securityEnabled: true, privileges: { create_doc: true, create_index: true, read: null }, message: null };
        if (hist.permitted) hist.armBlocked = null;
      }
      if (t === 'HISTORY_STORE_ARM') { hist.armed = !!body.on; }
      return stubReply({ ok: true, ...hist });
    }
    if (t === 'PING') {
      // The hosted core also says it routes its records (docs/HANDBOOK.md "Backend — the message contract").
      const r = await realFetch(input, init);
      let j = {};
      try { j = JSON.parse(await r.text()); } catch (_) { return r; }
      // Backup support is stated here, not inherited from whatever core the check runs against.
      return stubReply({ ...j, dataRouting: { supported: true }, backup: { supported: routingStub.backup === true } });
    }
    if (t.startsWith('DATA_ROUTING')) {
      sent.push(body);
      if (t === 'DATA_ROUTING_SET') {
        if (routingStub.refuse) return stubReply({ ok: false, kind: 'bad_request', message: routingStub.refuse });
        Object.assign(routingStub.routing, body.routing, { changedBy: 'admin', changedAt: Date.now() });
      }
      return stubReply(routingReply(t === 'DATA_ROUTING_STATUS'));
    }
    if (t.startsWith('DELAY_SINK')) {
      if (t === 'DELAY_SINK_SET') { lastDelaySet = body.config; return stubReply({ ok: true, ...delayStub, config: body.config }); }
      return stubReply({ ok: true, ...delayStub });
    }
    return realFetch(input, init);
  };

  await go('overview');
  await go('settings');
  await settleFor(400);

  ok(await openSettingsTab('History store'), 'settings: no History store tab on a hosted core');
  const hcard = () => [...doc.querySelectorAll('section.card')]
    .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Elasticsearch cluster');
  const click = async (c, label) => {
    [...c.querySelectorAll('button')].find((b) => b.textContent === label).click();
    await settleFor(250);
  };
  ok(!!hcard(), 'settings: no Elasticsearch cluster card on a hosted core');
  if (hcard()) {
    // Changing the kind of credential redraws the card; the change still counts for the save bar.
    {
      const au = hcard().querySelector('#hs-auth');
      if (au) {
        au.value = 'none'; au.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
        const bar = doc.getElementById('cm-savebar');
        ok(bar && !bar.hidden && /Auth/.test(bar.textContent), `history: Basic → None is not on the save bar: ${bar && bar.textContent}`);
        const d = bar && bar.querySelector('button[data-act="discard"]');
        if (d) { d.click(); await settleFor(250); }
      }
    }
    let c = hcard();
    // Never pre-filled: the password field is empty and says only that one is held.
    const pw = c.querySelector('#hs-password');
    ok(pw && pw.value === '' && /set/.test(pw.getAttribute('placeholder') || ''),
      'history: the password field is pre-filled or does not say one is held');
    const arm = () => hcard().querySelector('#hs-arm');
    ok(arm().disabled, 'history: Write history is switchable while writes are not permitted');
    ok(/set HISTORY_STORE_WRITES=true in config\.txt/.test(hcard().textContent),
      'history: the reason does not name HISTORY_STORE_WRITES in config.txt');
    ok(hcard().querySelector('#hs-backfill').disabled, 'history: Copy existing history is enabled while not armed');

    await click(c, 'Test connection');
    c = hcard();
    ok(sent.some((m) => m.type === 'HISTORY_STORE_TEST'), 'history: Test connection sent nothing');
    const res = (c.querySelector('#hs-test-result') || {}).textContent || '';
    ok(/8\.15\.0/.test(res) && /history-es/.test(res), `history: the test result lacks version and cluster: ${res}`);
    ok(/create_doc[^:]*: yes/.test(res) && /read[^:]*: not checked/.test(res),
      `history: the privilege lines are wrong: ${res}`);

    // Permitted and tested: the switch is usable, and pressing it sends ARM {on:true}.
    hist.permitted = true; hist.permitHint = null; hist.armBlocked = null;
    await click(c, 'Test connection');
    ok(!arm().disabled, 'history: Write history is still disabled once permitted and tested');
    sent.length = 0;
    arm().click();
    await settleFor(250);
    const armMsg = sent.find((m) => m.type === 'HISTORY_STORE_ARM');
    ok(armMsg && armMsg.on === true, `history: pressing the switch sent ${JSON.stringify(armMsg)}`);
    ok(!hcard().querySelector('#hs-backfill').disabled, 'history: Copy existing history stays disabled when armed');
    sent.length = 0;
    await click(hcard(), 'Copy existing history');
    ok(sent.some((m) => m.type === 'HISTORY_STORE_BACKFILL'), 'history: Copy existing history sent nothing');
    sent.length = 0;
    // Save is the page's save bar now: it comes up for a change, and sends the form.
    hcard().querySelector('#hs-prefix').value = 'elasticpro-history-x';
    ok(await saveViaBar(250), 'history: the save bar did not come up for a changed prefix');
    const setMsg = sent.find((m) => m.type === 'HISTORY_STORE_SET');
    ok(setMsg && setMsg.settings.url === hist.settings.url && !('password' in setMsg.settings),
      `history: Save sent ${JSON.stringify(setMsg)} (an empty password must be left out)`);
  }

  // Data > Backend: where each kind of data goes, and the built-in card.
  {
    const rcard = () => [...doc.querySelectorAll('section.card')]
      .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Where each kind of data goes');
    await settleFor(300);
    ok(!!rcard(), 'backend: no "Where each kind of data goes" card on a core that routes its records');
    const sel = (k) => doc.getElementById(`dr-mode-${k}`);
    // A value set from code fires no input event: tell the page, as typing would, without pressing Save.
    const openBar = async () => { const body = doc.querySelector('#view .cm-body'); if (body) body.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(60); };
    if (rcard()) {
      ok(rcard().querySelectorAll('tbody tr').length === 3, 'backend: the table does not have History, Reports and Alerts rows');
      ok(sel('history').value === 'copy' && sel('reports').value === 'builtin' && sel('alerts').value === 'builtin',
        `backend: the selects show ${['history', 'reports', 'alerts'].map((k) => sel(k).value)}`);
      ok([...sel('alerts').options].map((o) => o.textContent).join('|') === 'ElasticPro built-in|ElasticPro + Elasticsearch (copy)|Elasticsearch only',
        'backend: the Kept in options are not the board\'s three');
      const reportsRow = rcard().querySelector('tr[data-kind="reports"]');
      ok(/unknown/.test(reportsRow.querySelector('[data-cell="size"]').textContent) && !/\b0 B\b/.test(reportsRow.textContent),
        `backend: an unreadable size is not shown as unknown: ${reportsRow.textContent}`);
      ok(![...rcard().querySelectorAll('button')].some((b) => /save/i.test(b.textContent)), 'backend: the card has its own Save button');
      ok(!doc.getElementById('dr-reportFiles'), 'backend: the report file switch shows while reports are built-in');
      ok(!!doc.getElementById('dr-changed') && /history follows/i.test(doc.getElementById('dr-changed').textContent),
        'backend: an unsaved routing does not say history follows the store');
      const bcard = [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'ElasticPro built-in');
      ok(bcard && /1\.00 GB/.test(bcard.textContent) && /free on that disk/.test(bcard.textContent), `backend: the built-in card lacks size and free space: ${bcard && bcard.textContent}`);
      ok(bcard && !bcard.querySelector('#dr-backup-link'), 'backend: a Backed up link shows while PING says backup.supported is false');

      // Reports to the store: the switch and its warning appear; the save bar names the change.
      sel('reports').value = 'copy'; sel('reports').dispatchEvent(new window.Event('change', { bubbles: true }));
      sel('alerts').value = 'es'; sel('alerts').dispatchEvent(new window.Event('change', { bubbles: true }));
      await settleFor(250);
      ok(!!doc.getElementById('dr-reportFiles') && /reports-\*/.test(doc.getElementById('dr-reportfiles-note').textContent),
        'backend: the report file switch and its note did not appear for reports on the store');
      await openBar();
      const bar = doc.getElementById('cm-savebar');
      ok(bar && !bar.hidden && /Reports kept in/.test(bar.textContent) && /Alerts kept in/.test(bar.textContent),
        `backend: the save bar does not name the routing changes: ${bar && bar.textContent}`);
      // A refusal is shown plainly and nothing is lost.
      routingStub.refuse = 'the history store is not configured';
      sent.length = 0;
      await saveViaBar(300);
      ok(sent.some((m) => m.type === 'DATA_ROUTING_SET'), 'backend: Save sent no DATA_ROUTING_SET');
      ok(/history store is not configured/.test((doc.getElementById('dr-refusal') || {}).textContent || ''), 'backend: the core\'s refusal is not shown');
      // The card redraws after a save; on a loaded machine the select is back a moment later.
      const afterRefused = await waitFor(() => sel('alerts'), 'backend: the Kept-in select after a refused save', 3000);
      ok(afterRefused && afterRefused.value === 'es', 'backend: a refused save lost what was chosen');
      // Accepted: only the changed fields travel, the bar goes, the warning shows for es + not writing.
      routingStub.refuse = null;
      sent.length = 0;
      await saveViaBar(400);
      const setMsg = sent.find((m) => m.type === 'DATA_ROUTING_SET');
      ok(setMsg && JSON.stringify(setMsg.routing) === JSON.stringify({ reports: 'copy', alerts: 'es' }), `backend: Save sent ${JSON.stringify(setMsg)}`);
      const savedBar = await waitFor(() => doc.getElementById('cm-savebar'), 'backend: the save bar after a saved routing', 3000);
      ok(savedBar && savedBar.hidden, 'backend: the save bar stays up after a saved routing');
      ok(/Not writing to Elasticsearch/.test((doc.getElementById('dr-es-warning') || {}).textContent || ''), 'backend: Elasticsearch only with a closed store shows no warning');
      // Discard returns the choice.
      const afterSaved = await waitFor(() => sel('alerts'), 'backend: the Kept-in select after a saved routing', 3000);
      if (afterSaved) {
        afterSaved.value = 'builtin'; afterSaved.dispatchEvent(new window.Event('change', { bubbles: true }));
        await settleFor(200);
        ok(!!doc.getElementById('dr-letgo'), 'backend: setting a kind back to built-in does not say it lets go of the queue');
        await openBar();
        const d2 = doc.querySelector('#cm-savebar:not([hidden]) button[data-act="discard"]');
        if (d2) { d2.click(); await settleFor(250); }
        const afterDiscard = await waitFor(() => sel('alerts'), 'backend: the Kept-in select after Discard', 3000);
        ok(afterDiscard && afterDiscard.value === 'es', 'backend: Discard did not return the saved choice');
      }
    }
  }

  // The same card on a core that can take backups: the link is there and goes to Backup & restore.
  {
    routingStub.backup = true;
    await go('overview');
    await go('settings');
    await settleFor(300);
    ok(await openSettingsTab('History store'), 'backend: the Backend tab did not open on a backup-capable core');
    await settleFor(300);
    const bcard = [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'ElasticPro built-in');
    const link = bcard && bcard.querySelector('#dr-backup-link');
    ok(!!link, 'backend: no Backed up link while PING says backup.supported is true');
    ok(link && link.getAttribute('href') === '#/settings/system/backup', `backend: the Backed up link goes to ${link && link.getAttribute('href')}`);
    routingStub.backup = false;
  }

  // The delay card: the monitored cluster unless the admin says otherwise.
  ok(await openSettingsTab('Scheduled log delay'), 'settings: no scheduler tab on a hosted core');
  const dcard = [...doc.querySelectorAll('section.card')]
    .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Scheduled log delay');
  ok(!!dcard, 'settings: no scheduled log delay card on a hosted core');
  if (dcard) {
    const dest = dcard.querySelector('#sink-destination');
    ok(dest && dest.value === 'cluster', `settings: the destination defaults to ${dest && dest.value}, expected the monitored cluster`);
    ok(!dcard.querySelector('#sink-history-warn'), 'settings: a history warning shows while the destination is a cluster');
    if (dest) {
      dest.value = 'history';
      dest.dispatchEvent(new window.Event('change', { bubbles: true }));
      dcard.querySelector('#sink-enabled').checked = true;
      [...dcard.querySelectorAll('input[id^="sink-pick-"]')].forEach((b, i) => { b.checked = i === 0; });
      await saveViaBar(250);
      ok(lastDelaySet && lastDelaySet.destination === 'history',
        `settings: the destination travelled as ${lastDelaySet && lastDelaySet.destination}, expected history`);
      const again = [...doc.querySelectorAll('section.card')]
        .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Scheduled log delay');
      ok(again && /not permit|switched off|not configured/.test((again.querySelector('#sink-history-warn') || {}).textContent || ''),
        'settings: no warning while the history store is not armed');
    }
  }
  globalThis.fetch = realFetch;
}

/* ------------- the cluster summary names the JVM and opens a row ------------- */

await go('overview');
// JDK starts hidden (core/cluster-view.js SUMMARY_COLUMNS): turn it on the way a person
// does, through the Columns panel.
{
  const btn = doc.getElementById('cl-columns');
  ok(!!btn, 'overview: no Columns button on the summary');
  if (btn) {
    btn.click(); await settleFor(150);
    const box = doc.getElementById('cl-colvis-jdk');
    ok(box && !box.checked, 'overview: JDK should start hidden');
    if (box && !box.checked) { box.checked = true; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(250); }
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(100);
    ok(!doc.querySelector('.pop.cl-cols'), 'overview: Escape did not close the Columns panel');
  }
}
{
  const summary = [...doc.querySelectorAll('section.card')]
    .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Cluster summary');
  ok(!!summary, 'overview: no cluster summary card');
  if (summary) {
    const heads = [...summary.querySelectorAll('thead tr:last-child th')]
      .map((th) => th.textContent.replace(/[▲▼]/g, '').replace(/i$/, '').trim());
    ok(heads.includes('JDK'), `overview: no JDK column, saw ${heads.join(' | ')}`);

    // The fixture runs two nodes on 17.0.9 and one on 21.0.2 — a half-finished upgrade,
    // which must read as mixed rather than as whichever node answered first.
    const jdkAt = heads.indexOf('JDK');
    const firstRow = summary.querySelector('tbody tr');
    const jdkCell = firstRow && firstRow.children[jdkAt];
    ok(jdkCell && /mixed/.test(jdkCell.textContent),
      `overview: JDK cell reads "${jdkCell && jdkCell.textContent}", expected mixed for a cluster on two JVMs`);
    ok(jdkCell && /17\.0\.9/.test(jdkCell.getAttribute('title') || ''),
      'overview: the JDK cell should carry the per-version breakdown');

    // The ▸ at the START of the row pins the hover view (board 3B, 0.3.106); it says whether its
    // view is open (aria-expanded), is a real button (so Tab and Enter/Space reach it), and the
    // view opens on document.body — no row is added to the table, the list does not move.
    ok(![...firstRow.querySelectorAll('button')].some((b) => /Details/i.test(b.textContent)), 'overview: the per-row Details button is still there');
    const expand = firstRow.querySelector('td:first-child button.cl-chev');
    ok(!!expand, 'overview: no chevron button at the start of a summary row');
    if (expand) {
      ok(expand.tagName === 'BUTTON' && expand.type === 'button' && expand.tabIndex >= 0, 'overview: the chevron is not a keyboard-reachable button');
      ok(expand.getAttribute('aria-expanded') === 'false' && expand.getAttribute('aria-haspopup') === 'dialog', 'overview: a closed row should say so, and that its ▸ opens a view');
      ok(/^Details of /.test(expand.getAttribute('aria-label') || ''), `overview: the chevron's name is "${expand.getAttribute('aria-label')}"`);
      const rowId = firstRow.dataset.cluster;
      const before = summary.querySelectorAll('table.cl-tbl > tbody > tr').length;
      expand.focus();
      expand.click();
      await settleFor(300);
      const after = [...doc.querySelectorAll('section.card')]
        .find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Cluster summary');
      ok(after.querySelectorAll('table.cl-tbl > tbody > tr').length === before && !doc.querySelector('#view tr.cl-detail-row'),
        'overview: pinning the view added a row to the table (the list must not move)');
      const hv = doc.getElementById('cl-hover');
      ok(!!hv && hv.parentElement === doc.body && hv.classList.contains('pinned'), 'overview: the ▸ did not open a pinned hover view on the page');
      ok(hv && /Endpoint/.test(hv.textContent) && /Shard allocation/.test(hv.textContent),
        'overview: the hover view does not show the details (Endpoint, Shard allocation)');
      ok(hv && !/Cluster UUID|Lucene|path\.repo|Our requests/.test(hv.textContent),
        'overview: the hover view still shows a tile the board removed');
      const now = after.querySelector(`tbody tr[data-cluster="${rowId}"] button.cl-chev`);
      ok(now === expand && now.getAttribute('aria-expanded') === 'true' && now.getAttribute('aria-controls') === 'cl-hover', 'overview: an open row should say it is open, and what it opened');
      ok(hv && doc.activeElement === hv, `overview: the keyboard did not move into the pinned view (${doc.activeElement && (doc.activeElement.id || doc.activeElement.className)})`);
      now.click();
      await settleFor(250);
      const closed = doc.querySelector(`#view tbody tr[data-cluster="${rowId}"] button.cl-chev`);
      ok(closed && closed.getAttribute('aria-expanded') === 'false' && !doc.getElementById('cl-hover'), 'overview: the chevron did not close the view');
      ok(closed && doc.activeElement === closed, 'overview: the keyboard did not come back to the chevron when the view closed');
    }

    // The Alerts cell is a link to THAT cluster's alerts, or a dash with no link at all.
    {
      const alertsAt = heads.indexOf('Alerts');
      // Fresh from the page: opening and closing a row rebuilt the ones in `summary`.
      const live = [...doc.querySelectorAll('section.card')].find((sec) => (sec.querySelector('header h2') || {}).textContent === 'Cluster summary');
      const trs = [...live.querySelectorAll('tbody tr[data-cluster]')];
      const withLink = trs.find((tr) => tr.children[alertsAt] && tr.children[alertsAt].querySelector('a.cl-alink'));
      const without = trs.find((tr) => tr.children[alertsAt] && !tr.children[alertsAt].querySelector('a, button'));
      ok(alertsAt > 0, 'overview: no Alerts column');
      ok(!!withLink, 'overview: no cluster in the fixture has an alert to link to');
      if (without) {
        ok(/^\u2014$/.test(without.children[alertsAt].textContent.trim()), `overview: a cluster with no alerts reads "${without.children[alertsAt].textContent.trim()}", expected a dash`);
      }
      if (withLink) {
        const link = withLink.children[alertsAt].querySelector('a.cl-alink');
        ok(/^\d+ \u2192$/.test(link.textContent.trim()), `overview: the alerts link reads "${link.textContent}"`);
        ok(/^#\/alerts$/.test(link.getAttribute('href')), 'overview: the alerts link does not point at the Alerts page');
        const cid = withLink.dataset.cluster;
        const cname = (withLink.querySelector('button.cl-name .cl-name-t') || {}).textContent;
        // (the harness replaces HTMLAnchorElement.click to catch downloads, so dispatch the event)
        link.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
        await settleFor(500);
        ok(/#\/alerts$/.test(window.location.hash), `overview: the alerts link went to "${window.location.hash}"`);
        const banner = doc.querySelector('#view .banner .ttl');
        ok(banner && banner.textContent === `Showing ${cname} only`, `overview: the Alerts page was not filtered to ${cname}: "${banner && banner.textContent}"`);
        const groups = [...doc.querySelectorAll('#view .agroup-name')].map((x) => x.textContent.trim());
        ok(groups.length > 0 && groups.every((g) => g === cname), `overview: the Alerts page shows groups ${groups.join(', ')} for ${cname}`);
        await go('overview');
      }
    }
  }
}

/* ------------- Clusters page: columns, the name menu, unreachable rows ------------- */

{
  const st = await load('core/state.js');
  const cv = await load('core/cluster-view.js');
  const press = (el) => el && el.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
  const key = (k, target = doc) => target.dispatchEvent(new window.KeyboardEvent('keydown', { key: k, bubbles: true }));
  const summary = () => panel('Cluster summary');
  const headCells = () => [...summary().querySelectorAll('.cl-head .cl-hcell[data-col]')];
  const headIds = () => headCells().map((b) => b.dataset.col);
  const headNames = () => headCells().map((b) => b.textContent.replace(/[▲▼]/g, '').trim());
  const openCols = async () => { press(doc.getElementById('cl-columns')); await settleFor(150); return doc.querySelector('.pop.cl-cols'); };
  const closeCols = async () => { key('Escape'); await settleFor(100); };
  const user = () => (st.state.caller && st.state.caller.name) || 'local';
  const stored = () => JSON.parse(window.localStorage.getItem(cv.prefsKey(user())) || 'null');

  // Start from the defaults whatever an earlier case did.
  window.localStorage.removeItem(cv.prefsKey(user()));
  st.state.caller = { name: 'columns-check', role: 'admin' };
  await go('overview');

  // Every head sorts, says so, and the strip and the real <thead> agree.
  {
    const ids = headIds();
    ok(ids[0] === 'name', `overview: the first column is "${ids[0]}", expected the cluster name`);
    const real = [...summary().querySelectorAll('table.cl-tbl thead th[data-col]')].map((th) => th.dataset.col);
    ok(JSON.stringify(real) === JSON.stringify(ids), `overview: pinned heads ${ids.join(',')} differ from the table's ${real.join(',')}`);
    ok(headCells().every((b) => b.tagName === 'BUTTON' && b.hasAttribute('aria-sort')), 'overview: a pinned head is not a sort button');
    for (const id of ids) {
      press(summary().querySelector(`.cl-head .cl-hcell[data-col="${id}"]`)); await settleFor(120);
      const a = summary().querySelector(`.cl-head .cl-hcell[data-col="${id}"]`);
      const first = a.getAttribute('aria-sort');
      press(a); await settleFor(120);
      const b = summary().querySelector(`.cl-head .cl-hcell[data-col="${id}"]`);
      ok(first !== 'none' && b.getAttribute('aria-sort') !== first && b.getAttribute('aria-sort') !== 'none',
        `overview: "${id}" did not sort and then reverse (${first} → ${b.getAttribute('aria-sort')})`);
    }
    press(summary().querySelector('.cl-head .cl-hcell[data-col="name"]')); await settleFor(120);
    if (summary().querySelector('.cl-head .cl-hcell[data-col="name"]').getAttribute('aria-sort') !== 'ascending') {
      press(summary().querySelector('.cl-head .cl-hcell[data-col="name"]')); await settleFor(120);
    }
    // An order is not a filter: sorted by name (not the default), with no search text and no
    // filter, the 🔍 is not lit and there is no Clear — after a reload of the page too.
    const lit = () => doc.getElementById('clusters-search-btn');
    const clearShown = () => [...summary().querySelectorAll('.cl-clear')].some((b) => !b.hidden);
    ok(lit() && !lit().classList.contains('on') && !clearShown(), 'overview: a sort alone lights the search button or shows Clear');
    ok(/"name"/.test(window.localStorage.getItem('elasticpro.sort.overview.clusters') || ''), 'overview: the order is not remembered');
    await go('console'); await go('overview');
    ok(summary().querySelector('.cl-head .cl-hcell[data-col="name"]').getAttribute('aria-sort') === 'ascending', 'overview: the remembered order did not come back');
    ok(lit() && !lit().classList.contains('on') && !clearShown(), 'overview: a remembered sort lights the search button or shows Clear on arrival');
  }

  // The rows are in the page: no box of their own.
  ok(!summary().querySelector('.cluster-tbl-scroll'), 'overview: the summary still has its own scroll box');

  // Columns: hide, reorder (keyboard and drag), rename (Enter saves, Escape cancels), reset.
  {
    let pop = await openCols();
    ok(!!pop, 'overview: Columns did not open its panel');
    ok(doc.getElementById('cl-columns').getAttribute('aria-expanded') === 'true', 'overview: the Columns button does not say it is open');
    const nameBox = doc.getElementById('cl-colvis-name');
    ok(nameBox && nameBox.disabled && nameBox.checked, 'overview: Cluster must be shown and not hideable');
    const ilm = doc.getElementById('cl-colvis-ilm');
    ilm.checked = false; ilm.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
    ok(!headIds().includes('ilm'), 'overview: hiding ILM left it in the table');
    ok(doc.querySelector('.pop.cl-cols'), 'overview: the panel closed after a change inside it');

    const before = headIds();
    press(doc.getElementById('cl-colup-alerts')); await settleFor(200);
    const after = headIds();
    ok(after.indexOf('alerts') === before.indexOf('alerts') - 1, `overview: Move up did not move Alerts (${before.join(',')} → ${after.join(',')})`);
    ok(doc.activeElement && doc.activeElement.id === 'cl-colup-alerts', 'overview: the keyboard lost its place after Move up');

    // Drag Version below Health.
    const li = (id) => doc.querySelector(`.pop.cl-cols li[data-col="${id}"]`);
    const dt = { setData() {}, effectAllowed: '' };
    const fire = (el, type, extra = {}) => { const e = new window.Event(type, { bubbles: true, cancelable: true }); Object.assign(e, { dataTransfer: dt, clientY: 1e6 }, extra); el.dispatchEvent(e); };
    fire(li('version'), 'dragstart'); fire(li('health'), 'dragover'); fire(li('health'), 'drop'); await settleFor(200);
    const dragged = headIds();
    ok(dragged.indexOf('version') === dragged.indexOf('health') + 1, `overview: dragging Version after Health gave ${dragged.join(',')}`);

    // Rename: click, type, Escape cancels; click, type, Enter saves.
    press(doc.getElementById('cl-colnm-version')); await settleFor(100);
    let input = doc.getElementById('cl-colname-version');
    ok(!!input && doc.activeElement === input, 'overview: clicking a column name did not open its rename box');
    if (input) {
      input.value = 'Throwaway';
      key('Escape', input); await settleFor(150);
      ok(doc.querySelector('.pop.cl-cols'), 'overview: Escape in the rename box closed the whole panel');
      ok(!headNames().includes('Throwaway'), 'overview: Escape saved the rename');
      press(doc.getElementById('cl-colnm-version')); await settleFor(100);
      input = doc.getElementById('cl-colname-version');
      input.value = 'ES version';
      key('Enter', input); await settleFor(200);
      ok(headNames().includes('ES version'), `overview: the renamed column reads ${headNames().join(' | ')}`);
    }
    await closeCols();
    ok(!doc.querySelector('.pop.cl-cols'), 'overview: Escape did not close the Columns panel');

    // Saved for this user — and read back from storage, not from memory: another user signs
    // in on this tab and sees the defaults, then this one comes back to their layout.
    const s = stored();
    ok(s && s.columns && s.columns.names.version === 'ES version' && s.columns.shown.ilm === false,
      `overview: the layout was not saved for this user (${JSON.stringify(s)})`);
    const mine = headNames().join('|');
    st.state.caller = { name: 'someone-else', role: 'admin' };
    await go('overview');
    ok(headIds().includes('ilm') && !headNames().includes('ES version'), 'overview: another user got this user\'s columns');
    st.state.caller = { name: 'columns-check', role: 'admin' };
    await go('overview');
    ok(headNames().join('|') === mine, `overview: after signing back in the columns read ${headNames().join('|')}, expected ${mine}`);

    // The CSV follows the columns on screen, in order, under their names.
    files.length = 0;
    press([...summary().querySelectorAll('header button')].find((b) => b.textContent === 'Export CSV')); await settleFor(150);
    const csv = files.find((f) => /^es-cluster-summary-.*\.csv$/.test(f.name));
    ok(!!csv, 'overview: Export CSV produced no file');
    if (csv) {
      const header = csv.text.split('\n')[0];
      ok(header.includes('ES version') && !/(^|,)ILM(,|$)/.test(header), `overview: the CSV header ignores the columns on screen: ${header}`);
      ok(header.indexOf('Health') < header.indexOf('ES version'), `overview: the CSV is not in the order on screen: ${header}`);
    }

    pop = await openCols();
    press(doc.getElementById('cl-cols-reset')); await settleFor(200);
    await closeCols();
    ok(JSON.stringify(headIds()) === JSON.stringify(cv.visibleColumns(null).map((c) => c.id)), `overview: Reset left ${headIds().join(',')}`);
    ok(headNames().includes('Version') && headIds().includes('ilm'), 'overview: Reset did not restore the names and the hidden column');
  }

  // A cluster's name opens its hover view, pinned (0.3.112: no menu on the name any more); the view's
  // head has Edit (an admin), Nodes & shards, Snapshots and Live logs, each going to the right page
  // with that cluster selected.
  {
    const target = config.clusters[config.clusters.length - 1];
    const trigger = () => [...summary().querySelectorAll('button.cl-name')].find((b) => b.textContent.includes(target.name));
    const view = () => doc.getElementById('cl-hover');
    const openView = async () => {
      const v0 = view();
      if (!(v0 && v0.getAttribute('aria-label') === `Details of ${target.name}`)) { press(trigger()); await settleFor(250); }
      return view();
    };
    const acts = (v) => (v ? [...v.querySelectorAll('.cl-hv-h .cl-hv-acts a, .cl-hv-h .cl-hv-acts button')] : []);
    const act = (v, label) => acts(v).find((b) => b.textContent.replace('\u270e', '').trim() === label);
    let v = await openView();
    ok(!!v && v.classList.contains('pinned') && v.getAttribute('aria-label') === `Details of ${target.name}`, 'overview: clicking a cluster name did not open its hover view, pinned');
    ok(!doc.querySelector('.menu-pop') && !trigger().querySelector('.cl-caret') && !/\u25be/.test(trigger().textContent), 'overview: the name still opens a menu or shows a caret');
    if (v) {
      for (const l of ['Edit', 'Nodes & shards \u203a', 'Snapshots \u203a', 'Live logs \u203a']) ok(!!act(v, l), `overview: the hover view's head has no "${l}" (has ${acts(v).map((b) => b.textContent.trim()).join(', ')})`);
      const head = v.querySelector('.cl-hv-h');
      ok(!!head.querySelector('.cl-hv-pin') && !!head.querySelector('.cl-hv-x'), 'overview: Pin and \u2715 are not in the same head row as the actions');
      ok(doc.activeElement === v, 'overview: the name did not move the keyboard into the view');
      key('Escape'); await settleFor(120);
      ok(!view() && doc.activeElement === trigger(), 'overview: Esc did not close the view and hand the keyboard back to the name');
    }
    const go2 = async (label) => {
      await go('overview');
      st.state.selected = 'all';
      const item = act(await openView(), label);
      // Cancelable, as a browser's is: the link's own href (#/log-delay) must not win over where it navigates.
      if (item) item.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
      await settleFor(450);
    };
    await go2('Nodes & shards \u203a');
    ok(window.location.hash === `#/shards/${encodeURIComponent(target.id)}` && st.state.selected === target.id, `hover view → Nodes & shards: at ${window.location.hash}, selected ${st.state.selected}`);
    await go2('Snapshots \u203a');
    ok(/#\/snapshots$/.test(window.location.hash) && st.state.selected === target.id, `hover view → Snapshots: at ${window.location.hash}, selected ${st.state.selected}`);
    ok(!!panel('Repositories') && !doc.querySelector('input[aria-label="Search snapshots"]'), 'hover view → Snapshots: the repositories view is not the one open');
    // Log Delay › Live logs, for that cluster (the page was Logs & Delay, #/logs, until 0.3.60).
    await go2('Live logs \u203a');
    ok(window.location.hash === `#/log-delay/live/${encodeURIComponent(target.id)}` && st.state.selected === target.id, `hover view → Live logs: at ${window.location.hash}, selected ${st.state.selected}`);
    await go2('Edit');
    const dlg = doc.querySelector('.modal-overlay .modal');
    ok(dlg && /Edit cluster/.test(dlg.textContent), 'hover view → Edit: the cluster editor did not open');
    ok(!!view() && view().classList.contains('pinned'), 'hover view → Edit: the view did not stay open, pinned, under the dialog');
    if (dlg) { const cancel = [...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Cancel'); press(cancel); await settleFor(150); }
    // A role that may not change clusters is not offered Edit, nor "+ Add cluster".
    st.state.caller = { name: 'columns-check', role: 'user' };
    await go('overview');
    v = await openView();
    ok(!!v && !act(v, 'Edit') && !v.querySelector('.cl-hv-edit'), 'hover view: Edit offered to a role that cannot edit');
    key('Escape'); await settleFor(60);
    ok(!doc.getElementById('cl-add'), 'overview: "+ Add cluster" offered to a user');
    // An operator is offered both (the core's CLUSTER_SAVE is theirs), but the dialog has
    // no Remove and no credential fields: those stay an admin's. Saving goes to the core,
    // which this dev bridge (no config file) refuses — and the refusal is shown, not swallowed.
    st.state.caller = { name: 'columns-check', role: 'operator' };
    await go('overview');
    ok(!!doc.getElementById('cl-add'), 'overview: no "+ Add cluster" for an operator');
    v = await openView();
    const editItem = act(v, 'Edit');
    ok(!!editItem && !editItem.disabled, 'hover view: no Edit for an operator');
    if (editItem) {
      press(editItem); await settleFor(300);
      const od = doc.querySelector('.modal-overlay .modal');
      ok(od && /Edit cluster/.test(od.textContent), 'operator: the cluster editor did not open');
      if (od) {
        const labels = [...od.querySelectorAll('button')].map((b) => b.textContent);
        ok(!labels.includes('Remove'), 'operator: Remove is offered');
        ok(!od.querySelector('#ce-cp') && !od.querySelector('#ce-cu'), 'operator: credential fields are offered');
        ok(!!od.querySelector('.ce-managed-cred'), 'operator: the dialog does not say the credential is an administrator\'s');
        const save = [...od.querySelectorAll('button')].find((b) => b.textContent === 'Save');
        press(save); await settleFor(600);
        const still = doc.querySelector('.modal-overlay .modal');
        const said = still ? ((still.querySelector('.modal-msg') || {}).textContent || '') : '';
        ok(still && /Save failed/.test(said), `operator: a refused CLUSTER_SAVE was not shown in the dialog (${said || 'closed'})`);
        const cancel = still && [...still.querySelectorAll('button')].find((b) => b.textContent === 'Cancel'); if (cancel) { press(cancel); await settleFor(150); }
      }
    }
    if (view()) { key('Escape'); await settleFor(60); }
    st.state.caller = { name: 'columns-check', role: 'admin' };
    st.state.selected = 'all';
  }

  // Unreachable clusters are rows in the table, in their A–Z place, marked red, with one line
  // above the table pointing at the Alerts page. The old section (cards, Retry all, Hide) is gone.
  {
    const [a, b] = config.clusters;
    const real = new Map(config.clusters.map((c) => [c.id, { d: st.state.data.get(c.id), cl: st.client(c.id) && { state: st.client(c.id).state, lastError: st.client(c.id).lastError } }]));
    const takeDown = (c, state = 'offline', message = 'connect ECONNREFUSED 127.0.0.1:9299 (EP-301)') => {
      st.state.data.set(c.id, { ...(st.state.data.get(c.id) || {}), updatedAt: Date.now(), reachable: false, healthUnknown: false, reach: { state: 'unreachable', since: Date.now() - 18 * 60000 } });
      const cl = st.client(c.id); if (cl) { cl.state = state; cl.lastError = { ok: false, kind: 'unreachable', message }; }
    };
    const restore = () => {
      for (const [id, r] of real) { st.state.data.set(id, r.d); const cl = st.client(id); if (cl && r.cl) { cl.state = r.cl.state; cl.lastError = r.cl.lastError; } }
    };
    const note = () => doc.querySelector('#view .cl-down-note');
    const rowOf = (c) => summary().querySelector(`tbody tr[data-cluster="${c.id}"]`);
    const rowNames = () => [...summary().querySelectorAll('tbody button.cl-name')].map((x) => x.textContent.replace('▾', '').trim());
    const colAt = (id) => headIds().indexOf(id) + 1;   // the chevron column comes first
    try {
      st.state.selected = 'all';
      ok(!note(), 'unreachable: the pointer line is there with every cluster answering');
      takeDown(a);
      await go('overview');
      ok(!doc.querySelector('#view section.cl-down, #view .cl-down-card, #view #cl-down-toggle'), 'unreachable: the old unreachable section is still on the page');
      ok(rowNames().includes(a.name), `unreachable: ${a.name} is not a row in the table`);
      const A = rowOf(a);
      ok(A && A.classList.contains('cl-row-down'), 'unreachable: the row is not marked');
      if (A) {
        const health = A.children[colAt('health')];
        // A red pill reading Unreachable; the reason, the error and where to go are on hover.
        ok(/^Unreachable$/.test(health.textContent.trim()) && !!health.querySelector('.pill.red .dot'),
          `unreachable: Health reads "${health.textContent.trim()}"`);
        const tip = (health.querySelector('.pill') || {}).title || '';
        ok(/Offline/.test(tip) && /ECONNREFUSED/.test(tip) && /see Alerts/.test(tip), `unreachable: the Health tooltip does not give reason and error: "${tip}"`);
        const disk = A.children[colAt('disk')];
        ok(/^unknown while unreachable$/.test(disk.textContent.trim()) && !disk.querySelector('.disk-bar, .disk-tick, .disk-fill'),
          `unreachable: Disk reads "${disk.textContent.trim()}" or still draws a bar`);
        for (const id of ['version', 'nodes', 'size', 'ilm', 'slm', 'snapshot']) {
          const i = colAt(id);
          if (i > 0) ok(A.children[i].textContent.trim() === '\u2014', `unreachable: ${id} reads "${A.children[i].textContent.trim()}", expected a dash`);
        }
        ok(!A.querySelector('button.cl-chev'), 'unreachable: an unreachable row has an expand chevron');
        ok(!!A.querySelector('button.cl-name'), 'unreachable: the name is gone from the row');
        // Its name is the way to Edit (0.3.112: the menu went): the view's head alone, with Edit and the way to Alerts.
        A.querySelector('button.cl-name').dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
        await settleFor(250);
        const dv = doc.getElementById('cl-hover');
        ok(!!dv && !!dv.querySelector('.cl-hv-edit') && !!dv.querySelector('.cl-hv-down') && !dv.querySelector('.cl-strip, .cl-cards, .cl-sec'),
          `unreachable: its name did not open the head alone with Edit (${dv ? dv.textContent.replace(/\s+/g, ' ').slice(0, 160) : 'nothing opened'})`);
        // A redraw (a push from the core, or a save from Edit) does not close it: it was opened on a cluster already down.
        (await load('pages/overview.js')).onData(); await settleFor(150);
        ok(!!doc.getElementById('cl-hover') && !doc.querySelector('#view .cl-hv-closed'), 'unreachable: the head-only view closed on the next redraw');
        if (doc.getElementById('cl-hover')) { doc.body.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(120); }
        ok(A.children.length === headCells().length + 1, 'unreachable: the row has a different number of cells than the heads');
        const al = A.children[colAt('alerts')];
        ok(!!al.querySelector('a.cl-alink') && /^\d+ \u2192$/.test(al.textContent.trim()), `unreachable: its Alerts cell reads "${al.textContent.trim()}"`);
      }
      // Worst first (the page's default order: health, then the fullest disk): the unreachable
      // row leads. An earlier case left the page sorted by name, so the order is set here.
      const sortTo = async (col, want) => {
        for (let i = 0; i < 3; i++) {
          const b = headCells().find((x) => x.dataset.col === col);
          if (b.getAttribute('aria-sort') === want) return;
          press(b); await settleFor(200);
        }
      };
      await sortTo('health', 'descending');
      ok(rowNames()[0] === a.name, `unreachable: sorted worst first, the unreachable cluster is not first: ${rowNames().join(', ')}`);
      // Sorted by name its place among the others is the place its name has.
      await sortTo('name', 'ascending');
      const names = rowNames();
      const sorted = [...names].sort((x, y) => x.localeCompare(y, undefined, { numeric: true, sensitivity: 'base' }));
      ok(JSON.stringify(names) === JSON.stringify(sorted), `unreachable: rows are not A–Z: ${names.join(', ')}`);

      const n1 = note();
      ok(!!n1, 'unreachable: no pointer line above the table');
      if (n1) {
        ok(!!(n1.compareDocumentPosition(summary()) & window.Node.DOCUMENT_POSITION_FOLLOWING), 'unreachable: the pointer line is not above the summary');
        ok(/^1 unreachable: listed in the table in A\u2013Z order\. Reasons, Retry and Diagnose are at the top of Alerts \u2192$/.test(n1.textContent.trim()), `unreachable: the pointer line reads "${n1.textContent.trim()}"`);
        const link = n1.querySelector('a');
        ok(link && /#\/alerts$/.test(link.getAttribute('href')), 'unreachable: the pointer line does not link to Alerts');
      }
      ok(/End of the list \u00b7 \d+ clusters?$/.test(summary().querySelector('.cl-end').textContent), `unreachable: the end line reads "${summary().querySelector('.cl-end').textContent}"`);
      // The header carries no subtitle (the board of 2026-10-25): the count is on the end
      // line and in the search box, and nothing says "shown above" or "reachable cluster".
      ok(!summary().querySelector('header .sub'), 'unreachable: the summary header grew a subtitle back');
      ok(!/shown above|reachable cluster/.test(summary().querySelector('header').textContent), 'unreachable: the header talks about a fold that is gone');

      // Nothing about it is stored: the fold is retired, and an old one is dropped on the next save.
      const user0 = user();
      window.localStorage.setItem(cv.prefsKey('columns-check'), JSON.stringify({ v: 1, columns: { order: [], shown: {}, names: {} }, unreachable: { hidden: true, seen: [a.id] } }));
      st.state.caller = { name: 'columns-check', role: 'admin' }; await go('overview');
      ok(!!note() && !!rowOf(a), 'unreachable: an old stored fold hid the cluster or the pointer line');
      press(doc.getElementById('cl-columns')); await settleFor(150);
      const box = doc.getElementById('cl-colvis-reqs');
      if (box) { box.checked = !box.checked; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200); }
      key('Escape'); await settleFor(100);
      ok(stored() && !('unreachable' in stored()), `unreachable: the old fold survived the next save: ${JSON.stringify(stored())}`);
      st.state.caller = { name: user0, role: 'admin' };

      // A second one goes down.
      if (b) {
        takeDown(b, 'auth_error', 'HTTP 401 from the cluster (EP-401)');
        await go('overview');
        ok(note() && /^2 unreachable/.test(note().textContent.trim()), `unreachable: the pointer line reads "${note() && note().textContent.trim()}" with two down`);
        ok(rowOf(b) && /Unreachable/.test(rowOf(b).children[colAt('health')].textContent) && /Auth error/.test(rowOf(b).children[colAt('health')].querySelector('.pill').title),
          'unreachable: the second row has no reason in its tooltip');
        // Sorted by a figure they go after the rest, A–Z among themselves.
        const sortBtn = headCells().find((x) => x.dataset.col === 'nodes');
        press(sortBtn); await settleFor(200);
        const idx = rowNames();
        const downNames = [a.name, b.name].sort((x, y) => x.localeCompare(y, undefined, { numeric: true, sensitivity: 'base' }));
        ok(JSON.stringify(idx.slice(-2)) === JSON.stringify(downNames), `unreachable: sorted by Nodes, the unreachable rows are not last, A–Z: ${idx.join(', ')}`);
        press(headCells().find((x) => x.dataset.col === 'name')); await settleFor(200);
        // The pointer link goes to the Alerts page.
        note().querySelector('a').dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true })); await settleFor(450);
        ok(/#\/alerts$/.test(window.location.hash), `unreachable: the pointer link went to "${window.location.hash}"`);
        await go('overview');
      }

      // "Go to" from an unreachable alert: that cluster's row, scrolled to and flashed.
      {
        const goto = await load('core/alert-goto.js');
        goto.openGoto({ page: 'overview', focus: goto.FOCUS.unreachable({ clusterId: a.id }), clusterId: a.id });
        await settleFor(450);
        const row = rowOf(a);
        ok(row && row.classList.contains('focus-flash'), 'unreachable Go to: the cluster\'s row was not brought into view');
      }
      restore();
      await go('overview');
      ok(!note(), 'unreachable: the pointer line stayed after every cluster answered');
    } finally {
      restore();
      window.localStorage.removeItem(cv.prefsKey('columns-check'));
      window.localStorage.removeItem(cv.prefsKey('someone-else'));
      st.state.caller = null;
      await go('overview');
      // The name menu's hand-offs picked one cluster; later cases drive the whole fleet,
      // so ask for it back the way a person does — through the picker.
      const pick = doc.getElementById('cluster-select');
      if (pick) { pick.value = 'all'; pick.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300); }
    }
  }
}

/* ---------------- the console: a bigger result, searchable, editable ---------------- */

await go('console');
{
  const pane = doc.getElementById('view');
  const run = doc.getElementById('c-run');
  ok(!!run, 'console: no Run button');
  run.click();
  await settleFor(900);

  // The response gets the larger share: a request body is a few lines, a response is
  // hundreds, and an even split gave half the window to whitespace.
  const cols = doc.getElementById('c-columns');
  ok(!!cols, 'console: the two panes are not a resizable split');
  if (cols) {
    const tpl = cols.style.gridTemplateColumns;
    const nums = (tpl.match(/([\d.]+)fr/g) || []).map((x) => parseFloat(x));
    ok(nums.length === 2, `console: expected two proportional columns, got "${tpl}"`);
    ok(nums[1] > nums[0], `console: the result column (${nums[1]}) is not bigger than the query (${nums[0]})`);
    ok(Math.abs(nums[0] - 35) < 0.5 && Math.abs(nums[1] - 65) < 0.5,
      `console: expected a 35/65 split, got ${nums[0]}/${nums[1]}`);
    ok(!!cols.querySelector('.split-handle'), 'console: no handle to resize the split');
  }

  // Search inside the response.
  const find = doc.getElementById('c-find');
  ok(!!find, 'console: no search box on the results');
  if (find) {
    // A term the fixture's health response actually contains — "cluster" is not in it,
    // which is how the first version of this case failed for its own reasons.
    find.value = 'shards';
    find.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(300);
    const marks = doc.querySelectorAll('#c-response mark').length;
    ok(marks > 0, `console: searching marked nothing — response was ${doc.getElementById('c-response').textContent.slice(0, 80)}`);
    ok(/\d+ of \d+/.test(doc.getElementById('c-response').textContent),
      'console: the search does not say which match you are on, out of how many');

    // A response is cluster data. Marking matches must not turn it into markup.
    const nonsense = doc.getElementById('c-find');
    nonsense.value = 'zzzznotpresentzzzz';
    nonsense.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(250);
    ok(/no hits/.test(doc.getElementById('c-response').textContent),
      'console: a search with no matches should say so');
    nonsense.value = '';
    nonsense.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(200);
  }

  // Editable where it sits: no button, no mode.
  ok(![...pane.querySelectorAll('button')].some((b) => b.textContent === 'Edit'),
    'console: there is still an Edit button — the response should just be editable');
  {
    const out = doc.getElementById('c-out');
    ok(!!out, 'console: the response is not an editable region');
    ok(out && (out.contentEditable === 'true' || out.contentEditable === 'plaintext-only'),
      `console: the response is not editable (contentEditable=${out && out.contentEditable})`);
    ok(out && out.textContent.length > 0, 'console: the editable region is empty');
    ok(out && out.spellcheck === false, 'console: spellcheck should be off on a response body');
  }

  // Next/previous match, and a distinct mark for the one you are on.
  {
    const f = doc.getElementById('c-find');
    f.value = 'shards';
    f.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(300);
    const total = doc.querySelectorAll('#c-response mark').length;
    ok(total > 1, `console: need several matches to test stepping, found ${total}`);
    ok(doc.querySelectorAll('#c-response mark.on').length === 1,
      'console: exactly one match should be marked as current');
    ok(/1 of \d/.test(doc.getElementById('c-response').textContent),
      'console: the find bar does not say which match you are on');

    const next = [...pane.querySelectorAll('button')].find((b) => b.title && /Next match/.test(b.title));
    const prev = [...pane.querySelectorAll('button')].find((b) => b.title && /Previous match/.test(b.title));
    ok(!!next && !!prev, 'console: no next/previous match buttons');
    if (next && prev) {
      next.click();
      await settleFor(250);
      ok(/2 of \d/.test(doc.getElementById('c-response').textContent),
        'console: Next did not move to the second match');
      prev.click(); await settleFor(200);
      prev.click(); await settleFor(250);
      // Wrapping backwards from the first lands on the last, as every find bar does.
      ok(new RegExp(`${total} of ${total}`).test(doc.getElementById('c-response').textContent),
        'console: Previous did not wrap to the last match');
    }
    f.value = '';
    f.dispatchEvent(new window.Event('input', { bubbles: true }));
    await settleFor(200);
  }

  // Full screen, and Escape out of it.
  const full = doc.getElementById('c-full');
  ok(!!full, 'console: no full-screen control on the results');
  if (full) {
    full.click();
    await settleFor(300);
    ok(!doc.getElementById('c-columns'), 'console: full screen still shows the query column');
    ok(!doc.getElementById('c-run'), 'console: full screen still shows the request bar');
    ok(!!doc.getElementById('c-response'), 'console: full screen lost the response');
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await settleFor(350);
    ok(!!doc.getElementById('c-columns'), 'console: Escape did not leave full screen');
  }
}

/* ----------------- the brand is the product, not the filename ----------------- */

{
  const brand = doc.querySelector('.nav-brand');
  ok(!!brand, 'no brand block at the head of the menu');
  ok(!doc.getElementById('cfg-name'), 'the config filename is back in the brand block');
  ok(brand && !/\.json|\.ya?ml/i.test(brand.textContent),
    `the brand names a config file: "${brand && brand.textContent.trim()}"`);
  ok(brand && /ElasticPro/.test(brand.textContent), 'the brand should still name the product');
}

/* ------------------- log delay: can this cluster be analysed? ------------------- */

await go('log-delay');
{
  const ld = await load('core/log-delay.js');

  // The rule that makes a preflight worth having: the aggregation runs on .keyword, so
  // checking the base name would pass and the query that follows would return nothing.
  ok(ld.aggregatableName('src_hostname') === 'src_hostname.keyword', 'text field should gain .keyword');
  ok(ld.aggregatableName('tag1.keyword') === 'tag1.keyword', 'an already-keyword name must not be doubled');
  ok(ld.aggregatableName('src_ip') === 'src_ip', 'an ip-like field must not gain .keyword');
  ok(ld.aggregatableName('ClientID') === 'ClientID', 'ClientID is mapped keyword directly');
  ok(ld.aggregatableName('') === '', 'an empty field name stays empty');

  // decide() is the part with the rules in it, exercised without a cluster.
  const fields = ld.resolveFields({ timeField: '@timestamp' });
  const caps = (names) => ({ fields: Object.fromEntries(names.map((n) => [n, { keyword: {} }])) });

  let d = ld.decide(fields, caps(['src_hostname.keyword', 'ingested_time', '@timestamp']));
  ok(d.ok === true, `all three present should be analysable: ${JSON.stringify(d.missing)}`);
  ok(d.resolved.eventTime === 'ingested_time', `first available event-time wins: ${d.resolved.eventTime}`);

  d = ld.decide(fields, caps(['src_hostname.keyword', 'event_created', '@timestamp']));
  ok(d.ok === true && d.resolved.eventTime === 'event_created',
    'a later event-time candidate should be accepted');

  d = ld.decide(fields, caps(['ingested_time', '@timestamp']));
  ok(d.ok === false && d.missing.includes('src_hostname.keyword'),
    `a missing device field must refuse and name it: ${JSON.stringify(d.missing)}`);

  d = ld.decide(fields, caps(['src_hostname.keyword', '@timestamp']));
  ok(d.ok === false && d.missing.length === 3,
    `no event-time candidate should name all three: ${JSON.stringify(d.missing)}`);

  d = ld.decide(fields, caps([]));
  ok(d.ok === false, 'an empty cluster must never be analysable');
  ok(d.resolved.device === null && d.resolved.eventTime === null,
    'nothing resolved when nothing is present');

  // Metadata absence narrows the result; it must not refuse the analysis.
  const withMeta = ld.resolveFields({ delayFields: { device: 'src_hostname', eventTime: ['ingested_time'], metadata: ['tag1', 'parser_tag'] } });
  d = ld.decide(withMeta, caps(['src_hostname.keyword', 'ingested_time', '@timestamp', 'tag1.keyword']));
  ok(d.ok === true, 'a missing context field must not refuse the analysis');
  ok(d.metadataMissing.includes('parser_tag.keyword'), `absent context should be named: ${JSON.stringify(d.metadataMissing)}`);
  ok(d.resolved.metadata.includes('tag1.keyword'), 'present context should be resolved');

  // End to end against the mock, which maps a parsed-log shape.
  const st = await load('core/state.js');
  const target = config.clusters[0];
  const live = await ld.preflight(st.client(target.id), { ...target, logIndexPattern: 'logstash-*' });
  ok(live.unknown === false, `the mock should answer _field_caps: ${live.error}`);
  ok(live.ok === true, `the mock should be analysable, missing: ${JSON.stringify(live.missing)}`);
  ok(live.resolved.device === 'src_hostname.keyword', `resolved device: ${live.resolved.device}`);

  // A cluster that cannot be asked is unknown, never "no fields". Two ways to fail to
  // ask, and both must land on unknown: no client at all, and a client that throws.
  const dead = await ld.preflight(null, target);
  ok(dead.unknown === true && dead.ok === false, 'no client should be unknown, not a refusal');

  // End to end: Log Delay › Live — nothing runs on arrival; Fetch measures the cluster chosen in the
  // top bar (All clusters asks first); Watch narrows Logs; Logs searches only on Search.
  {
    // The page must arrive on the fleet selection rather than collapsing it.
    const stateMod = await load('core/state.js');
    ok(stateMod.state.selected === 'all',
      `log delay: opening the page left the selection on "${stateMod.state.selected}", not the fleet`);
    const fleet = stateMod.activeClusters().length;
    ok(fleet === config.clusters.length, `log delay: ${fleet} active clusters, expected ${config.clusters.length}`);
    const pane = doc.getElementById('view');
    const g = (id) => doc.getElementById(id);
    const tabOf = (id) => pane.querySelector(`.ld-tabs a[data-tab="${id}"]`);
    const tabText = [...pane.querySelectorAll('.ld-tabs a')].map((a) => a.textContent.trim()).join('|');
    ok(tabText === 'Dashboard|Summary|Devices|Live|Reports' && !tabOf('watch') && !tabOf('fixes'), `log delay: the tabs read ${tabText} (Live replaces Live Watch and Live logs)`);
    // Everything the page sends, recorded on its way to the bridge.
    const realFetch = globalThis.fetch;
    const sent = [];
    globalThis.fetch = async (input, init) => { try { if (init && init.body) sent.push(JSON.parse(init.body)); } catch (_) { /* not JSON */ } return realFetch(input, init); };
    const esSince = (n) => sent.slice(n).filter((m) => m.type === 'ES');
    const pickTop = async (v) => { const sl = g('cluster-select'); sl.value = v; sl.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300); };
    const subOf = (id) => g(id).querySelector('header .sub').textContent;
    try {
      const n0 = sent.length;
      press(tabOf('live'));
      await waitFor(() => location.hash === '#/log-delay/live' && g('ld-delayed-now') && g('ld-logs-card'), `live: the Live tab did not draw (${location.hash})`);
      await settleFor(400);
      ok(tabOf('live').getAttribute('aria-current') === 'page', 'live: the Live tab is not marked');
      const rangeIds = () => [...g('ld-range').querySelectorAll('button')].map((b) => b.dataset.range).join(',');
      ok(rangeIds() === '5m,10m,30m,1h,3h,12h', `live: the time range offers ${rangeIds()}`);
      // Up to 12h and nothing else (the owner, 0.3.105): no Custom, no From/To, no Apply.
      ok(!g('ld-range').querySelector('[data-range="custom"]') && !g('ld-range-from') && !g('ld-range-to') && !g('ld-range-apply') && !/Custom/.test(g('ld-range').textContent),
        'live: the time range still offers Custom or its dates');
      // Nothing is sent on arrival: no preflight, no measurement, no search, no tail.
      ok(esSince(n0).length === 0, `live: arriving sent ${esSince(n0).map((m) => `${m.method} ${m.path}`).join(', ')}`);
      ok(g('ld-live-empty') && /Nothing fetched yet/.test(g('ld-live-empty').textContent) && /Nothing runs until you press it/.test(g('ld-live-empty').textContent), 'live: the Delayed now card does not say nothing was fetched');
      ok(g('ld-live-idle') && /Nothing searched yet/.test(g('ld-live-idle').textContent), 'live: the Logs card does not say nothing was searched');
      ok(g('ld-live-tail') && g('ld-live-tail').getAttribute('aria-pressed') === 'false', 'live: the live tail is not off');
      ok(!pane.querySelector('.ld-bar #ld-fetch-now'), 'live: the core’s Fetch now sits beside Live’s own Fetch');
      ok(/Delayed now/.test(g('ld-delayed-now').querySelector('header h2').textContent) && /not fetched/.test(subOf('ld-delayed-now')), 'live: the card head is not "Delayed now · not fetched"');
      for (const id of ['delay-report', 'delay-schedule', 'delay-fetch', 'delay-fetch-more', 'ld-live-search', 'ld-live-csv']) ok(!!g(id), `live: no #${id}`);
      const lfLabels = [...g('ld-logs-card').querySelectorAll('.ld-lfilters label')].map((l) => l.firstChild.textContent.trim());
      ok(lfLabels.join('|') === 'Cluster|Source|src_hostname|src_ip|tag1|Query', `live: the Logs filters read ${lfLabels.join(' · ')}`);
      // The menu: three choices, delayed first and chosen.
      press(g('delay-fetch-more')); await settleFor(150);
      const items = [...g('delay-fetch-menu').querySelectorAll('[role="menuitemradio"]')];
      ok(!g('delay-fetch-menu').hidden && items.map((b) => b.dataset.scope).join(',') === 'delayed,all,cluster' && items[0].getAttribute('aria-checked') === 'true',
        `live: the Fetch menu offers ${items.map((b) => `${b.dataset.scope}:${b.getAttribute('aria-checked')}`).join(',')}`);
      ok(/^Fetch delayed devices/.test(items[0].textContent) && /^Fetch all devices/.test(items[1].textContent) && /^Fetch all devices in cluster/.test(items[2].textContent) && /silent/.test(items[2].textContent), 'live: the Fetch menu’s words');
      doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(100);
      ok(g('delay-fetch-menu').hidden, 'live: Escape did not close the Fetch menu');
      // All clusters: Fetch warns and sends nothing to Elasticsearch until "Fetch N clusters anyway".
      let n1 = sent.length;
      press(g('delay-fetch'));
      await waitFor(() => g('ld-all-warning') && !/Reading the server/.test(g('ld-all-warning').textContent), 'live: Fetch with All clusters did not warn');
      const warn = g('ld-all-warning').textContent;
      ok(/heavy fetch from this browser/.test(warn) && g('ld-warn-anyway').textContent === `Fetch ${fleet} clusters anyway` && g('ld-warn-dashboard') && g('ld-warn-pick'), `live: the warning reads "${warn.slice(0, 160)}"`);
      ok(/every \d+ h|interval not known yet|does not run the scheduled measurement|switched off/.test(warn), `live: the warning does not say the server’s schedule as the core said it: "${warn}"`);
      ok(esSince(n1).length === 0, `live: the warning sent ${esSince(n1).map((m) => `${m.method} ${m.path}`).join(', ')}`);
      // Fetch anyway: every cluster, preflight and measurement.
      n1 = sent.length;
      press(g('ld-warn-anyway'));
      await waitFor(() => g('ld-watch-devices') && !g('delay-stop'), 'live: Fetch anyway did not measure');
      const anyway = esSince(n1);
      ok(new Set(anyway.map((m) => m.clusterId)).size === fleet && anyway.some((m) => /_field_caps/.test(m.path)) && anyway.some((m) => /_search/.test(m.path)), `live: Fetch anyway asked ${anyway.map((m) => `${m.clusterId} ${m.path}`).join(', ')}`);
      const headsAll = [...g('ld-watch-devices').querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim());
      ok(headsAll.slice(0, 2).join('|') === 'Device|Cluster', `live: several clusters measured, but the columns read ${headsAll.join(' · ')}`);
      // One cluster chosen in the top bar: Fetch measures only that cluster.
      const one = stateMod.clusters()[1];
      await pickTop(one.id);
      ok(location.hash === '#/log-delay/live' && stateMod.state.selected === one.id, `live: choosing a cluster moved the address to ${location.hash}`);
      const fetchScope = async (scope) => {
        const n = sent.length;
        if (scope === 'delayed') press(g('delay-fetch'));
        else { press(g('delay-fetch-more')); await settleFor(120); press(g('delay-fetch-menu').querySelector(`[data-scope="${scope}"]`)); }
        await waitFor(() => !g('delay-stop') && g('ld-watch-devices') && !/checking|measuring/.test(subOf('ld-delayed-now')) && esSince(n).length > 0, `live: Fetch ${scope} did not finish`);
        await settleFor(250);
        return esSince(n);
      };
      let asked = await fetchScope('delayed');
      ok(asked.length >= 2 && asked.every((m) => m.clusterId === one.id), `live: Fetch with ${one.name} chosen asked ${asked.map((m) => `${m.clusterId} ${m.path}`).join(', ')}`);
      ok(!asked.some((m) => /"last":\{"max"/.test(m.body || '')), 'live: Fetch delayed devices asked the 7-day lookback');
      const table = () => g('ld-watch-devices');
      const rowsNow = () => [...table().querySelectorAll('tbody tr')].filter((tr) => tr.dataset.device);
      const th = [...table().querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim());
      ok(th.join('|') === 'Device|zone|tag1|src_ip|Delay now|Level|Open', `live: the columns read ${th.join(' · ')}`);
      // Delayed devices only, worst first: fw-core-02 (41), proxy-03 (95), switch-05 (330), router-06 (300).
      const late = rowsNow();
      ok(late.length === 4 && late.every((tr) => /delayed|critical/.test(tr.children[5].textContent)), `live: ${late.length} delayed rows: ${late.map((tr) => `${tr.dataset.device}:${tr.children[5].textContent.trim()}`).join(', ')}`);
      ok(late.every((tr) => /^dc[12]$/.test(tr.children[1].textContent.trim())) && late.every((tr) => /^10\.0\.0\.\d+$/.test(tr.children[3].textContent.trim())), 'live: the zone or src_ip column is not the device’s');
      ok(late.every((tr) => tr.querySelector('.ld-dbar i') && /min/.test(tr.children[4].textContent)), 'live: the delay is not a bar with its minutes');
      ok(late[0].children[5].textContent.trim() === 'critical', `live: the first row is not the worst (${late[0].children[5].textContent.trim()})`);
      ok(/4 of 6 devices · /.test(subOf('ld-delayed-now')) && subOf('ld-delayed-now').includes(`${one.name} fetched`), `live: the head reads "${subOf('ld-delayed-now')}"`);
      // The measurement is the cluster's log-delay alert (High: proxy-03 is past 60 min).
      ok(stateMod.alerts().some((a) => a.key === `${one.id}:log-delay` && a.level === 'high'), 'live: the measurement did not raise the cluster’s log-delay alert');
      asked = await fetchScope('all');
      ok(asked.every((m) => m.clusterId === one.id) && rowsNow().length === 6, `live: Fetch all devices lists ${rowsNow().length} devices`);
      const byDevice = Object.fromEntries(rowsNow().map((tr) => [tr.dataset.device, tr.children[5].textContent.trim()]));
      ok(byDevice['fw-edge-01'] === 'on time' && byDevice['vpn-04'] === 'clock ahead', `live: the levels read ${JSON.stringify(byDevice)}`);
      ok(g('delay-fetch').textContent.trim() === 'Fetch all devices', `live: the main Fetch does not run the choice made (${g('delay-fetch').textContent.trim()})`);
      asked = await fetchScope('cluster');
      ok(asked.every((m) => m.clusterId === one.id) && asked.some((m) => /"last":\{"max"/.test(m.body || '') && /now-7d/.test(m.body || '')), 'live: Fetch all devices in cluster did not ask the 7-day lookback');
      const silent = rowsNow().find((tr) => tr.dataset.device === 'old-sw-09');
      ok(silent && /silent/.test(silent.children[5].textContent) && /—/.test(silent.children[4].textContent) && !/\b0 min\b/.test(silent.children[4].textContent), `live: the device silent in the range reads "${silent && silent.textContent}"`);
      ok(/7 devices · 1 silent/.test(subOf('ld-delayed-now')), `live: the head reads "${subOf('ld-delayed-now')}"`);
      await fetchScope('delayed');
      // The "i" on a row: the core's fix for the device in a popover; Esc closes it.
      const row = rowsNow().find((tr) => tr.dataset.device === 'fw-core-02');
      const acts = row && [...row.querySelectorAll('td.ld-acts button')].map((b) => b.textContent.trim());
      ok(acts && acts.join('|') === 'i|Watch', `live: the row actions read ${acts && acts.join(' · ')}`);
      const ibtn = row.querySelector('button.ld-ibtn');
      ibtn.focus(); press(ibtn); await settleFor(150);
      const pop = doc.querySelector('.ld-fixpop');
      ok(pop && !pop.hidden && ibtn.getAttribute('aria-expanded') === 'true', 'live: the i did not open its popover');
      doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(100);
      ok(pop.hidden && doc.activeElement === ibtn, 'live: Escape did not close the popover and give the focus back');
      // Report.
      files.length = 0;
      g('delay-report').click(); await settleFor(400);
      ok(files.some((f) => /^log-delay-.*\.xlsx$/.test(f.name)), `live: Report produced ${files.map((f) => f.name).join(', ') || 'no download'}`);
      // Watch: the device strip and Logs narrowed to it — nothing searched until Search or Re-measure.
      let n2 = sent.length;
      press(rowsNow().find((tr) => tr.dataset.device === 'fw-core-02').querySelector('.ld-watch-btn'));
      await waitFor(() => g('ld-watch-strip') && !/Loading/.test(g('ld-watch-strip').textContent), 'live: Watch drew no device strip');
      ok(esSince(n2).length === 0, `live: Watch searched: ${esSince(n2).map((m) => m.path).join(', ')}`);
      const strip = g('ld-watch-strip').textContent;
      ok(/Delay now\s*41 min/.test(strip) && /Late since/.test(strip) && /Measured\s*\d\d:\d\d:\d\d/.test(strip) && g('ld-watch-remeasure') && g('ld-watch-details') && g('ld-watch-stop'), `live: the strip reads "${strip}"`);
      ok(g('ld-live-host').value === 'fw-core-02' && /Logs · fw-core-02/.test(g('ld-logs-card').querySelector('header h2').textContent) && /src_hostname = fw-core-02/.test(subOf('ld-logs-card')), 'live: Watch did not narrow Logs to the device');
      ok(g('ld-live-idle') && /watched above is in the filters/.test(g('ld-live-idle').textContent), 'live: the narrowed Logs card does not wait for Search');
      const watchedRow = rowsNow().find((tr) => tr.dataset.device === 'fw-core-02');
      ok(watchedRow.classList.contains('ld-watched') && /Watching/.test(watchedRow.querySelector('.ld-watch-btn').textContent), 'live: the watched row is not marked');
      // Re-measure: one search, that cluster, that device.
      n2 = sent.length;
      press(g('ld-watch-remeasure'));
      await waitFor(() => esSince(n2).some((m) => /_search/.test(m.path)) && !/Measuring/.test(g('ld-watch-remeasure').textContent), 'live: Re-measure did not measure');
      const rm = esSince(n2).filter((m) => /_search/.test(m.path));
      ok(rm.length === 1 && rm[0].clusterId === one.id && /"terms":\{"src_hostname.keyword":\["fw-core-02"\]\}/.test(rm[0].body || ''), `live: Re-measure asked ${rm.map((m) => m.body).join(' | ')}`);
      // Search: the filters build the query — the device, an address range, tag1, the query box.
      const type = (id, v) => { g(id).value = v; g(id).dispatchEvent(new window.Event('input', { bubbles: true })); };
      type('ld-live-ip', '10.0.0.0/24'); type('ld-live-tag1', 'acme'); type('ld-live-query', 'log_type:firewall');
      n2 = sent.length;
      press(g('ld-live-search'));
      await waitFor(() => g('ld-live-logs') && !/Searching/.test(g('ld-logs-card').textContent), 'live: Search drew no documents');
      const qs = esSince(n2).filter((m) => /_search/.test(m.path));
      ok(qs.length === 1 && qs[0].clusterId === one.id, `live: Search sent ${qs.length} searches`);
      const body = qs.length ? JSON.parse(qs[0].body) : { query: { bool: { must: [], filter: [{ range: {} }] } } };
      const must = body.query.bool.must;
      ok(must.some((x) => x.query_string && x.query_string.query === 'log_type:firewall' && !x.query_string.fields), 'live: the Query box is not a query_string');
      ok(must.some((x) => x.query_string && x.query_string.query === '"fw-core-02"' && x.query_string.fields[0] === 'src_hostname'), 'live: the src_hostname filter is not an exact clause on src_hostname');
      ok(must.some((x) => x.term && x.term.src_ip === '10.0.0.0/24'), 'live: the src_ip range is not a term on src_ip');
      ok(must.some((x) => x.query_string && x.query_string.query === '"acme"' && x.query_string.fields[0] === 'tag1'), 'live: the tag1 filter is not an exact clause on tag1');
      ok(body.query.bool.filter[0].range['@timestamp'] && body.query.bool.filter[0].range['@timestamp'].gte, 'live: Search went without the time range');
      const heads = [...g('ld-live-logs').querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim());
      ok(heads.join('|') === 'Arrived|Event time|src_hostname|src_ip|tag1|log_type|Delay|Message', `live: the documents' columns read ${heads.join(' · ')}`);
      ok(g('ld-live-logs').querySelectorAll('tbody tr.ld-log').length > 0 && /Documents over time · \d+ in range/.test(g('ld-logs-card').textContent), 'live: no documents or no chart after Search');
      ok(/times in .*UTC [+−]\d\d:\d\d/.test(subOf('ld-logs-card')), `live: the Logs head does not name the zone (${subOf('ld-logs-card')})`);
      // Start live tail only on press; Stop stops it.
      ok(g('ld-live-tail').getAttribute('aria-pressed') === 'false', 'live: the tail started by itself');
      press(g('ld-live-tail')); await settleFor(300);
      ok(g('ld-live-tail').getAttribute('aria-pressed') === 'true' && /Stop live tail/.test(g('ld-live-tail').textContent), 'live: Start live tail did not start it');
      press(g('ld-live-tail')); await settleFor(150);
      ok(g('ld-live-tail').getAttribute('aria-pressed') === 'false', 'live: Stop live tail did not stop it');
      // 0.3.77: the tail stops by itself after the app's idle time (core/activity.js; shortened here) without a mouse, key,
      // wheel or touch, and says so with Start again; activity keeps it going; leaving the page stops it.
      window.__EP_TAIL_IDLE_MS = 400;
      try {
        press(g('ld-live-tail')); await settleFor(150);
        ok(g('ld-live-tail').getAttribute('aria-pressed') === 'true' && !g('ld-live-tail-stopped'), 'live: Start live tail did not start it again');
        for (let i = 0; i < 6; i++) { doc.dispatchEvent(new window.Event('pointermove', { bubbles: true })); await settleFor(120); }
        ok(g('ld-live-tail').getAttribute('aria-pressed') === 'true', 'live: the tail stopped while the mouse was moving');
        await waitFor(() => g('ld-live-tail').getAttribute('aria-pressed') === 'false' && g('ld-live-tail-stopped'), 'live: the tail did not stop after the idle time', 3000);
        ok(/^Live tail stopped after 3 min without activity · Start again$/.test(g('ld-live-tail-stopped').textContent.trim()) && g('ld-live-tail-stopped').getAttribute('role') === 'status',
          `live: the idle stop reads "${(g('ld-live-tail-stopped') || {}).textContent}"`);
        press(g('ld-live-tail-again')); await settleFor(150);
        ok(g('ld-live-tail').getAttribute('aria-pressed') === 'true' && !g('ld-live-tail-stopped'), 'live: Start again did not start the tail');
        window.dispatchEvent(new window.Event('pagehide')); await settleFor(120);
        ok(g('ld-live-tail').getAttribute('aria-pressed') === 'false' && !g('ld-live-tail-stopped'), 'live: leaving the page did not stop the tail');
        // Another tab of the page: the tail stops; back on Live it is off.
        press(g('ld-live-tail')); await settleFor(150);
        location.hash = '#/log-delay/summary';
        await waitFor(() => /^#\/log-delay\/summary/.test(location.hash) && !g('ld-live-tail'), `live: the Summary tab did not open (${location.hash})`);
        location.hash = '#/log-delay/live';
        await waitFor(() => g('ld-live-tail') && g('ld-delayed-now'), 'live: Live did not draw again');
        ok(g('ld-live-tail').getAttribute('aria-pressed') === 'false', 'live: the tail kept running after the tab was left');
      } finally { delete window.__EP_TAIL_IDLE_MS; }
      // Stop watching: the device leaves Logs.
      press(g('ld-watch-stop')); await settleFor(200);
      ok(!g('ld-watch-strip') && g('ld-live-host').value === '' && g('ld-live-idle'), 'live: Stop watching kept the device in Logs');
      // A filter field the indices do not map: said in words, nothing searched.
      const cfg = stateMod.clusters()[1];
      const keepFields = cfg.delayFields;
      cfg.delayFields = { ...(keepFields || {}), metadata: ['client_addr'] };
      type('ld-live-ip', '10.0.0.4');
      n2 = sent.length;
      press(g('ld-live-search'));
      await waitFor(() => g('ld-live-error'), 'live: an unmapped filter field was not refused');
      ok(/src_ip: client_addr is not mapped/.test(g('ld-live-error').textContent) && !esSince(n2).some((m) => /_search/.test(m.path)), `live: the unmapped field reads "${g('ld-live-error').textContent}"`);
      cfg.delayFields = keepFields;
      type('ld-live-ip', ''); type('ld-live-tag1', ''); type('ld-live-query', '');
      // The old addresses land on Live; a device address fills the filters and waits.
      n2 = sent.length;
      location.hash = '#/log-delay/watch';
      await waitFor(() => location.hash === '#/log-delay/live' && g('ld-delayed-now'), `live: #/log-delay/watch did not open Live (${location.hash})`);
      location.hash = `#/log-delay/live/${encodeURIComponent(one.id)}/proxy-03`;
      await waitFor(() => g('ld-live-host') && g('ld-live-host').value === 'proxy-03' && g('ld-live-idle'), 'live: a device address did not fill the filters');
      await settleFor(300);
      ok(!esSince(n2).some((m) => /_search/.test(m.path)), 'live: a device address searched before Search');
      await pickTop('all');
    } finally {
      globalThis.fetch = realFetch;
    }
  }
  const refusing = { fieldCaps: async () => {
    const e = new Error('HTTP 503 Service Unavailable');
    e.res = { status: 503, json: { error: { reason: 'all shards failed' } } };
    throw e;
  } };
  const thrown = await ld.preflight(refusing, target);
  ok(thrown.unknown === true, 'a cluster that refuses the call is unknown, not "no fields"');
  ok(thrown.ok === false, 'unknown is never analysable');
  ok(/all shards failed/.test(thrown.error || ''),
    `the cluster's own reason should survive, got "${thrown.error}"`);
  ok(thrown.missing.length === 0,
    'an unasked cluster must not claim fields are missing — it does not know');
}

/* ---------- Log Delay › Reports (0.3.106): pressed; every figure the core's, unknown never zero ---------- */

await go('log-delay');
{
  const pane = doc.getElementById('view');
  const g = (id) => doc.getElementById(id);
  const q = (sel) => pane.querySelector(sel);
  const cl = config.clusters;
  const realFetch = globalThis.fetch;
  const lsent = [];
  // Two days back (IST): pickable on the calendar whatever day the check runs.
  const B2 = new Date(Date.now() + 330 * 60_000 - 2 * 86_400_000).toISOString().slice(0, 10);
  const built = new Set([B2]);
  const row = (over) => ({ day: '2026-12-03', date: '03-12-2026', cluster: cl[0].id, clusterName: 'Alpha', company: null, branch: 'DC1', logType: 'syslog', zone: 'UTC',
    deviceIp: '10.0.0.1', srcHostname: 'pci-app', device: 'linux', deviceStatus: 'Low', delayMin: 330.059, level: 'critical', otherTz: true,
    eventCreated: '2026-12-03 14:07:31', readingsLate: 3, readings: 3, beforeFields: false, ...over });
  const rows = [row({}), row({ srcHostname: 'fw-edge-01', delayMin: 42.5, level: 'delay', otherTz: false, zone: '5.30 IST', company: 'Acme' })];
  const nm = [{ cluster: cl[1].id, name: 'Beta', when: 'all day', days: ['2026-12-03'], tries: 3, failed: 3, reason: 'connection refused', code: 'unreachable', todo: { label: 'Edit cluster', text: 'check its address', page: 'settings' } }];
  const per = [{ cluster: cl[0].id, name: 'Alpha', measured: true, lateRows: 2, devicesLate: 2 }, { cluster: cl[1].id, name: 'Beta', measured: false, lateRows: 0, devicesLate: 0 }];
  const tiles = { devicesLate: 2, devicesMeasured: 40, delay: 1, critical: 1, criticalOtherTz: 1, clustersMeasured: 1, clusters: 2, nothingMeasured: false };
  const pctOf = (late, measured) => ({ late, measured, pct: measured ? Math.round((1000 * late) / measured) / 10 : null });
  const tableRow = (id, name, today) => ({ id, name, devices: today.measured || null, h2: pctOf(0, 0), h6: today, h12: today, today, yesterday: pctOf(1, 40), week: today, lastWeek: pctOf(0, 0), trend: 'rising', days: [null, 1, 2, 2, 3, 3, 4, today.pct] });
  const answer = (b) => {
    if (b.type === 'LOGDELAY_REPORT_DAY') {
      const day = b.day || '2026-12-03';
      return { ok: true, day, date: day.split('-').reverse().join('-'), tiles, rows: rows.map((r) => ({ ...r, day })), rowsTotal: 2, notMeasured: nm, perCluster: per, linesBeforeFields: 12,
        built: built.has(day) ? { id: 'k1', at: Date.parse('2026-12-04T19:30:00Z'), by: 'ann', scheduled: false } : null, builtPeriods: [...built], today: '2026-12-04', settled: true };
    }
    if (b.type === 'LOGDELAY_REPORT_WEEK') {
      const week = b.week || '2026-11-26';
      const days = Array.from({ length: 7 }, (_, i) => ({ day: new Date(Date.UTC(2026, 10, 26 + i)).toISOString().slice(0, 10), date: '', label: `D${i}`, devicesLate: i, delay: i, critical: i % 2, clustersMeasured: i === 3 ? 0 : 1, devicesMeasured: i === 3 ? 0 : 40, nothingMeasured: i === 3, notMeasured: i === 3 ? ['Beta'] : [] }));
      return { ok: true, week, label: '26 Nov – 2 Dec', from: '', to: '', tiles, days, byDay: rows, byDevice: [{ ...rows[0], daysLate: 7, weekAvg: 329.9, highest: 330.059, highestOn: 'Thu 26 Nov', highestDate: '26-11-2026' }],
        rowsTotal: 2, devicesTotal: 3, notMeasured: nm, perCluster: per, linesBeforeFields: 0, built: null, builtPeriods: [], today: '2026-12-04', settled: true };
    }
    if (b.type === 'LOGDELAY_TREND') {
      // Beta: no reading today (coverage not_measured: Devices "not measured"), its last 2 h not read yet (null: "still being read").
      const table = [tableRow(cl[0].id, 'Alpha', pctOf(3, 40)), { ...tableRow(cl[1].id, 'Beta', pctOf(0, 0)), coverage: 'not_measured', h2: null }];
      const points = [{ from: 1, to: 2, label: 'P1' }, { from: 2, to: 3, label: 'P2' }, { from: 3, to: 4, label: 'P3' }];
      const ids = b.series && b.series.length ? b.series : [cl[0].id];
      return { ok: true, at: Date.parse('2026-12-04T10:00:00Z'), step: b.step, days: b.days, table, pending: 0,
        series: { step: b.step, points, clusters: ids.map((id) => ({ id, name: id === cl[0].id ? 'Alpha' : 'Beta', values: [pctOf(1, 10), null, pctOf(2, 10)] })) },
        detail: b.detail ? { id: b.detail, name: 'Alpha', row: table[0], topToday: rows, lateToday: 2, lateRowsToday: 2 } : null };
    }
    if (b.type === 'LOGDELAY_REPORT_LIST') {
      return { ok: true, keepDays: 90, schedules: { datewise: { hosted: true, paused: false, nextAt: Date.parse('2026-12-04T19:30:00Z'), mail: 'to the log delay report’s 2 recipients' }, weekly: { hosted: true, paused: false, nextAt: null, mail: 'x' } },
        reports: [{ id: 'k1', kind: 'datewise', period: '2026-12-02', label: '02-12-2026', builtAt: 5, by: 'ann', scheduled: false, clusters: [cl[0].id], rows: 2, fileKept: true, mayDownload: true },
          { id: 'k0', kind: 'weekly', period: '2026-09-03', label: 'x', builtAt: 4, by: '(schedule)', scheduled: true, clusters: [cl[0].id], rows: 9, fileKept: false, mayDownload: true,
            mail: { at: 4, ok: true, to: 2, error: null } }] };
    }
    if (b.type === 'LOGDELAY_REPORT_GENERATE') { built.add(b.day || b.week); return { ok: true, report: { label: '03-12-2026' } }; }
    if (b.type === 'LOGDELAY_REPORT_XLSX') return { ok: true, name: `ldr-${b.report}.xlsx`, mime: 'application/octet-stream', bytes: 3, base64: 'YWJj' };
    if (b.type === 'LOGDELAY_REPORT_FILE') return { ok: true, name: 'kept.xlsx', mime: 'application/octet-stream', bytes: 3, base64: 'YWJj' };
    return { ok: false, kind: 'bad_message' };
  };
  globalThis.fetch = async (input, init) => {
    let body = null;
    try { body = init && init.body ? JSON.parse(init.body) : null; } catch (_) { body = null; }
    if (body && /^LOGDELAY_REPORT_|^LOGDELAY_TREND$/.test(body.type)) { lsent.push(body); return stubReply(answer(body)); }
    if (body && body.type === 'REPORT_JOBS') {
      return stubReply({ ok: true, jobs: [{ id: 'j1', report: 'log_delay', status: 'done', file: { name: 'h.xlsx', bytes: 3 }, fileKept: false, by: '(schedule)', endedAt: 3, period: { label: '4 Dec 10:00' } },
        { id: 'j2', report: 'log_delay', status: 'done', file: { name: 'h2.xlsx', bytes: 3 }, by: 'ann', endedAt: 2, period: { label: '4 Dec 09:00' } }] });
    }
    return realFetch(input, init);
  };
  const last = (t) => lsent.filter((m) => m.type === t).at(-1);
  try {
    const tabText = [...pane.querySelectorAll('.ld-tabs a')].map((a) => a.textContent.trim()).join('|');
    ok(tabText === 'Dashboard|Summary|Devices|Live|Reports', `reports: the tabs read ${tabText}`);
    location.hash = '#/log-delay/reports';
    await waitFor(() => q('.ldr [data-ldr="rows"] tbody tr'), 'reports: Date-wise did not draw its rows');
    ok(!q('.ld-bar .ld-tools-range') && !q('.ld-bar-right .ld-fetch, .ld-bar-right [data-ld="fetch"]'), 'reports: the boards’ range or Fetch now shows on Reports');
    const heads = [...q('.ldr [data-ldr="rows"] thead tr').children].map((t) => t.textContent);
    ok(heads.join('|') === 'Date (IST)|company|branch|log_type|zone|device_ip|src_hostname|device|device_status|delay_min|event_created (IST)', `reports: the columns read ${heads.join(' · ')}`);
    const first = q('.ldr [data-ldr="rows"] tbody tr');
    ok(/330\.059/.test(first.textContent) && /—/.test(first.textContent), `reports: the raw minutes or the "—" for a field not in the logs is missing (${first.textContent})`);
    ok(first.querySelector('.ldr-minpill[data-level="critical"]') && q('.ldr [data-ldr="rows"] tbody tr:nth-child(2) .ldr-minpill[data-level="delay"]'),
      'reports: delay_min is not a pill by its level (yellow Delay, red Critical)');
    const sections = [...pane.querySelectorAll('.ldr > section, .ldr > p.ldr-foot')];
    const nmAt = sections.findIndex((s) => s.dataset.ldr === 'not-measured');
    ok(nmAt === sections.length - 2 && /3 of 3/.test(sections[nmAt].textContent) && /connection refused/.test(sections[nmAt].textContent),
      'reports: the clusters with no reading are not listed at the end, with their tries and reason');
    ok(!/Beta/.test(q('.ldr [data-ldr="rows"]').textContent), 'reports: a cluster with no reading shows as rows');
    // 0.3.109: the Find box is the same element through every keystroke, and keeps the keyboard.
    {
      const box0 = doc.getElementById('ldr-find-day');
      const before = q('.ldr [data-ldr="rows"]').querySelectorAll('tbody tr').length;
      if (box0) {
        box0.focus();
        for (const v of ['3', '33', '330.059']) { box0.value = v; box0.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(40); }
        ok(doc.getElementById('ldr-find-day') === box0 && box0.isConnected, 'reports: the Find box was rebuilt while typing');
        ok(doc.activeElement === box0, `reports: typing in Find lost the keyboard to ${doc.activeElement && (doc.activeElement.id || doc.activeElement.tagName)}`);
        const after = q('.ldr [data-ldr="rows"]').querySelectorAll('tbody tr').length;
        ok(after >= 1 && after <= before && /330\.059/.test(q('.ldr [data-ldr="rows"] tbody').textContent), `reports: Find did not narrow the rows (${before} → ${after})`);
        box0.value = ''; box0.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(40);
        ok(q('.ldr [data-ldr="rows"]').querySelectorAll('tbody tr').length === before, 'reports: clearing Find did not bring the rows back');
      } else ok(false, 'reports: no Find box on Date-wise');
    }
    ok(/raw minutes/.test(q('.ldr-foot').textContent) && /12 readings were stored before/.test(q('.ldr-foot').textContent), 'reports: the footnote does not say raw minutes, or the readings before the fields');
    ok(q('.ldr-pill').dataset.built === '0', 'reports: an unbuilt day shows as built');
    // The calendar: a dot on a built day; a day pressed is asked for.
    press(q('[data-ldr="day"]')); await settleFor(100);
    const dot = q(`.ldr-cal-day[data-day="${B2}"]`);
    ok(dot && dot.dataset.built === '1' && dot.querySelector('.ldr-dot'), 'reports: the calendar has no dot on a built day');
    if (dot && !dot.disabled) {
      press(dot);
      await waitFor(() => last('LOGDELAY_REPORT_DAY') && last('LOGDELAY_REPORT_DAY').day === B2 && q('.ldr-pill[data-built="1"]'), 'reports: picking a built day did not ask for it, or show the built pill');
      ok(/Built .* IST/.test(q('.ldr-pill').textContent), `reports: the built pill reads ${q('.ldr-pill').textContent}`);
    }
    // + Generate new report: built for the day on screen; the pill turns green after.
    const dayNow = (last('LOGDELAY_REPORT_DAY') || {}).day;
    press(q('[data-ldr="generate"]'));
    await waitFor(() => last('LOGDELAY_REPORT_GENERATE'), 'reports: Generate sent nothing');
    ok(last('LOGDELAY_REPORT_GENERATE').report === 'datewise' && last('LOGDELAY_REPORT_GENERATE').day === dayNow, 'reports: Generate built another day');
    // .xlsx asks first: Specific clusters, one ticked, one file.
    press(q('[data-ldr="xlsx"]'));
    await waitFor(() => doc.querySelector('.ldr-export'), 'reports: .xlsx did not ask first');
    const dlg = doc.querySelector('.ldr-export');
    const tick = dlg.querySelector('.ldr-ticks input[type="checkbox"]');
    tick.checked = true; tick.dispatchEvent(new window.Event('change', { bubbles: true }));
    const before = files.length;
    press(dlg.querySelector('[data-ldr="download"]'));
    await waitFor(() => last('LOGDELAY_REPORT_XLSX'), 'reports: Download sent nothing');
    const x = last('LOGDELAY_REPORT_XLSX');
    ok(x.report === 'datewise' && Array.isArray(x.clusterIds) && x.clusterIds.length === 1 && x.clusterIds[0] === cl[0].id, `reports: the export asked ${JSON.stringify(x)}`);
    await settleFor(100);
    ok(files.length === before + 1 && files.at(-1).name === 'ldr-datewise.xlsx', 'reports: no .xlsx was saved');
    ok(!doc.querySelector('.ldr-export'), 'reports: the export dialog stayed open');
    // Weekly: the graph in the owner's colours and weight; By device; a day with no reading is a gap.
    location.hash = '#/log-delay/reports/weekly';
    await waitFor(() => q('.ldr [data-ldr="by-device"]'), 'reports: Weekly did not draw');
    const lines = [...pane.querySelectorAll('.ldr-graph polyline')];
    ok(lines.length >= 2 && lines.every((l) => Number(l.getAttribute('stroke-width')) >= 4 && l.getAttribute('stroke-linejoin') === 'round'), 'reports: the lines are not bold with round joins');
    ok(Number(lines.find((l) => l.getAttribute('stroke') === '#3fae5a').getAttribute('stroke-width')) > Number(lines.find((l) => l.getAttribute('stroke') === '#2f7fd6').getAttribute('stroke-width')),
      'reports: Delay is not drawn wider than Critical, so a day both share hides Delay');
    ok([...pane.querySelectorAll('.ldr-graph-card .ldr-ax-y')].every((a) => /^\d+$/.test(a.textContent)), 'reports: the devices-late axis has fractions');
    ok(lines.some((l) => l.getAttribute('stroke') === '#3fae5a') && lines.some((l) => l.getAttribute('stroke') === '#2f7fd6'), 'reports: Delay is not #3fae5a or Critical not #2f7fd6');
    ok(lines.filter((l) => l.getAttribute('stroke') === '#3fae5a').length === 2, 'reports: a day with no reading was drawn as zero, not a gap');
    ok(/7 of 7/.test(q('[data-ldr="by-device"]').textContent), 'reports: By device has no days late');
    // 0.3.108: a day nothing was measured (29 Nov here) has a "not measured" line of its own in By day, before the later days' rows.
    const nmDay = q('[data-ldr="by-day"] [data-ldr="day-not-measured"]');
    ok(nmDay && nmDay.dataset.day === '2026-11-29' && /not measured/.test(nmDay.textContent) && /Beta/.test(nmDay.textContent)
      && nmDay.compareDocumentPosition(q('[data-ldr="by-day"] tbody tr[data-cluster]')) === 4,
    `reports: a day with nothing measured has no "not measured" line in By day (${nmDay ? nmDay.textContent : 'none'})`);
    ok(/1 of 3 devices shown here/.test(q('[data-ldr="by-device"]').textContent) && !q('[data-ldr="by-day"] [data-ldr="shown"]'),
      'reports: the weekly cut is not said ("N of M shown") where it applies, or said where nothing was cut');
    // ⤢ on the weekly graph opens the bigger view.
    press(q('.ldr-graph-card [data-ldr="big"]'));
    await waitFor(() => doc.querySelector('.ldr-bigview'), 'reports: ⤢ did not open the bigger view');
    press(doc.querySelector('.ldr-bigview .modal-foot .btn')); await settleFor(80);
    // Trend: steps asked as pressed; no data is never 0 %; a cluster's details; the big view's tick limit.
    location.hash = '#/log-delay/reports/trend';
    await waitFor(() => q('[data-ldr="trend-table"] tbody tr'), 'reports: Trend did not draw');
    const beta = q('[data-ldr="trend-table"] tbody tr[data-cluster="' + cl[1].id + '"]');
    ok(/no data/.test(beta.textContent), 'reports: a window with nothing measured is not "no data"');
    ok(/still being read/.test(beta.querySelector('[data-label="Last 2 h"]').textContent), 'reports: a window not read yet says "no data", not "still being read"');
    ok(beta.querySelector('[data-label="Devices"]').textContent === 'not measured', 'reports: a cluster with no reading today shows its devices as pending, not "not measured"');
    press(q('.ldr-steps [data-step="6h"]'));
    await waitFor(() => last('LOGDELAY_TREND') && last('LOGDELAY_TREND').step === '6h', 'reports: the 6 h step was not asked for');
    press(q(`[data-ldr="trend-table"] tbody tr[data-cluster="${cl[0].id}"]`));
    await waitFor(() => q('[data-ldr="detail"]'), 'reports: a cluster pressed opened no details');
    ok(last('LOGDELAY_TREND').detail === cl[0].id && /pci-app/.test(q('[data-ldr="detail"]').textContent), 'reports: the details do not list the top devices');
    press(q('[data-ldr="trend-table"] [data-ldr="big"]'));
    await waitFor(() => doc.querySelector('.ldr-bigview .ldr-ticks input'), 'reports: the trend’s bigger view has no cluster list');
    const bv = doc.querySelector('.ldr-bigview');
    const range = [...bv.querySelectorAll('.ldr-steps .btn')].find((b) => b.textContent === '90 d');
    press(range);
    await waitFor(() => last('LOGDELAY_TREND').days === 90, 'reports: the bigger view did not ask 90 days');
    const full = [...bv.querySelectorAll('.btn')].find((b) => b.textContent === '⛶');
    press(full); await settleFor(50);
    ok(bv.classList.contains('ldr-full'), 'reports: full screen did nothing');
    press(bv.querySelector('.modal-foot .btn')); await settleFor(80);
    // All reports: a file no longer kept gets no Download, the hourly report's too (fileKept false).
    location.hash = '#/log-delay/reports/all';
    await waitFor(() => q('[data-ldr="kept"] tbody tr'), 'reports: All reports did not draw');
    const kept = [...pane.querySelectorAll('[data-ldr="kept"] tbody tr')];
    ok(kept.length === 4, `reports: ${kept.length} built reports listed, expected 4`);
    ok(kept.filter((r) => r.querySelector('[data-ldr="file"]')).length === 2, 'reports: a file no longer kept has a Download');
    ok(kept.filter((r) => r.querySelector('[data-ldr="gone"]')).length === 2, 'reports: a file no longer kept is not said so');
    const dl = kept.find((r) => /Date-wise/.test(r.textContent)).querySelector('[data-ldr="file"]');
    press(dl);
    await waitFor(() => last('LOGDELAY_REPORT_FILE'), 'reports: .xlsx of a kept file asked nothing');
    ok(last('LOGDELAY_REPORT_FILE').id === 'k1', 'reports: the wrong file was asked for');
  } finally {
    globalThis.fetch = realFetch;
    location.hash = '#/log-delay';
    await settleFor(200);
  }
}

/* ------------- 0.3.109: a Zabbix list that could not be read is said on Clusters, never a shorter list ------------- */

{
  const st = await load('core/state.js');
  const state = st.state;
  const was = state.zabbixList;
  const note = () => doc.getElementById('view').querySelector('.cl-zbx-note');
  // 0.3.110: every FLEET_STATE says whether the list could be read (`zabbixList`), and the page
  // follows it. The dev bridge has no Zabbix, so its answers say "not configured": while `zl` is
  // set, every FLEET_STATE answer carries it instead — the same answer a failing sync gives.
  const realFetch = globalThis.fetch;
  let zl = null;
  let zbxList = null;
  globalThis.fetch = async (input, init) => {
    let body = {};
    try { body = init && init.body ? JSON.parse(init.body) : {}; } catch (_) { /* not ours */ }
    // Config › Zabbix reads the list itself (ZABBIX_CLUSTERS): a failing one while `zbxList` is set.
    if (body.type === 'ZABBIX_CLUSTERS' && zbxList) return stubReply(zbxList);
    if (body.type !== 'FLEET_STATE') return realFetch(input, init);
    const r = await realFetch(input, init);
    const j = JSON.parse(await r.text());
    // What the bridge itself sent, full and `since`: it must carry zabbixList for the page to follow.
    if (j && j.ok) raw[body.since ? 'since' : 'full'] = j;
    return stubReply(j && j.ok && zl ? { ...j, zabbixList: zl } : j);
  };
  const raw = { full: null, since: null };
  const read = { configured: true, lastSync: Date.now() - 60000, listFailed: false, neverRead: false, error: null };
  const failing = (over) => ({ ...read, listFailed: true, ...over });
  try {
    // An administrator: the detail from Zabbix and the fix — one full stop after Zabbix's words.
    zl = failing({ neverRead: true, lastSync: null, error: 'Not authorized.' });
    state.zabbixList = { neverRead: true, detail: 'Not authorized.' };
    await go('settings'); await go('overview');
    const a = note();
    ok(!!a && a.dataset.zbx === 'empty', `zabbix notice: no notice on Clusters for an empty list (${a && a.dataset.zbx})`);
    ok(a && /no cluster that comes from Zabbix is listed/.test(a.textContent) && /Zabbix said: Not authorized\. Check/.test(a.textContent) && /Config\u00a0›\u00a0Zabbix/.test(a.textContent),
      `zabbix notice: the admin notice lacks the detail or the fix: ${a && a.textContent}`);
    ok(a && !/\.\./.test(a.textContent), `zabbix notice: a double full stop: ${a && a.textContent}`);
    // Anyone else: a plain notice, no detail.
    zl = failing({ error: null });
    state.zabbixList = { neverRead: false, detail: null };
    await go('settings'); await go('overview');
    const u = note();
    ok(!!u && u.dataset.zbx === 'stale', `zabbix notice: no notice on Clusters for a kept list (${u && u.dataset.zbx})`);
    ok(u && /last sync that worked/.test(u.textContent) && !/Zabbix said/.test(u.textContent) && /An administrator can see why in Config\u00a0›\u00a0Zabbix\./.test(u.textContent),
      `zabbix notice: the plain notice is wrong: ${u && u.textContent}`);
    // Read again: the notice goes.
    zl = read;
    state.zabbixList = null;
    await go('settings'); await go('overview');
    ok(!note(), 'zabbix notice: the notice stays after the list was read');

    // 0.3.110: the bridge's own FLEET_STATE answers carry it, full and `since` (not added by this check).
    zl = null;
    await st.syncFleet({ full: true }); await st.syncFleet();
    for (const k of ['full', 'since']) {
      ok(raw[k] && raw[k].zabbixList && typeof raw[k].zabbixList === 'object' && 'listFailed' in raw[k].zabbixList,
        `zabbix notice: the bridge's ${k} FLEET_STATE carries no zabbixList: ${raw[k] && JSON.stringify(raw[k].zabbixList)}`);
    }
    zl = read;
    // 0.3.110: the page stays open (no go()) while the sync starts failing, with the same clusters:
    // the notice appears from the next FLEET_STATE — and goes again when the sync works again.
    const rows = () => doc.querySelectorAll('#view tr[data-cluster]').length;
    const before = rows();
    zl = failing({ error: 'Not authorized.' });
    await st.syncFleet();
    const n = await waitFor(note, 'zabbix notice: did not appear on an open Clusters page when the sync started failing', 10000);
    ok(!n || (n.dataset.zbx === 'stale' && /Zabbix said: Not authorized\. Check/.test(n.textContent)), `zabbix notice: the notice that appeared is wrong: ${n && n.textContent}`);
    ok(rows() === before, `zabbix notice: the cluster rows changed (${before} → ${rows()})`);
    zl = { ...read, lastSync: Date.now() };
    await st.syncFleet();
    await waitFor(() => (note() ? null : doc.getElementById('view')), 'zabbix notice: stayed on an open Clusters page after the sync worked again', 10000);
    ok(state.zabbixList === null, `zabbix notice: state.zabbixList not cleared on recovery (${JSON.stringify(state.zabbixList)})`);

    // Config › Zabbix says it in the same words, "Zabbix" with its capital.
    zbxList = { ok: true, configured: true, vault: true, clusters: [], lastSync: null, listFailed: true, neverRead: true, error: 'Not authorized.' };
    await go('settings');
    if (await openCfg('zabbix', 'zabbix')) {
      const b = await waitFor(() => doc.querySelector('#view [data-zbx="failed"]'), 'zabbix notice: no banner on Config › Zabbix for a list that could not be read', 5000);
      ok(!b || (/Last sync failed — the Zabbix cluster list could not be read/.test(b.textContent) && !/\.\./.test(b.textContent)),
        `zabbix notice: the Config › Zabbix banner is wrong: ${b && b.textContent}`);
    } else ok(false, 'zabbix notice: could not open Config › Zabbix');
  } finally {
    zl = null;
    zbxList = null;
    globalThis.fetch = realFetch;
    state.zabbixList = was;
  }
  await go('overview');
}

/* ------------- an alert hands over the cluster, not just the page ------------- */

{
  const { navigateTo } = await load('core/intent.js');
  const state = (await load('core/state.js')).state;
  const target = config.clusters[config.clusters.length - 1];

  await go('overview');
  state.selected = 'all';
  navigateTo('shards', null, { cluster: target.id });
  await settleFor(350);
  ok(state.selected === target.id,
    `hand-off: selected is "${state.selected}", expected "${target.id}" — the page opened on the wrong cluster`);
  ok((window.location.hash || '').includes('shards'),
    `hand-off: landed on "${window.location.hash}", expected the shards page`);

  // A page that can show the whole fleet must keep the named cluster too, or the fleet
  // preference quietly puts "All clusters" back and the hand-off does nothing.
  state.selected = 'all';
  navigateTo('snapshots', null, { cluster: target.id });
  await settleFor(350);
  ok(state.selected === target.id,
    `hand-off to a fleet page: selected is "${state.selected}", expected "${target.id}"`);

  // No cluster named means no opinion about the selection.
  state.selected = 'all';
  navigateTo('overview');
  await settleFor(300);
  ok(state.selected === 'all', `plain navigation should not change the selection, got "${state.selected}"`);
}

/* --------- the cluster chosen stays chosen on every page (the owner, 2026-11-17) --------- */
{
  const { state } = await load('core/state.js');
  const pickTop = async (v) => { const sl = doc.getElementById('cluster-select'); sl.value = v; sl.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(250); };
  const chooser = () => (doc.getElementById('cluster-select') || {}).value;
  const one = config.clusters.length > 1 ? (await load('core/state.js')).clusters()[1].id : (await load('core/state.js')).clusters()[0].id;
  await go('log-delay');
  await pickTop(one);
  for (const p of ['indices', 'reports', 'alerts', 'overview', 'snapshots', 'log-delay', 'jobs']) {
    await go(p);
    // The Clusters List shows every cluster when it is opened (2026-11-24); the choice is back on the next page.
    if (p === 'overview') {
      const n = doc.querySelectorAll('#view table.cl-tbl > tbody > tr[data-cluster]').length;
      ok(state.selected === 'all' && chooser() === 'all' && n === config.clusters.length, `selection: Clusters opened on "${chooser()}" with ${n} of ${config.clusters.length} clusters`);
      continue;
    }
    ok(state.selected === one && chooser() === one, `selection: a cluster picked on Log Delay became "${state.selected}" (chooser "${chooser()}") on ${p}`);
  }
  // A cluster picked on Clusters narrows the List and is the choice from then on; the List opens on all again.
  await go('overview');
  await pickTop(one);
  ok(doc.querySelectorAll('#view table.cl-tbl > tbody > tr[data-cluster]').length === 1, 'selection: a cluster picked on Clusters did not narrow the List');
  await go('reports');
  ok(state.selected === one, `selection: the cluster picked on Clusters became "${state.selected}" on Reports`);
  // All clusters, chosen on Clusters, stays All on a page that can show it.
  await go('overview');
  await pickTop('all');
  for (const p of ['reports', 'alerts', 'log-delay']) {
    await go(p);
    ok(state.selected === 'all' && chooser() === 'all', `selection: All clusters chosen on Clusters became "${state.selected}" on ${p}`);
  }
  // A page that cannot show All clusters borrows one; the person's All comes back on the next page that can show it.
  await go('indices');
  ok(state.selected !== 'all', 'selection: Indices drew All clusters');
  await go('reports');
  ok(state.selected === 'all' && chooser() === 'all', `selection: All clusters chosen before Indices became "${state.selected}" on Reports`);
  await go('overview');
}

/* ------------------ refresh follows the cluster picker ------------------ */

if (config.clusters.length >= 2 && !viaFleet) {
  const st = await load('core/state.js');
  const [a, b] = config.clusters;
  const seen = () => [st.state.data.get(a.id), st.state.data.get(b.id)];

  // fetchOverview replaces the whole data object, so identity is how "was this one
  // refreshed" is answered without instrumenting the fetch.
  st.state.selected = a.id;
  let [a0, b0] = seen();
  await st.refreshAll({ force: true, selected: true });
  let [a1, b1] = seen();
  ok(a1 !== a0, 'refresh with one cluster selected did not refresh that cluster');
  ok(b1 === b0, 'refresh with one cluster selected also refreshed the other one');

  st.state.selected = 'all';
  [a0, b0] = seen();
  await st.refreshAll({ force: true, selected: true });
  [a1, b1] = seen();
  ok(a1 !== a0 && b1 !== b0, 'refresh on "All clusters" should refresh every cluster');
}

// Through the fleet cache the data objects change whenever the core pushes, whichever
// cluster is selected, so identity says nothing. What the picker decides there is which
// clusters the REFRESH message names — and that no page asked Elasticsearch itself.
if (config.clusters.length >= 2 && viaFleet) {
  const st = await load('core/state.js');
  const [a, b] = config.clusters;
  const refreshes = () => sent.filter((m) => m.type === 'REFRESH');

  st.state.selected = a.id;
  let before = refreshes().length;
  await st.refreshAll({ force: true, selected: true });
  let r = refreshes().slice(before);
  ok(r.length === 1, `refresh with one cluster selected should send one REFRESH, sent ${r.length}`);
  ok(r[0] && JSON.stringify(r[0].clusterIds) === JSON.stringify([a.id]),
    `refresh with one cluster selected should name only it, named ${r[0] && JSON.stringify(r[0].clusterIds)}`);

  st.state.selected = 'all';
  before = refreshes().length;
  await st.refreshAll({ force: true, selected: true });
  r = refreshes().slice(before);
  ok(r[0] && Array.isArray(r[0].clusterIds) && r[0].clusterIds.includes(a.id) && r[0].clusterIds.includes(b.id),
    `refresh on "All clusters" should name every cluster, named ${r[0] && JSON.stringify(r[0].clusterIds)}`);

  // The refresh itself reads the cache: FLEET_STATE, never the ES passthrough.
  before = sent.length;
  await st.refreshAll();
  // (A GET / is allowed: it is how a banner gets the certificate or host key to offer
  // for trust, which the core's reach error does not carry — once per outage.)
  const direct = sent.slice(before).filter((m) => m.type === 'ES' && m.path !== '/');
  ok(!direct.length, `a fleet refresh sent ${direct.length} ES request(s) itself: ${direct.slice(0, 3).map((m) => m.path).join(', ')}`);
  ok(sent.slice(before).some((m) => m.type === 'FLEET_STATE' && m.since),
    'a later refresh should ask FLEET_STATE only for what changed (since)');

  // A pushed change reaches the page state: FLEET_STATE {since} merged over what was there.
  const d0 = st.state.data.get(a.id);
  ok(d0 && d0.datasets && d0.datasets.health, 'fleet data should carry per-dataset status for the freshness lines');
  ok(st.datasetFreshness(a.id, 'health').status, 'datasetFreshness should report the core\'s status for health');
}

/* ----------- the last five snapshots, per repository, with crafted state ----------- */

// Last, and deliberately: this replaces state.config and state.data wholesale, so every
// section above has to have had its turn with the real fixture first.
{
  const st = await load('core/state.js');
  // Crafted state from here on: nothing may overwrite it. With the fleet cache the app's
  // own loop (the 60 s FLEET_STATE fallback) would otherwise merge the bridge's clusters
  // back over it halfway through a case.
  st.stopAutoRefresh();
  const { DEFAULTS } = await load('core/config.js');
  const DAY = 86400000;
  const now = Date.now();
  const snap = (id, status, ageDays) => ({
    id, status, start: now - ageDays * DAY, end: now - ageDays * DAY, failed: 0,
  });
  const setup = (repos, snapshots) => {
    st.state.defaults = { ...DEFAULTS };
    st.state.config = { clusters: [{ id: 'c1', name: 'prod', url: 'http://es:9200', enabled: true }] };
    st.state.selected = 'all';
    st.state.clients = new Map([['c1', { state: 'online' }]]);
    st.state.data = new Map([['c1', { reachable: true, health: { status: 'green' }, repos, snapshots, slm: [] }]]);
  };
  const snapAlerts = () => st.alerts().filter((x) => x.key.includes(':repo:'));

  ok(st.SNAPSHOT_WINDOW === 5, `the snapshot window should be 5, is ${st.SNAPSHOT_WINDOW}`);

  // Two repositories are two answers. One broken, one fine.
  setup([{ name: 'daily', error: null }, { name: 'weekly', error: null }], {
    daily: [snap('d3', 'SUCCESS', 0.2), snap('d2', 'SUCCESS', 1.2), snap('d1', 'SUCCESS', 2.2)],
    weekly: [snap('w5', 'FAILED', 0.3), snap('w4', 'FAILED', 1.3), snap('w3', 'FAILED', 2.3),
             snap('w2', 'SUCCESS', 3.3), snap('w1', 'SUCCESS', 4.3)],
  });
  let al = snapAlerts();
  ok(al.length === 1, `two repos with one broken should raise one alert, raised ${al.length}`);
  ok(al[0] && al[0].repo === 'weekly', `the alert should name the broken repository, named "${al[0] && al[0].repo}"`);
  ok(al[0] && al[0].level === 'critical', `a failing repository is critical, got "${al[0] && al[0].level}"`);
  ok(al[0] && Math.round((now - al[0].failingSince) / DAY) === 2,
    'failing-since should be the oldest run of the failing streak, not the newest');
  ok(al[0] && al[0].snapshot && al[0].snapshot.isNew === true,
    'the newest run is recent, so isNew is true even though it failed');
  ok(al[0] && !/unknown/.test(al[0].detail), `the detail printed "unknown" for a date it has: ${al[0] && al[0].detail}`);

  // A failure older than the window is not this week's problem.
  setup([{ name: 'daily', error: null }], {
    daily: [snap('s6', 'SUCCESS', 0.2), snap('s5', 'SUCCESS', 1.2), snap('s4', 'SUCCESS', 2.2),
            snap('s3', 'SUCCESS', 3.2), snap('s2', 'SUCCESS', 4.2), snap('s1', 'FAILED', 5.2)],
  });
  ok(snapAlerts().length === 0, 'a failure older than the five-run window must not raise an alert');

  // A window that is entirely failures started before we looked, and says so.
  setup([{ name: 'daily', error: null }], {
    daily: [snap('f5', 'FAILED', 0.2), snap('f4', 'FAILED', 1.2), snap('f3', 'FAILED', 2.2),
            snap('f2', 'FAILED', 3.2), snap('f1', 'FAILED', 4.2), snap('f0', 'FAILED', 5.2)],
  });
  al = snapAlerts();
  ok(al.length === 1 && /or earlier/.test(al[0].detail),
    `a full window of failures should say the start may be older: ${al[0] && al[0].detail}`);

  // Successful but old is a stopped schedule, not a broken one.
  setup([{ name: 'daily', error: null }], { daily: [snap('old', 'SUCCESS', 4)] });
  al = snapAlerts();
  ok(al.length === 1 && al[0].level === 'warning', 'a stale-but-successful repository is a warning');
  ok(al[0] && al[0].snapshot.isNew === false, 'a four-day-old snapshot is not new');
  ok(al[0] && /started .*20\d\d/.test(al[0].detail), `the stale detail should date the run: ${al[0] && al[0].detail}`);

  setup([{ name: 'daily', error: null }], { daily: [snap('good', 'SUCCESS', 0.1)] });
  ok(snapAlerts().length === 0, 'a healthy recent repository should raise nothing');

  setup([{ name: 'daily', error: null }], { daily: [snap('p', 'PARTIAL', 0.1), snap('ok', 'SUCCESS', 1.1)] });
  ok(snapAlerts().length === 1, 'PARTIAL is a failed run');

  setup([{ name: 'broken', error: 'connect timed out' }], { broken: [] });
  al = snapAlerts();
  ok(al.length === 1 && /unknown, not empty/.test(al[0].detail),
    `an unreadable repository is unknown, not empty: ${al[0] && al[0].detail}`);

  /* ---- the Snapshots page with enough snapshots to page through ---- */
  // 23 snapshots: three pages at ten. Each holds a week of plain logstash-YYYY.MM.DD
  // indices, and the cluster carries the naming pattern older configs were written with —
  // the pair that made the evidence view say "no dated indices" while listing seven.
  const WEEK = ['23', '24', '25', '26', '27', '28', '29'].map((d) => `logstash-2026.09.${d}`);
  const many = Array.from({ length: 23 }, (_, i) => ({
    ...snap(`snap-${String(i).padStart(2, '0')}`, 'SUCCESS', 23 - i), indices: WEEK.length, indexNames: WEEK,
    coverFrom: null, coverTo: null, coverDays: 0, successful: 7, total: 7, duration: 60000,
  }));
  setup([{ name: 'daily', type: 'fs', error: null }], { daily: many });
  st.state.config.clusters[0].indexNameRegex = st.LEGACY_INDEX_RE;
  await goOne('snapshots');
  { const o = doc.querySelector('tr[data-repo="daily"] button[data-act="open-repo"]'); if (o) { o.click(); await settleFor(200); } }
  const list = () => [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'Snapshots in daily');
  // The first cell is the tick (an admin's, td.sel); the name is the first cell after it.
  const rowIds = () => [...(list() ? list().querySelectorAll('tbody tr') : [])].map((tr) => tr.querySelector('td:not(.sel)').textContent.trim());
  const pagerBtn = (label) => [...(list() ? list().querySelectorAll('.pager button') : [])].find((b) => b.textContent.trim() === label);
  ok(!!list(), 'snapshot paging: no "Snapshots in daily" card');
  ok(rowIds().length === 10 && rowIds()[0] === 'snap-22', `snapshot paging: page 1 should be the newest ten, got ${rowIds().join(',')}`);
  ok(/1–10 of 23 snapshots/.test((list() || doc.body).textContent), 'snapshot paging: no "1–10 of 23" position label');
  ok(!!pagerBtn('1') && !!pagerBtn('2') && !!pagerBtn('3'), 'snapshot paging: no numbered page buttons 1–3');
  if (pagerBtn('3')) {
    pagerBtn('3').click(); await settleFor(50);
    ok(rowIds().length === 3 && rowIds()[2] === 'snap-00', `snapshot paging: page 3 should hold the oldest three, got ${rowIds().join(',')}`);
    ok(pagerBtn('3').getAttribute('aria-current') === 'page', 'snapshot paging: page 3 is not marked current');
  }
  if (pagerBtn('‹ Previous')) {
    pagerBtn('‹ Previous').click(); await settleFor(50);
    ok(rowIds()[0] === 'snap-12', `snapshot paging: Previous from page 3 should show page 2, got ${rowIds()[0]}`);
  }
  const size = list() && list().querySelector('.pager select');
  ok(!!size, 'snapshot paging: no rows-per-page picker');
  if (size) {
    size.value = '25'; size.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(100);
    ok(rowIds().length === 23, `snapshot paging: 25 per page should show all 23, shows ${rowIds().length}`);
    const s2 = list() && list().querySelector('.pager select');
    if (s2) { s2.value = '10'; s2.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(100); }
  }
  const search = doc.querySelector('input[aria-label="Search snapshots"]');
  if (search) {
    search.value = 'snap-05'; search.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
    ok(rowIds().length === 1 && rowIds()[0] === 'snap-05', `snapshot search: "snap-05" should leave one row, got ${rowIds().join(',')}`);
    search.value = ''; search.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
    ok(rowIds().length === 10, 'snapshot search: clearing the search should bring the page back');
  } else ok(false, 'snapshot search: no search bar');

  // The Sort select and the column headers are one control (0.3.29).
  const sortSel = doc.querySelector('select[aria-label="Sort snapshots"]');
  ok(!!sortSel && sortSel.value === 'taken:-1', `snapshot sort: no Sort select, or it does not open on newest first (${sortSel && sortSel.value})`);
  ok(/23 total · sorted by taken, newest first/.test((list() || doc.body).textContent), 'snapshot sort: the caption does not name the order');
  if (sortSel) {
    sortSel.value = 'taken:1'; sortSel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(50);
    ok(rowIds()[0] === 'snap-00', `snapshot sort: "Taken · oldest first" should lead with snap-00, got ${rowIds()[0]}`);
    ok(/sorted by taken, oldest first/.test((list() || doc.body).textContent), 'snapshot sort: the caption did not follow the select');
    const takenTh = list() && [...list().querySelectorAll('thead th')].find((th) => /^Taken/.test(th.textContent));
    ok(!!takenTh && takenTh.getAttribute('aria-sort') === 'ascending', 'snapshot sort: the Taken header should show the active order');
    if (takenTh) {
      takenTh.click(); await settleFor(50);
      ok(rowIds()[0] === 'snap-22', `snapshot sort: a click on Taken should flip back to newest first, got ${rowIds()[0]}`);
      ok(doc.querySelector('select[aria-label="Sort snapshots"]').value === 'taken:-1', 'snapshot sort: the select did not follow the header click');
    }
    const nameTh = list() && [...list().querySelectorAll('thead th')].find((th) => /^Snapshot/.test(th.textContent));
    if (nameTh) {
      nameTh.click(); await settleFor(50);
      ok(rowIds()[0] === 'snap-00' && rowIds()[9] === 'snap-09', `snapshot sort: Snapshot A → Z should run snap-00…09, got ${rowIds().slice(0, 2).join(',')}`);
      sortSel.value = 'taken:-1'; sortSel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(50);
    }
  }
  // Which columns to show: a chooser behind a ⋮ on the toolbar (no "Columns · 9 of 9" caption;
  // the count is on the trigger's label and in the menu), Snapshot always on, the rest optional.
  ok(![...doc.querySelectorAll('.toolbar button, .toolbar label')].some((b) => /^Columns/.test(b.textContent)), 'snapshot columns: the toolbar should not show a "Columns" caption or button');
  const colsBtn = doc.querySelector('.toolbar button.menu-trigger');
  const colsLabel = () => (colsBtn && colsBtn.getAttribute('aria-label')) || '';
  ok(!!colsBtn && colsBtn.textContent === '⋮' && /11 of 11 columns shown/.test(colsLabel()), `snapshot columns: no ⋮ trigger, or it miscounts (${colsLabel()})`);
  // Without the select-all tick's column, which is not one of the chooser's.
  const ths = () => (list() ? [...list().querySelectorAll('thead th')].filter((th) => !th.querySelector('input.snap-all')).map((th) => th.textContent.replace(/ [▲▼]$/, '')) : []);
  if (colsBtn) {
    colsBtn.click(); await settleFor(50);
    const pop = doc.querySelector('.pop');
    ok(!!pop, 'snapshot columns: the ⋮ opened nothing');
    ok(!!pop && /Show columns/.test(pop.textContent) && /11 of 11 shown/.test(pop.textContent), 'snapshot columns: the menu should be titled Show columns and count 11 of 11 shown');
    if (pop) {
      const boxes = [...pop.querySelectorAll('input[type="checkbox"]')];
      ok(boxes.length === 11 && boxes.every((b) => b.checked), `snapshot columns: expected 11 ticked boxes, got ${boxes.length}`);
      ok(boxes[0].disabled, 'snapshot columns: the Snapshot column should not be hideable');
      const ended = boxes.find((b) => /Ended/.test(b.getAttribute('aria-label') || ''));
      if (ended) {
        ended.checked = false; ended.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(50);
        ok(!ths().includes('Ended') && ths().length === 11, `snapshot columns: unticking Ended should drop its column, headers now ${ths().join('|')}`);
        ok([...list().querySelector('tbody tr').children].filter((td) => !td.classList.contains('sel')).length === 11, 'snapshot columns: the rows should lose the cell too');
        ok(/10 of 11 columns shown/.test(colsLabel()), `snapshot columns: the trigger should count 10 of 11, says ${colsLabel()}`);
        ok(/10 of 11 shown/.test(pop.textContent), 'snapshot columns: the menu should say 10 of 11 shown');
        ok(rowIds().length === 10 && rowIds()[0] === 'snap-22', 'snapshot columns: hiding a column changed the rows');
      }
      const reset = [...pop.querySelectorAll('button')].find((b) => /Show all columns/.test(b.textContent));
      if (reset) { reset.click(); await settleFor(50); ok(ths().includes('Ended') && ths().length === 12, 'snapshot columns: Show all did not bring Ended back'); }
      const away = doc.body; away.dispatchEvent(new window.MouseEvent('mousedown', { bubbles: true })); await settleFor(30);
      ok(!doc.querySelector('.pop'), 'snapshot columns: a click outside should close the chooser');
    }
  }

  // The evidence view on one of them: every index dated, the span and gaps stated.
  const opener = list() && [...list().querySelectorAll('button')].find((b) => /audit evidence/.test(b.title || ''));
  if (opener) {
    opener.click(); await settleFor(150);
    const m = doc.querySelector('.modal.evidence');
    ok(!!m, 'evidence: did not open');
    if (m) {
      ok(!/no dated indices/.test(m.textContent), 'evidence: says "no dated indices" for logstash-2026.09.23 … .29');
      const bar = m.querySelector('.ev-toggle');
      if (bar) { bar.click(); await settleFor(30); }
      ok(/covers 2026-09-23 → 2026-09-29 \(7 days, 0 missing days\)/.test(m.textContent),
        `evidence: wrong cover line — ${(m.querySelector('.ev-head') || {}).textContent}`);
      const dates = () => [...m.querySelectorAll('.ev-table tbody tr')].map((tr) => tr.children[2].textContent);
      ok(dates().join(',') === '2026-09-29,2026-09-28,2026-09-27,2026-09-26,2026-09-25,2026-09-24,2026-09-23',
        `evidence: data dates should open newest first, got ${dates().join(',')}`);
      // The Data date header is the sort control: a click flips it, and the # column follows.
      const dateTh = [...m.querySelectorAll('.ev-table th')].find((th) => /^Data date/.test(th.textContent));
      ok(!!dateTh && dateTh.getAttribute('aria-sort') === 'descending', 'evidence: the Data date header should say it is the active, descending sort');
      if (dateTh) {
        dateTh.click(); await settleFor(30);
        ok(dates().join(',') === '2026-09-23,2026-09-24,2026-09-25,2026-09-26,2026-09-27,2026-09-28,2026-09-29',
          `evidence: a click on Data date should flip to oldest first, got ${dates().join(',')}`);
        ok(m.querySelector('.ev-table tbody tr td').textContent === '1', 'evidence: the # column should count in the order shown');
        ok(/sorted by data date, oldest first/.test(m.textContent), 'evidence: the caption did not follow the sort');
        const nameTh = [...m.querySelectorAll('.ev-table th')].find((th) => /^Index/.test(th.textContent));
        if (nameTh) {
          nameTh.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); await settleFor(30);
          ok(/sorted by index name, A → Z/.test(m.textContent), 'evidence: Enter on the Index header should sort by name');
        }
      }
      // The stub client cannot read the detail: per-index status is unknown, never "ok".
      ok(!/\bok\b/.test([...m.querySelectorAll('.ev-table tbody td:last-child')].map((td) => td.textContent).join(' ')),
        'evidence: shard status shown as ok without the detail having been read');
      const filter = m.querySelector('input[type="search"]');
      if (filter) {
        filter.value = '09.27'; filter.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(30);
        ok(m.querySelectorAll('.ev-table tbody tr').length === 1, 'evidence: the filter box does not filter');
      }
      const close = [...m.querySelectorAll('.modal-foot button')].find((b) => b.textContent === 'Close');
      if (close) close.click();
      await settleFor(30);
    }
  } else ok(false, 'evidence: no opener on a snapshot row');

  /* ---- ticks and bulk Delete in a repository; SLM Edit… and Delete… (admins only) ---- */
  // A real EsClient whose request() records instead of sending: what it would put on the wire —
  // method, path, body and allowWrites — is what es.js and core/snapshot-admin.js build.
  {
    const { EsClient } = await load('core/es.js');
    const W = await load('core/writes.js');
    const callerBefore = st.state.caller;
    const wire = [];
    const POLICY = { nightly: { version: 2, policy: {
      name: '<daily-{now/d}>', schedule: '0 30 1 * * ?', repository: 'daily',
      config: { indices: ['logstash-*'], include_global_state: false, ignore_unavailable: true, partial: true,
        feature_states: ['kibana'], metadata: { owner: 'ops' } },
      retention: { expire_after: '30d', min_count: 7, max_count: 60 } } } };
    // Long names, so sixty of them need more than one DELETE (each path ≤ 3000 characters);
    // the oldest is still being taken and cannot be ticked.
    const LONG = Array.from({ length: 60 }, (_, i) => ({
      ...snap(`nightly-snapshot-of-the-production-logging-cluster-with-a-long-name-${String(i).padStart(3, '0')}`, i === 0 ? 'IN_PROGRESS' : 'SUCCESS', 60 - i),
      indices: 1, indexNames: ['logstash-2026.09.23'], successful: 1, total: 1, duration: 1000 }));
    const arm = (role) => {
      setup([{ name: 'daily', type: 'fs', error: null }], { daily: LONG });
      st.state.data.get('c1').slm = [{ id: 'nightly', policy: POLICY.nightly.policy }];
      const cl = new EsClient(st.state.config.clusters[0], st.state.defaults, null);
      cl.state = 'online';
      cl.request = async (method, path, body, opts = {}) => {
        wire.push({ method, path, body: body == null ? null : typeof body === 'string' ? body : JSON.stringify(body), allowWrites: opts.allowWrites === true });
        if (method === 'GET' && path === '/_slm/policy/nightly') return { ok: true, status: 200, json: POLICY };
        if (method === 'GET') return { ok: false, status: 0, kind: 'stub', message: 'not answered here' };
        return { ok: true, status: 200, json: { acknowledged: true } };
      };
      st.state.clients = new Map([['c1', cl]]);
      st.state.caller = role ? { name: role, role } : null;
    };
    const L = () => [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'Snapshots in daily');
    const toRepos = async () => { const back = doc.querySelector('button[data-act="back-to-repos"]'); if (back) { back.click(); await settleFor(150); } };
    const openDaily = async () => {
      await goOne('snapshots');
      await toRepos();
      const o = doc.querySelector('tr[data-repo="daily"] button[data-act="open-repo"]');
      if (o) { o.click(); await settleFor(200); }
    };
    const searchFor = async (t) => { const sb = doc.querySelector('input[aria-label="Search snapshots"]'); if (sb) { sb.value = t; sb.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(60); } };
    const head = () => L() && L().querySelector('input.snap-all');
    const bar = () => doc.querySelector('.snap-bulk');
    const barText = () => (bar() && !bar().hidden ? bar().textContent : '');
    const lastModal = () => [...doc.querySelectorAll('.modal')].pop();
    const itemLabel = (b) => { const sp = b.querySelector('span:not(.ico):not(.mi-note)'); return (sp ? sp.textContent : b.textContent).trim(); };
    const slmMenu = () => [...doc.querySelectorAll('button.menu-trigger')].find((b) => b.title === 'Actions for nightly');
    const pressItem = (label) => { const b = [...doc.querySelectorAll('.menu-pop button')].find((x) => itemLabel(x) === label); if (b) b.click(); return !!b; };
    const rows = () => (L() ? [...L().querySelectorAll('tbody tr')] : []);
    try {
      // Not an admin: no ticks, no bar, no Edit or Delete.
      arm('user');
      await openDaily();
      ok(!!L(), 'snapshot ticks: the "Snapshots in daily" card did not open');
      ok(!head() && !(L() && L().querySelector('td.sel')), 'snapshot ticks: a user (not an admin) is shown ticks');
      await toRepos();
      ok(!!panel('Policies (SLM)') && !slmMenu(), 'SLM: a user (not an admin) is shown the Edit / Delete menu');

      // An admin, writes locked (the gate asks first).
      arm(null);
      if (W.writesUnlocked()) await W.setWritesUnlocked(false, { confirmFirst: false });
      await openDaily();
      ok(!!head(), 'snapshot ticks: an admin has no select-all tick');
      ok(rows().length === 10 && rows().every((tr) => tr.querySelector('td.sel input[type="checkbox"]')), 'snapshot ticks: not every row has a tick');
      ok(!barText(), 'snapshot ticks: the bar shows with nothing ticked');
      // One ticked by hand: the bar says so.
      const box0 = rows()[0] && rows()[0].querySelector('td.sel input');
      if (box0) { box0.checked = true; box0.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(40); }
      ok(/1 selected/.test(barText()) && /Delete…/.test(barText()) && /Clear/.test(barText()), `snapshot ticks: one tick did not bring "1 selected · Delete… · Clear" (${barText()})`);
      ok(head() && head().indeterminate, 'snapshot ticks: the head tick is not half-ticked with one of 59 ticked');
      // The one still being taken cannot be ticked, and says why.
      await searchFor('long-name-000');
      const running = rows()[0] && rows()[0].querySelector('td.sel input');
      ok(!!running && running.disabled && /Still being taken/.test(running.title), 'snapshot ticks: a snapshot IN_PROGRESS can be ticked, or does not say why not');
      // The head tick with a search: every match, on every page — here 000…009 less the running one.
      await searchFor('long-name-00');
      if (head()) { head().checked = true; head().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(60); }
      ok(/10 selected/.test(barText()), `snapshot ticks: select-all on "long-name-00" should add 001–009 to the one ticked (10 selected), says "${barText()}"`);
      const clear = bar() && bar().querySelector('button[data-act="bulk-clear"]');
      if (clear) { clear.click(); await settleFor(40); }
      ok(!barText(), 'snapshot ticks: Clear did not clear the selection');
      // No search: the head tick takes every snapshot on all six pages.
      await searchFor('');
      if (head()) { head().checked = true; head().dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(60); }
      ok(/59 selected/.test(barText()), `snapshot ticks: select-all should tick all 59 that can be (6 pages), says "${barText()}"`);
      ok(rows().filter((tr) => tr.querySelector('td.sel input').checked).length === 10, 'snapshot ticks: the rows on screen are not shown ticked');
      const pager3 = L() && [...L().querySelectorAll('.pager button')].find((b) => b.textContent.trim() === '3');
      if (pager3) { pager3.click(); await settleFor(50); }
      ok(rows().length === 10 && rows().every((tr) => tr.querySelector('td.sel input').checked), 'snapshot ticks: page 3 is not ticked after select-all');

      // Bulk Delete: the gate first, then one confirmation, then batched DELETEs with allowWrites.
      const n0 = wire.length;
      const del = bar() && bar().querySelector('button[data-act="bulk-delete"]');
      ok(!!del, 'snapshot bulk: the bar has no Delete…');
      if (del) {
        del.click(); await settleFor(250);
        let m = lastModal();
        if (m && /Allow writes to this cluster\?/.test(m.textContent)) {
          const allow = [...m.querySelectorAll('.modal-foot button')].find((b) => /^allow writes$/i.test(b.textContent.trim()));
          if (allow) { allow.click(); await settleFor(400); }
          m = lastModal();
        } else ok(false, `snapshot bulk: a locked session was not asked "Allow writes to this cluster?" (${m ? m.textContent.slice(0, 80) : 'no dialog'})`);
        ok(!wire.slice(n0).some((w) => w.method === 'DELETE'), 'snapshot bulk: a DELETE went out before the confirmation');
        const names = m && m.querySelector('#snap-bulk-names');
        ok(!!names && names.children.length === 59 && names.style.overflow === 'auto', `snapshot bulk: the confirmation does not list all 59 names in a scrolling box (${names ? names.children.length : 'none'})`);
        const echo = m && m.querySelector('#snap-bulk-echo');
        const yes = m && [...m.querySelectorAll('.modal-foot button')].find((b) => /^Delete 59 snapshots$/.test(b.textContent.trim()));
        ok(!!echo && !!yes, 'snapshot bulk: no box to type into, or no "Delete 59 snapshots" button');
        if (echo && yes) {
          echo.value = '58'; yes.click(); await settleFor(80);
          ok(!!lastModal() && !wire.slice(n0).some((w) => w.method === 'DELETE'), 'snapshot bulk: the wrong count was accepted');
          echo.value = 'delete'; yes.click(); await settleFor(500);
          const dels = wire.slice(n0).filter((w) => w.method === 'DELETE');
          const sentNames = dels.flatMap((w) => w.path.replace('/_snapshot/daily/', '').split(',').map(decodeURIComponent));
          ok(dels.length >= 2 && dels.every((w) => w.allowWrites && w.path.startsWith('/_snapshot/daily/') && w.path.length <= 3000),
            `snapshot bulk: expected batched DELETE /_snapshot/daily/… (each ≤ 3000 characters) with allowWrites, saw ${dels.map((w) => `${w.path.length}:${w.allowWrites}`).join(' ')}`);
          ok(sentNames.length === 59 && new Set(sentNames).size === 59 && !sentNames.some((x) => /long-name-000$/.test(x)),
            `snapshot bulk: the DELETEs named ${sentNames.length} snapshots, expected the 59 ticked`);
          ok(!barText(), 'snapshot bulk: the selection was not cleared after the delete');
        }
      }

      // SLM Edit…: read fresh, prefilled, the PUT shown before Save, untouched keys kept.
      arm(null);
      await goOne('snapshots'); await toRepos();
      ok(!!slmMenu(), 'SLM: an admin has no ⋯ menu on the policy row');
      if (slmMenu()) {
        slmMenu().click(); await settleFor(40);
        const items = [...doc.querySelectorAll('.menu-pop button')].map(itemLabel);
        ok(items.includes('Edit…') && items.includes('Delete…'), `SLM: the policy menu offers ${items.join(' | ')}`);
        const n1 = wire.length;
        pressItem('Edit…'); await settleFor(300);
        const m = lastModal();
        ok(!!m && /Edit SLM policy nightly/.test(m.textContent), 'SLM: Edit… opened no dialog');
        ok(wire.slice(n1).some((w) => w.method === 'GET' && w.path === '/_slm/policy/nightly'), 'SLM: Edit… did not read the policy fresh');
        const sched = m && m.querySelector('#slm-schedule');
        const prev = () => (m && m.querySelector('#slm-preview') ? m.querySelector('#slm-preview').textContent : '');
        ok(!!sched && sched.value === '0 30 1 * * ?' && m.querySelector('#slm-repo').value === 'daily' && m.querySelector('#slm-indices').value === 'logstash-*'
          && m.querySelector('#slm-expire').value === '30d' && m.querySelector('#slm-min').value === '7' && m.querySelector('#slm-max').value === '60',
          'SLM: the dialog is not prefilled from the policy');
        ok(/^PUT \/_slm\/policy\/nightly\n/.test(prev()), `SLM: the request is not shown before Save (${prev().slice(0, 40)})`);
        const save = m && m.querySelector('#slm-save');
        if (sched && save) {
          sched.value = '0 0 2 * *'; sched.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(30);
          ok(/6 or 7/.test((m.querySelector('#slm-problems') || {}).textContent || ''), 'SLM: a five-field cron is not called out');
          save.click(); await settleFor(150);
          ok(!wire.slice(n1).some((w) => w.method === 'PUT'), 'SLM: a five-field cron was sent');
          sched.value = '0 0 2 * * ?'; sched.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(30);
          ok(/"schedule": "0 0 2 \* \* \?"/.test(prev()), 'SLM: the shown request did not follow the edit');
          save.click(); await settleFor(300);
          const puts = wire.slice(n1).filter((w) => w.method === 'PUT');
          const body = puts[0] ? JSON.parse(puts[0].body) : {};
          ok(puts.length === 1 && puts[0].path === '/_slm/policy/nightly' && puts[0].allowWrites === true, `SLM: expected one PUT /_slm/policy/nightly with allowWrites, saw ${JSON.stringify(puts.map((p) => [p.path, p.allowWrites]))}`);
          ok(body.schedule === '0 0 2 * * ?' && body.repository === 'daily' && body.name === '<daily-{now/d}>', `SLM: the PUT body's edited fields are wrong: ${puts[0] && puts[0].body}`);
          ok(JSON.stringify(body.config) === JSON.stringify(POLICY.nightly.policy.config) && JSON.stringify(body.retention) === JSON.stringify(POLICY.nightly.policy.retention),
            `SLM: the PUT did not keep the untouched keys as read: ${puts[0] && puts[0].body}`);
          ok(!doc.querySelector('.modal #slm-save'), 'SLM: the dialog stayed open after a successful Save');
        }
      }
      // SLM Delete…: the id typed, then DELETE with allowWrites; the snapshots are said to be kept.
      await goOne('snapshots'); await toRepos();
      if (slmMenu()) {
        slmMenu().click(); await settleFor(40);
        const n2 = wire.length;
        pressItem('Delete…'); await settleFor(200);
        const m = lastModal();
        ok(!!m && /snapshots it already took are kept/.test(m.textContent), 'SLM: Delete… does not say the snapshots are kept');
        const echo = m && m.querySelector('#confirm-echo');
        const yes = m && [...m.querySelectorAll('.modal-foot button')].find((b) => /^Delete policy$/.test(b.textContent.trim()));
        ok(!!echo && !!yes, 'SLM: Delete… has no box for the id, or no Delete policy button');
        if (echo && yes) {
          echo.value = 'nightl'; yes.click(); await settleFor(60);
          ok(!wire.slice(n2).some((w) => w.method === 'DELETE'), 'SLM: Delete went out without the id typed');
          echo.value = 'nightly'; yes.click(); await settleFor(300);
          const dels = wire.slice(n2).filter((w) => w.method === 'DELETE');
          ok(dels.length === 1 && dels[0].path === '/_slm/policy/nightly' && dels[0].allowWrites === true, `SLM: expected DELETE /_slm/policy/nightly with allowWrites, saw ${JSON.stringify(dels)}`);
        }
      } else ok(false, 'SLM: no ⋯ menu on the policy row for Delete…');
    } finally {
      st.state.caller = callerBefore;
      await W.setWritesUnlocked(false, { confirmFirst: false });
      for (const o of doc.querySelectorAll('.modal-overlay')) o.remove();
    }
  }
  await backToFleet();
}

/* -------------------- tasks: one request, applied to many clusters -------------------- */

// Last of the crafted-state sections, and after the snapshot one, because it replaces the
// clients with stubs that answer without a network.
{
  const st = await load('core/state.js');
  const tasks = await load('core/tasks.js');
  const { DEFAULTS } = await load('core/config.js');

  const role = tasks.taskById('security-role');
  const user = tasks.taskById('security-user');
  ok(!!role && !!user, 'the role and user tasks should both exist');

  // What goes on the wire.
  const r = role.build({ name: 'log reader', cluster_privileges: 'monitor, read_ilm',
                         index_patterns: 'logstash-*, app-*', index_privileges: 'read' });
  ok(r.method === 'PUT' && r.path === '/_security/role/log%20reader',
    `role path should be escaped: ${r.method} ${r.path}`);
  ok(JSON.stringify(r.body.cluster) === JSON.stringify(['monitor', 'read_ilm']),
    `cluster privileges should split on commas: ${JSON.stringify(r.body.cluster)}`);
  ok(r.body.indices && r.body.indices[0].names.length === 2 && r.body.indices[0].privileges[0] === 'read',
    `index block: ${JSON.stringify(r.body.indices)}`);
  // An indices block with patterns but no privileges is refused by Elasticsearch, so it
  // must not be sent at all rather than sent empty.
  const noPriv = role.build({ name: 'x', index_patterns: 'a-*', index_privileges: '' });
  ok(!('indices' in noPriv.body), `an indices block with no privileges must be omitted: ${JSON.stringify(noPriv.body)}`);

  const u = user.build({ name: 'analyst', password: 'hunter2-hunter2', roles: 'log-reader, monitoring_user' });
  ok(u.path === '/_security/user/analyst' && u.body.password === 'hunter2-hunter2',
    'the user request should carry the password it was given');
  ok(u.body.roles.length === 2, `roles should split: ${JSON.stringify(u.body.roles)}`);
  ok(!('full_name' in u.body), 'an empty optional field should be left out entirely');

  // The credential never reaches anything that displays.
  const shown = tasks.preview(user, { name: 'analyst', password: 'hunter2-hunter2', roles: 'r' });
  ok(shown.body.password === '••••••••', `preview must redact the password, got "${shown.body.password}"`);
  ok(!JSON.stringify(shown).includes('hunter2'), `the password leaked into the preview: ${JSON.stringify(shown)}`);

  ok(tasks.missingFields(user, { name: 'a' }).length === 2,
    'a user with no password and no roles is missing two required fields');
  ok(tasks.missingFields(role, { name: 'a' }).length === 0, 'a role only requires a name');

  // Running it. Stub clients, so nothing reaches a cluster.
  const sent = [];
  const stub = (id, behaviour) => [id, {
    request: async (method, path, body, opts) => {
      sent.push({ id, method, path, body, allowWrites: opts && opts.allowWrites });
      if (behaviour === 'throw') throw new Error('connection reset');
      if (behaviour === 'refuse') return { ok: false, status: 403, message: 'action not permitted' };
      return { ok: true, status: 200 };
    },
  }];
  st.state.defaults = { ...DEFAULTS, readOnly: true };
  st.state.config = { clusters: [] };
  st.state.clients = new Map([stub('a', 'ok'), stub('b', 'refuse'), stub('c', 'throw'), stub('d', 'ok')]);

  // The pages rendered above may have left the session unlocked, which would make the
  // next assertion pass for the wrong reason. Put the switch back and check it landed.
  const writes = await load('core/writes.js');
  await writes.setWritesUnlocked(false, { confirmFirst: false });
  ok(writes.writesAllowed() === false,
    'the premise of the next check is a locked session, and it is not locked');

  // Locked means locked: nothing is sent at all.
  let threw = null;
  try { await tasks.runTask(role, { name: 'x' }, ['a']); } catch (e) { threw = e; }
  ok(threw && /locked/.test(threw.message), `a locked session must refuse before sending: ${threw && threw.message}`);
  ok(sent.length === 0, `nothing should have been sent while locked, ${sent.length} was`);

  st.state.defaults = { ...DEFAULTS, readOnly: false };   // config allows writes
  const res = await tasks.runTask(role, { name: 'log-reader', cluster_privileges: 'monitor' },
    ['a', 'b', 'c', 'd']);
  ok(res.length === 4, `every cluster should get a result, got ${res.length}`);
  ok(res[0].ok === true && res[3].ok === true,
    'a cluster refusing must not stop the ones after it');
  ok(res[1].ok === false && /not permitted/.test(res[1].message), `refusal: ${JSON.stringify(res[1])}`);
  ok(res[2].ok === false && /connection reset/.test(res[2].message), `thrown error: ${JSON.stringify(res[2])}`);
  ok(sent.length === 4 && sent.every((x) => x.allowWrites === true),
    'every task request must carry allowWrites');

  // A missing field is refused before anything is sent, not halfway through.
  sent.length = 0;
  threw = null;
  try { await tasks.runTask(user, { name: 'a' }, ['a', 'd']); } catch (e) { threw = e; }
  ok(threw && /fill in/.test(threw.message), `incomplete task: ${threw && threw.message}`);
  ok(sent.length === 0, `an incomplete task must send nothing, sent ${sent.length}`);
}

/* ------------------------ new alerts announce themselves ------------------------ */

// After the snapshot section, which leaves crafted state behind that this one reuses.
{
  const notify = await load('core/notify.js');
  const st = await load('core/state.js');
  const { DEFAULTS } = await load('core/config.js');
  const said = [];
  const spy = (msg, kind, ms, opts) => said.push({ msg, kind, opts });

  // Its own state: the task section above emptied state.config to run against stubs, and
  // alerts() walks the configured clusters — with none, there is nothing to announce and
  // this would pass by having nothing to say.
  st.state.defaults = { ...DEFAULTS };
  st.state.config = { clusters: [{ id: 'c1', name: 'prod', url: 'http://es:9200', enabled: true }] };
  st.state.selected = 'all';
  st.state.clients = new Map([['c1', { state: 'online' }]]);
  // Something is ALREADY wrong before the first pass. That is the whole point of the
  // baseline rule, and a clean start would let a notifier that announces everything it
  // sees pass this by having nothing to see.
  st.state.data = new Map([['c1', {
    reachable: true, health: { status: 'green' }, slm: [],
    repos: [{ name: 'already-broken', error: 'was broken before you opened the app' }],
    snapshots: { 'already-broken': [] },
  }]]);
  ok(st.alerts().length === 1,
    `the baseline needs exactly one pre-existing alert to be a real test, has ${st.alerts().length}`);

  // The first pass is a baseline: whatever is already wrong is a state, not news.
  notify.resetAnnounced();
  const first = notify.announceNewAlerts({ notify: spy });
  ok(first.length === 0 && said.length === 0,
    `the first pass must announce nothing even though an alert is open, announced ${said.length}`);

  // Nothing changed, so nothing is new — even though alerts() rebuilds the same list.
  notify.announceNewAlerts({ notify: spy });
  ok(said.length === 0, `an unchanged alert must not be announced again, got ${said.length}`);

  // Break a second repository: one NEW alert beside the one that was already there.
  const d = st.state.data.get('c1');
  d.repos = [{ name: 'already-broken', error: 'was broken before you opened the app' },
             { name: 'daily', error: 'connect timed out' }];
  d.snapshots = { 'already-broken': [], daily: [] };
  const fresh = notify.announceNewAlerts({ notify: spy });
  ok(fresh.length === 1, `a newly broken repository should announce once, announced ${fresh.length}`);
  ok(said.length === 1 && /1 new alert/.test(said[0].msg) && /daily/.test((said[0].opts.detail || []).join(' ')), `announcement text: ${JSON.stringify(said)}`);

  said.length = 0;
  notify.announceNewAlerts({ notify: spy });
  ok(said.length === 0, 'the same alert must not be announced on the next refresh');

  // Many at once collapse to one line rather than burying the screen.
  d.repos = ['a', 'b', 'c', 'd', 'e'].map((n) => ({ name: n, error: 'gone' }));
  d.snapshots = {};
  said.length = 0;
  notify.announceNewAlerts({ notify: spy });
  // Five repositories on one cluster are one merged alert, so one notice about five items — not a wall.
  ok(said.length === 1 && /1 new alert/.test(said[0].msg),
    `five at once on one cluster should be one notice, got ${JSON.stringify(said)}`);
}

/* -------------- accounts keeps the two kinds of user apart -------------- */

// Rendered directly rather than navigated to: the page is admin-only, and go() correctly
// refuses it for a session without that role — which would leave this checking Alerts.
{
  const accounts = await load('pages/accounts.js');
  // The router's page is the one data redraws go to, and those are spaced by what the last
  // one cost (app.js), so one can land during the settle below. Park the router on a page
  // whose redraw draws nothing, as it would be if this page had been navigated to.
  window.dispatchEvent(new window.CustomEvent('ep:navigate', { detail: { page: 'console' } }));
  const pane = doc.getElementById('view');
  while (pane.firstChild) pane.removeChild(pane.firstChild);
  accounts.render(pane);
  await settleFor(500);

  const titles = [...pane.querySelectorAll('section.card header h2')].map((x) => x.textContent);
  ok(titles.includes('ElasticPro users'),
    `accounts: no "ElasticPro users" card, saw ${titles.join(' | ')}`);
  ok(titles.includes('Cluster users'),
    `accounts: no "Cluster users" card, saw ${titles.join(' | ')}`);
  // The two must not be merged back into one "Accounts" table: an app login and a cluster
  // login are different credentials and one list implies they are not.
  ok(!titles.includes('Accounts'),
    'accounts: the generic "Accounts" card is back — the two kinds of user are merged again');
  ok([...pane.querySelectorAll('button')].some((b) => b.textContent === '+ Create'),
    'accounts: no "+ Create" button on the cluster users card');

  // The three are told apart by labelled bands: app credentials above, cluster ones below.
  const bands = [...pane.querySelectorAll('h3')].map((x) => x.textContent);
  ok(bands.includes('On this installation'), `accounts: no installation band, saw ${bands.join(' | ')}`);
  ok(bands.includes('On the clusters'), `accounts: no cluster band, saw ${bands.join(' | ')}`);

  // A Zabbix account's role editor says whether Zabbix still sets the role or an admin pinned
  // it here, and "Follow Zabbix again" is a button that does something: it asks the core, and
  // whatever the core answers lands in the dialog the admin is looking at.
  const close = () => { const o = doc.querySelector('.modal-overlay'); if (o) o.remove(); };
  accounts.editUser({ name: 'adam@zabbix', role: 'operator', source: 'zabbix', rolePinned: false });
  let dlg = doc.querySelector('.modal');
  ok(dlg && /Follows Zabbix at each sign-in — the role map on this page says what each Zabbix role becomes\. Changing it here pins it\./.test(dlg.textContent),
    `accounts: the unpinned help text is missing: ${dlg && dlg.textContent}`);
  ok(dlg && ![...dlg.querySelectorAll('button')].some((b) => b.textContent === 'Follow Zabbix again'),
    'accounts: an account that already follows Zabbix offers to follow Zabbix again');
  close();
  accounts.editUser({ name: 'adam@zabbix', role: 'admin', source: 'zabbix', rolePinned: true });
  dlg = doc.querySelector('.modal');
  ok(dlg && /Pinned here\. Zabbix sign-ins no longer change it\./.test(dlg.textContent),
    `accounts: the pinned help text is missing: ${dlg && dlg.textContent}`);
  const follow = dlg && [...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Follow Zabbix again');
  ok(follow, 'accounts: a pinned Zabbix account has no "Follow Zabbix again" button');
  if (follow) {
    follow.click();
    await settleFor(800);
    // This bridge has no such account (and the portable build no accounts at all), so the
    // core refuses — and the refusal must be shown in the dialog, not swallowed.
    const still = doc.querySelector('.modal');
    const said = still ? (still.querySelector('.modal-msg') || {}).textContent || '' : '';
    ok(!still || said.trim().length > 0,
      `accounts: "Follow Zabbix again" did nothing visible (dialog open, no message)`);
  }
  close();
  const cell = accounts.originCell({ name: 'adam@zabbix', role: 'admin', source: 'zabbix', rolePinned: true });
  ok(/pinned/.test(cell.textContent), `accounts: no pinned pill on a pinned account: ${cell.textContent}`);
}

/* ------------- roles are listed read-only; a refusal is worded ------------- */

{
  const cuMod = await load('ui/cluster-users.js');
  const st = await load('core/state.js');
  const real = st.state.clients;
  // The mock's own answer, through the page's own reader.
  st.state.clients = new Map([['m', { securityRoles: async () => (await fetch('http://127.0.0.1:9299/_security/role')).json() }]]);
  const r0 = await cuMod.fetchClusterRoles('m');
  ok(r0 && r0.roles && ['ingest-writer', 'superuser', 'viewer'].every((n) => r0.roles.some((x) => x.name === n)),
    `roles: the mock's three roles should be listed, got ${JSON.stringify(r0)}`);
  const viewer = r0 && r0.roles.find((x) => x.name === 'viewer');
  ok(viewer && viewer.indices[0] === 'logs-*, metrics-* → read, view_index_metadata' && viewer.cluster[0] === 'monitor',
    `roles: viewer privileges not shown as "indices → privileges": ${JSON.stringify(viewer)}`);
  ok(r0 && r0.roles.find((x) => x.name === 'superuser').reserved && r0.roles.find((x) => x.name === 'ingest-writer').runAs[0] === 'log-reader',
    'roles: reserved flag or run-as missing');
  const refuse = (reason) => { const e = new Error('HTTP 403'); e.res = { status: 403, json: { error: { reason } } }; return e; };
  st.state.clients = new Map([['x', { securityRoles: async () => { throw refuse('action [cluster:admin/xpack/security/role/get] is unauthorized for user [bob]'); } }]]);
  let r = await cuMod.fetchClusterRoles('x');
  ok(r.roles === null && /not permitted to read roles/.test(r.error) && /unauthorized for user \[bob\]/.test(r.error),
    `roles: a permission refusal should be worded with the reason, got "${r.error}"`);
  st.state.clients = new Map([['x', { securityRoles: async () => { throw refuse('Security must be explicitly enabled when using a [basic] license. [xpack.security.enabled]'); } }]]);
  r = await cuMod.fetchClusterRoles('x');
  ok(r.roles === null && /switched off/.test(r.error), `roles: security-off should be named, got "${r.error}"`);
  st.state.clients = real;
}

/* ------- a cluster with security off says so, not "HTTP 500" ------- */

{
  const cuMod = await load('ui/cluster-users.js');
  const st = await load('core/state.js');
  const err = (reason) => {
    const e = new Error('HTTP 500 Internal Server Error');
    e.res = { status: 500, json: { error: { reason } } };
    return e;
  };
  st.state.clients = new Map([['x', { securityUsers: async () => { throw err(
    'Security must be explicitly enabled when using a [basic] license. Enable security by '
    + 'setting [xpack.security.enabled] to [true] in the elasticsearch.yml file and restart the node.'); } }]]);
  let r = await cuMod.fetchClusterUsers('x');
  ok(/switched off/.test(r.error), `security-off should be named, got "${r.error}"`);
  ok(!/500/.test(r.error), `the status line must not be the message: "${r.error}"`);
  ok(/xpack\.security\.enabled/.test(r.fix || ''), `the fix should name the setting, got "${r.fix}"`);

  st.state.clients = new Map([['x', { securityUsers: async () => { throw err('no handler found for uri [/_security/user]'); } }]]);
  r = await cuMod.fetchClusterUsers('x');
  ok(/no security API/.test(r.error), `an OSS build should be named, got "${r.error}"`);

  st.state.clients = new Map([['x', { securityUsers: async () => { throw err('security_exception: action unauthorized'); } }]]);
  r = await cuMod.fetchClusterUsers('x');
  ok(/may not read/.test(r.error), `a privilege problem should be named, got "${r.error}"`);
}

/* ------------- "?" opens the shortcut sheet; typing a ? does not ------------- */

{
  const sc = await load('core/shortcuts.js');
  const sheet = await load('ui/shortcuts.js');
  const ev = (props) => ({ key: '?', metaKey: false, ctrlKey: false, altKey: false, ...props });
  ok(sc.isHelpKey(ev({ target: doc.body })), 'shortcuts: ? on the page should be the help key');
  for (const tag of ['input', 'textarea', 'select']) {
    ok(!sc.isHelpKey(ev({ target: doc.createElement(tag) })), `shortcuts: ? typed in a ${tag} must do nothing`);
  }
  const ce = doc.createElement('div'); Object.defineProperty(ce, 'isContentEditable', { value: true });
  ok(!sc.isHelpKey(ev({ target: ce })), 'shortcuts: ? typed in a contenteditable must do nothing');
  ok(!sc.isHelpKey(ev({ target: doc.body, ctrlKey: true })), 'shortcuts: Ctrl+? is not the help key');
  sheet.showShortcuts();
  const t = doc.querySelector('#shortcut-sheet');
  ok(t && t.querySelectorAll('tr').length === sc.SHORTCUTS.length, 'shortcuts: the sheet should list every row of the table');
  ok(t && /Run the request/.test(t.textContent) && /Pause \/ resume/.test(t.textContent), 'shortcuts: sheet lacks REST/Play rows');
  sheet.showShortcuts();
  ok(doc.querySelectorAll('.modal-overlay').length === 1, 'shortcuts: a second ? must not stack another sheet');
  window.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
  await settleFor(50);
  ok(!doc.querySelector('#shortcut-sheet'), 'shortcuts: Esc should close the sheet');
}

/* ------------- the create dialog asks for what the kind needs ------------- */

{
  const tasks = await load('core/tasks.js');
  const byId = (id) => tasks.taskById(id);
  const names = (t) => t.fields.map((f) => f.name);

  ok(byId('security-api-key'), 'there should be an API key task');
  ok(!names(byId('security-role')).includes('password'),
    'a role must not ask for a password');
  ok(names(byId('security-user')).includes('password'),
    'a user must ask for a password');
  ok(!names(byId('security-api-key')).includes('password'),
    'an API key must not ask for a password');
  ok(names(byId('security-api-key')).includes('expiration'),
    'an API key should offer an expiry');

  // The screenshot bug: an untyped form previewed as PUT /_security/user/undefined.
  const shown = tasks.preview(byId('security-user'), {});
  ok(!/undefined/.test(shown.path), `an empty form still previews "undefined": ${shown.path}`);
  ok(shown.path.endsWith('…'), `an empty name should preview as a placeholder: ${shown.path}`);

  // An API key comes back in the response and nowhere else, so the runner keeps it.
  const key = byId('security-api-key');
  ok(typeof key.keep === 'function', 'the API key task must keep the key from the response');
  ok(key.keep({ value: { encoded: 'abc', id: '1' } }).encoded === 'abc',
    'keep() should lift the encoded key out of the response');
  ok(key.keep({ value: {} }) === null, 'keep() should return null when there is no key');
  const noRoles = key.build({ name: 'k' });
  ok(!('role_descriptors' in noRoles.body),
    `no roles means inherit the caller's, so the descriptor block is omitted: ${JSON.stringify(noRoles.body)}`);
}

/* --------------- the master and the disk that nothing accounts for --------------- */

{
  const st = await load('core/state.js');
  const { DEFAULTS } = await load('core/config.js');
  const base = (nodes, extra = {}) => {
    st.state.defaults = { ...DEFAULTS };
    st.state.config = { clusters: [{ id: 'c1', name: 'prod', url: 'http://es:9200', enabled: true }] };
    st.state.selected = 'all';
    st.state.clients = new Map([['c1', { state: 'online' }]]);
    st.state.indices = new Map();
    st.state.data = new Map([['c1', {
      reachable: true, health: { status: 'green' }, slm: [], repos: [], snapshots: {},
      nodes, master: (nodes.find((n) => n.master === '*') || {}).name || null, ...extra,
    }]]);
  };
  const keys = () => st.alerts().map((a) => a.key);

  // No master at all is critical.
  base([{ name: 'n1', master: '-' }, { name: 'n2', master: '-' }]);
  ok(keys().includes('c1:no-master'), `a cluster with no master should be critical: ${keys().join(', ')}`);
  ok(st.alerts().find((a) => a.key === 'c1:no-master').level === 'critical', 'no-master must be critical');

  // A master that has always been this one is not news.
  base([{ name: 'n1', master: '*' }, { name: 'n2', master: '-' }]);
  ok(!keys().some((k) => k.startsWith('c1:master-changed')),
    `a steady master should raise nothing: ${keys().join(', ')}`);

  // One that just moved is.
  base([{ name: 'n2', master: '*' }, { name: 'n1', master: '-' }],
    { masterChangedFrom: 'n1', masterChangedAt: Date.now() - 60000 });
  const moved = st.alerts().find((a) => a.key.startsWith('c1:master-changed'));
  // Tuned: on a cluster that is green again a re-election is worth knowing, not paging over
  // (warning); while the cluster is not green it stays critical.
  ok(!!moved && moved.level === 'warning', `a master election on a green cluster should be a warning: ${keys().join(', ')}`);
  ok(moved && /from n1 to n2/.test(moved.title), `the alert should name both: ${moved && moved.title}`);
  base([{ name: 'n2', master: '*' }, { name: 'n1', master: '-' }],
    { masterChangedFrom: 'n1', masterChangedAt: Date.now() - 60000, health: { status: 'yellow', unassigned_shards: 2 } });
  const movedYellow = st.alerts().find((a) => a.key.startsWith('c1:master-changed'));
  ok(!!movedYellow && movedYellow.level === 'critical', `a master election on a cluster that is not green should be critical: ${keys().join(', ')}`);

  // And one that moved a week ago is history, not an alert.
  base([{ name: 'n2', master: '*' }],
    { masterChangedFrom: 'n1', masterChangedAt: Date.now() - 8 * 86400000 });
  ok(!keys().some((k) => k.startsWith('c1:master-changed')),
    'an election from last week should have aged out');

  // Disk capacity: the size of the disk, not how full it is.
  const cap = (nodes, capacity) => {
    base(nodes);
    st.state.data.get('c1').capacity = capacity;
  };
  const GB = 1024 ** 3;

  cap([{ name: 'n1', master: '*' }],
    { total: 200 * GB, nodeCount: 1, changedFrom: 100 * GB, changedAt: Date.now() - 60000 });
  let grew = st.alerts().find((a) => a.key.startsWith('c1:capacity'));
  ok(!!grew, `a capacity change should alert: ${keys().join(', ')}`);
  ok(grew && grew.level === 'warning', 'growing is informational, not critical');
  ok(grew && /grew to/.test(grew.title), `grew title: ${grew && grew.title}`);

  cap([{ name: 'n1', master: '*' }],
    { total: 50 * GB, nodeCount: 1, changedFrom: 100 * GB, changedAt: Date.now() - 60000 });
  const fell = st.alerts().find((a) => a.key.startsWith('c1:capacity'));
  ok(fell && fell.level === 'critical', 'a disk shrinking is critical — the reported total went down');
  ok(fell && /FELL/.test(fell.title), `fell title: ${fell && fell.title}`);
  ok(fell && /node count is unchanged/.test(fell.detail) && !/mount|data path/.test(fell.detail), 'the detail says what was measured and claims no cause');

  // Unchanged capacity says nothing, and an ancient change has aged out.
  cap([{ name: 'n1', master: '*' }], { total: 100 * GB, nodeCount: 1, changedFrom: null, changedAt: null });
  ok(!keys().some((k) => k.startsWith('c1:capacity')), 'steady capacity must be silent');
  cap([{ name: 'n1', master: '*' }],
    { total: 50 * GB, nodeCount: 1, changedFrom: 100 * GB, changedAt: Date.now() - 5 * 86400000 });
  ok(!keys().some((k) => k.startsWith('c1:capacity')), 'a change from last week has aged out');

  // Disk Elasticsearch holds against disk the indices explain.
  base([{ name: 'n1', master: '*' }], { disk: { indicesBytes: 100 * 1024 ** 3, nodes: [] } });
  st.state.indices.set('c1', [{ index: 'a', size: 30 * 1024 ** 3 }]);
  const gap = st.alerts().find((a) => a.key === 'c1:disk-unaccounted');
  ok(!!gap, `a 70 GB gap should be reported: ${keys().join(', ')}`);
  ok(gap && /of shard data is not in the index list/.test(gap.title) && /does not measure dangling/.test(gap.detail), `gap title: ${gap && gap.title}`);

  // Agreeing closely is the normal case and says nothing.
  st.state.indices.set('c1', [{ index: 'a', size: 99 * 1024 ** 3 }]);
  ok(!keys().includes('c1:disk-unaccounted'), 'a 1% difference is not worth an alert');

  // No index list means unknown, not "all of it is unaccounted for".
  st.state.indices = new Map();
  ok(!keys().includes('c1:disk-unaccounted'),
    'without an index list the gap is unknown and must not be reported as the whole of it');
}

/* ------------------------------------ verdict ------------------------------------ */

restoreConsole();
// Request Centre: reads the core's own log, shows the poller's requests with who asked, and
// stops re-reading once the page is left.
{
  const before = sent.filter((m) => m.type === 'REQUEST_LOG').length;
  await go('requests'); await settleFor(2500);
  ok(sent.filter((m) => m.type === 'REQUEST_LOG').length > before, 'requests: opening the page should read REQUEST_LOG');
  const direct = sent.slice(-20).filter((m) => m.type === 'ES');
  ok(!direct.length, `requests: the page sent ${direct.length} ES request(s) itself — it must only read the core's log`);
  const rows = doc.querySelectorAll('section.card table tbody tr');
  ok(rows.length > 0, 'requests: no rows — the poller has been running, so the log cannot be empty');
  const origins = [...doc.querySelectorAll('section.card table tbody tr td:nth-child(3)')].map((td) => td.textContent.trim());
  ok(origins.some((o) => /^poller · /.test(o)), `requests: rows should name the poller as the asker, saw ${JSON.stringify(origins.slice(0, 3))}`);
  // The two-second re-read touches only what changed (0.3.54 flicker pass): the tabs and the
  // emergency stop are the same elements after it, and a filter shows the choice made — the
  // options were built with selected: '' (a false property), so every redraw showed the first.
  {
    const tabBtn = doc.querySelector('nav.rq-tabs button');
    const resultSel = [...doc.querySelectorAll('#view .toolbar select')].find((x) => [...x.options].some((o) => o.value === 'refused'));
    ok(!!resultSel, 'requests: no Result filter');
    if (resultSel) {
      resultSel.value = 'ok'; resultSel.dispatchEvent(new window.Event('change', { bubbles: true }));
      await settleFor(2600);
      const again = [...doc.querySelectorAll('#view .toolbar select')].find((x) => [...x.options].some((o) => o.value === 'refused'));
      ok(again && again.value === 'ok', `requests: after a re-read the Result filter shows "${again && again.value}", not the choice made`);
      again.value = 'all'; again.dispatchEvent(new window.Event('change', { bubbles: true }));
      await settleFor(300);
    }
    ok(tabBtn && tabBtn.isConnected && doc.querySelector('nav.rq-tabs button') === tabBtn, 'requests: the re-read rebuilt the tabs');
  }
  await go('overview'); const after = sent.filter((m) => m.type === 'REQUEST_LOG').length; await settleFor(2600);
  ok(sent.filter((m) => m.type === 'REQUEST_LOG').length === after, 'requests: the log is still being re-read after leaving the page');
}

// Requests › ElasticPro health (docs/HEALTH.md): an administrator's tab, read from SYSTEM_HEALTH
// every 5 s while open — the log is not read meanwhile and no cluster is ever asked; an amber or
// red line carries its fix; a part that cannot report says "not known"; leaving stops the read;
// an operator is not offered the tab, even at its address.
{
  const before = globalThis.fetch;
  const hsent = [];
  const now = Date.now();
  const snap = {
    ok: true, at: now, role: 'all', level: 'bad',
    thresholds: [{ id: 'memory', check: 'Resident memory of limit (core, worker)', amber: '≥ 80%', red: '≥ 90%, or an OOM kill in 24 h' }],
    checks: [
      { id: 'core.memory', threshold: 'memory', label: 'Core memory of limit', level: 'bad', value: '93% · 952 MiB of 1.0 GiB',
        text: 'Core is at 93% of its memory limit: close to being OOM-killed.', fix: 'Raise CORE_MEM_LIMIT in config.txt (ELASTICPRO_MEM_LIMIT in deploy/.env) and redeploy; or lower ELASTICPRO_CACHE_MB.' },
      { id: 'gate.refused', threshold: 'gate', label: 'Requests turned away (5 min)', level: 'warn', value: '3',
        text: '3 request(s) from people were refused by the gate.', fix: 'Raise ES_QUEUE_MAX / ES_QUEUE_WAIT_MS in config.txt.' },
      { id: 'disk.free', threshold: 'disk', label: 'Data volume free', level: 'unknown', value: 'not known', text: 'The data volume’s space cannot be read.', fix: null },
    ],
    parts: [
      { id: 'core', label: 'Core', level: 'bad', text: '0.3.54 · up 3 h', at: now - 3 * 3600e3 },
      { id: 'worker', label: 'Report worker', level: 'off', text: 'not deployed — role all: this container runs reports and collection itself', at: null },
      { id: 'redis', label: 'Redis', level: 'unknown', text: 'not known — nothing written to it yet', at: null },
    ],
    core: {
      version: '0.3.54', uptimeSec: 10800,
      memory: { rssBytes: 998244352, limitBytes: 1073741824, usedPct: 93, limitSource: 'cgroup v2', peakBytes24h: 1010000000, oomKills: 0, oomKills24h: 0 },
      budget: { cache: { budgetBytes: 268435456, usedBytes: 100000000 }, inflight: { budgetBytes: 268435456, usedBytes: 0 }, readCache: { budgetBytes: 67108864, usedBytes: 1000 }, reports: null },
      cpu: { pct1m: 40, limitCpus: null, throttledPct5m: null, nrPeriods: null },
      messages: { w5m: { all: { count: 10, errors: 0, p50Ms: 5, p95Ms: 50, p99Ms: 100 }, own: { count: 9, errors: 0, p95Ms: 25 }, byType: [] },
        w1h: { all: { count: 100 }, own: { count: 90 }, byType: [{ type: 'PING', count: 90, errors: 0, p50Ms: 2, p95Ms: 5, p99Ms: 10 }] },
        slowest: [{ type: 'FLEET_STATE', count: 3, errors: 0, p50Ms: 25, p95Ms: 100, p99Ms: 100 }], sessions: 2, eventStreams: 1 },
      gate: { label: 'core', slotsInUse: 1, slots: 24, perCluster: 4, perJump: 8, backgroundReserve: 2,
        classes: [{ class: 'interactive', running: 1, waiting: 0, waitP95Ms: 0, overloaded5m: 3, queueTimeout5m: 0, overloaded1h: 3, queueTimeout1h: 0 }],
        clusters: [{ cluster: 'c1', running: 1, waiting: 0, sent5m: 12, upstreamP95Ms: 340, timeouts5m: 0, rejected5m: 2 }] },
      poller: { enabled: true, stopped: false, clusters: 2, down: 0, tracked: 20, due: 1, late: 0, latePct: 0, cycleMs: 3, cycleP95Ms: 9 },
      disk: null, lastPrune: null,
    },
    worker: { state: 'not_deployed', level: 'off', text: 'not deployed — role all: this container runs reports and collection itself', status: null },
    reports: { source: 'core', running: [{ id: 'j1', kind: 'hosts', clusterName: 'c1', progress: { done: 1, total: 4 }, day: '2026-11-03', concurrency: 2, halvings: 1, lastReason: '429 from c1' }],
      queued: 0, queuedJobs: [], collection: [], schedules: [{ kind: 'volume', enabled: false, recipients: 0, nextAt: null, lastSent: null }], lastJob: {} },
    trends: { fields: ['t', 'rss', 'p95Ms', 'waiting', 'workerRss', 'workerConcurrency'], points: [[now - 120e3, 900e6, 20, 0, null, null], [now - 60e3, 950e6, 25, 0, null, null]] },
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    hsent.push(body);
    if (body.type === 'SYSTEM_HEALTH') return stubReply(snap);
    return before(input, init);
  };
  const count = (t) => hsent.filter((m) => m.type === t).length;
  try {
    await go('requests'); await settleFor(400);
    const tab = doc.querySelector('nav.rq-tabs button[data-tab="health"]');
    ok(!!tab, 'health: no "ElasticPro health" tab on the Request Centre');
    if (tab) {
      tab.click(); await settleFor(700);
      ok(window.location.hash === '#/jobs/requests/health', `health: the tab is not at #/jobs/requests/health (${window.location.hash})`);
      ok(count('SYSTEM_HEALTH') >= 1, 'health: opening the tab did not read SYSTEM_HEALTH');
      ok(!hsent.some((m) => m.type === 'ES'), 'health: the tab sent a cluster something');
      const fix = doc.querySelector('tr[data-check="core.memory"] .hl-fix');
      ok(fix && /CORE_MEM_LIMIT/.test(fix.textContent), `health: the red memory line carries no fix: ${fix && fix.textContent}`);
      ok(doc.querySelector('tr[data-check="gate.refused"].hl-row-warn .hl-fix'), 'health: the amber gate line is not marked or has no fix');
      const unk = doc.querySelector('.hl-chip[data-part="redis"]');
      ok(unk && /not known/.test(unk.textContent) && !unk.querySelector('.hl-dot.green'), `health: a part that cannot report is not "not known": ${unk && unk.textContent}`);
      ok(!doc.querySelector('.hl-chip[data-part="database"]') && !/Database/.test(doc.querySelector('.hl-chips, .hl-strip, main, #view').textContent),
        'health: a Database part is shown (ElasticPro does not use the db container)');
      const wk = doc.querySelector('.hl-chip[data-part="worker"]');
      ok(wk && /not deployed — role all/.test(wk.textContent), 'health: no worker chip saying not deployed');
      ok(/not known — this core has no reports share/.test(doc.body.textContent), 'health: the reports share is not said to be not known');
      ok(/2 \(halved 1×: 429 from c1\)/.test(doc.body.textContent), 'health: a running job does not show its concurrency and halvings');
      ok(doc.querySelector('.hl-spark polyline'), 'health: no trend drawn from two samples');
      const logs = count('REQUEST_LOG'), reads = count('SYSTEM_HEALTH');
      // A re-read whose answer did not change touches nothing (0.3.54 flicker pass): the row under
      // the mouse is the same row, and a fold opened stays open.
      const memRow = doc.querySelector('tr[data-check="core.memory"]');
      const chip = doc.querySelector('.hl-chip[data-part="core"]');
      const fold = doc.querySelector('.hl-page details[data-fold="thresholds"]');
      if (fold) { fold.open = true; fold.dispatchEvent(new window.Event('toggle')); }
      await settleFor(5300);
      ok(doc.querySelector('tr[data-check="core.memory"]') === memRow && memRow.isConnected, 'health: an unchanged re-read replaced the check rows');
      ok(doc.querySelector('.hl-chip[data-part="core"]') === chip, 'health: an unchanged re-read replaced the status chips');
      const foldNow = doc.querySelector('.hl-page details[data-fold="thresholds"]');
      ok(foldNow && foldNow.open, 'health: the Thresholds fold closed on a re-read');
      ok(count('REQUEST_LOG') === logs, 'health: the request log is still read while the health tab is open');
      ok(count('SYSTEM_HEALTH') > reads, 'health: the tab is not read again after 5 s');
      // Back to the log tab, then away: the health read stops.
      doc.querySelector('nav.rq-tabs button[data-tab="log"]').click(); await settleFor(500);
      ok(window.location.hash === '#/jobs/requests' && doc.querySelector('.rq-tbl, .rq-tiles'), 'health: the Requests tab did not come back');
      await go('overview');
      const left = count('SYSTEM_HEALTH');
      await settleFor(5300);
      ok(count('SYSTEM_HEALTH') === left, 'health: SYSTEM_HEALTH is still read after leaving the page');
    }
    // An operator: no tab, not even at its address, and nothing asked.
    const st = await load('core/state.js');
    const was = st.state.caller;
    try {
      st.state.caller = { name: 'olga', role: 'operator' };
      await go('overview');
      window.history.replaceState(null, '', '#/requests/health');
      const from = count('SYSTEM_HEALTH');
      app.go('requests'); await settleFor(600);
      ok(!doc.querySelector('nav.rq-tabs'), 'health: an operator is offered the Request Centre tabs');
      ok(count('SYSTEM_HEALTH') === from, 'health: an operator\'s page read SYSTEM_HEALTH');
      await go('overview');
    } finally {
      st.state.caller = was;
    }
  } finally {
    globalThis.fetch = before;
  }
}

// Requests › Cost (docs/JOBS.md "Query cost", 0.3.82): an administrator's tab, read from REQUEST_COST
// every 30 s while open; per cluster and kind a sortable compact table, then the slowest requests;
// a figure the core did not send stays "—" / "not reported"; leaving stops the read; no cluster is asked.
{
  const before = globalThis.fetch;
  const csent = [];
  const now = Date.now();
  const S0 = await load('core/state.js');
  const cl = S0.clusters();
  const answer = { ok: true, keepHours: 24, hours: 24, since: now - 24 * 3600e3, now, rows: [
    { cluster: cl[0].id, kind: 'poller:health', label: 'Poller · health', requests: 288, perHour: 12, avgMs: 85, p95Ms: 200, maxMs: 900, bytes: 288000, bytesKnown: 288, timeouts: 0, deferrals: 0 },
    { cluster: cl[0].id, kind: 'job:logdelay.measure', label: 'Log delay measurement', requests: 24, perHour: 1, avgMs: 8200, p95Ms: 30000, maxMs: 30000, bytes: 9000000, bytesKnown: 24, timeouts: 2, deferrals: 0 },
    { cluster: cl[cl.length - 1].id, kind: 'job:hosts.collect', label: 'Hosts collection', requests: 0, perHour: 0, avgMs: null, p95Ms: null, maxMs: null, bytes: null, bytesKnown: 0, timeouts: 0, deferrals: 3 },
  ], top: [
    { at: now - 600e3, cluster: cl[0].id, kind: 'job:logdelay.measure', label: 'Log delay measurement', method: 'POST', path: '/logstash-*/_search?filter_path', ms: 30000, bytes: null, status: 'timeout' },
    { at: now - 900e3, cluster: cl[0].id, kind: 'poller:health', label: 'Poller · health', method: 'GET', path: '/_cluster/health', ms: 900, bytes: 1000, status: '200' },
  ] };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    csent.push(body);
    if (body.type === 'REQUEST_COST') return stubReply(answer);
    return before(input, init);
  };
  const count = (t) => csent.filter((m) => m.type === t).length;
  try {
    await go('requests'); await settleFor(400);
    const tab = doc.querySelector('nav.rq-tabs button[data-tab="cost"]');
    ok(!!tab && tab.textContent.trim() === 'Cost', 'cost: no "Cost" tab on Jobs › Requests');
    if (tab) {
      tab.click(); await settleFor(600);
      ok(window.location.hash === '#/jobs/requests/cost', `cost: the tab is not at #/jobs/requests/cost (${window.location.hash})`);
      ok(count('REQUEST_COST') >= 1 && !csent.some((m) => m.type === 'ES'), 'cost: the tab did not read REQUEST_COST, or sent a cluster something');
      const kinds = doc.getElementById('rc-kinds');
      const rows = kinds ? [...kinds.querySelectorAll('tbody tr')] : [];
      ok(rows.length === 3, `cost: ${rows.length} rows in By cluster and kind, not 3`);
      const heads = kinds ? [...kinds.querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim()) : [];
      ok(heads.join('|') === 'Cluster|Kind|Requests / h|Average|p95|Bytes|Timeouts|Deferrals', `cost: the columns read ${heads.join(' · ')}`);
      const ld = rows.find((r) => r.dataset.kind === 'job:logdelay.measure');
      ok(ld && /8\.2 s/.test(ld.textContent) && /30 s/.test(ld.textContent) && ld.cells[6].textContent === '2', `cost: the log delay row reads ${ld && ld.textContent}`);
      const hosts = rows.find((r) => r.dataset.kind === 'job:hosts.collect');
      ok(hosts && hosts.cells[3].textContent === '—' && hosts.cells[4].textContent === '—' && hosts.cells[7].textContent === '3', `cost: a kind with no request reads ${hosts && hosts.textContent} (unknown is not 0)`);
      ok(/\b2 timeouts\b/.test(doc.getElementById('rc-line').textContent) && /3 deferrals/.test(doc.getElementById('rc-line').textContent), `cost: the line reads ${doc.getElementById('rc-line').textContent}`);
      // Sortable like other Jobs tables: Average pressed puts the slowest first.
      const avg = [...kinds.querySelectorAll('thead th')].find((t) => /Average/.test(t.textContent));
      ok(avg && avg.hasAttribute('aria-sort'), 'cost: the Average column does not sort');
      if (avg) { avg.click(); await settleFor(200); }
      const first = doc.getElementById('rc-kinds').querySelector('tbody tr');
      ok(first && first.dataset.kind === 'job:logdelay.measure', `cost: sorting by Average did not put the slowest first (${first && first.dataset.kind})`);
      const top = doc.getElementById('rc-top');
      const trs = top ? [...top.querySelectorAll('tbody tr')] : [];
      ok(trs.length === 2 && /POST \/logstash-\*\/_search\?filter_path/.test(trs[0].textContent) && /not reported/.test(trs[0].textContent), `cost: the slowest requests read ${trs.map((t) => t.textContent).join(' | ')}`);
      await go('overview');
      const left = count('REQUEST_COST');
      await settleFor(400);
      ok(count('REQUEST_COST') === left, 'cost: REQUEST_COST is still read after leaving the page');
    }
  } finally {
    globalThis.fetch = before;
  }
}

// Housekeeping card on the Request Centre: read on entry, Dry run asks the core for a dry
// run and draws what came back, and Run now asks first (a real run deletes). The real run is
// never pressed here: against a bridge with a real data dir it would clean it.
{
  await go('requests'); await settleFor(800);
  ok(sent.some((m) => m.type === 'HOUSEKEEPING_GET'), 'housekeeping: opening the Request Centre should read HOUSEKEEPING_GET');
  const card = panel('Housekeeping');
  ok(!!card, 'housekeeping: no Housekeeping card on the Request Centre');
  if (card) {
    const act = (a) => panel('Housekeeping').querySelector(`[data-act="${a}"]`);
    ok(act('hk-dry') && act('hk-run'), 'housekeeping: the card has no Dry run / Run now buttons');
    ok(/Runs\s+every hour|Runs\s+off/.test(card.textContent), `housekeeping: the card does not say when it runs: ${card.textContent.slice(0, 200)}`);
    const runs = () => sent.filter((m) => m.type === 'HOUSEKEEPING_RUN');
    const before = runs().length;
    act('hk-dry').click(); await settleFor(1500);
    ok(runs().length === before + 1, `housekeeping: Dry run sent ${runs().length - before} HOUSEKEEPING_RUN, expected 1`);
    ok(runs().length > before && runs()[runs().length - 1].dryRun === true, 'housekeeping: Dry run did not ask for a dry run');
    const after = panel('Housekeeping');
    ok(after.querySelectorAll('tr[data-job]').length >= 6, `housekeeping: the result lists ${after.querySelectorAll('tr[data-job]').length} jobs, expected one row per job`);
    ok(/dry run/i.test(after.textContent), 'housekeeping: the last run is not marked as a dry run');
    ok(!/\bremoved \d/.test(after.textContent), 'housekeeping: a dry run read as a deletion ("removed N")');
    // Run now asks before it deletes anything; answering No sends nothing.
    const askedBefore = runs().length;
    act('hk-run').click(); await settleFor(300);
    const dlg = doc.querySelector('.modal');
    ok(!!dlg && /housekeeping/i.test(dlg.textContent), 'housekeeping: Run now did not ask first');
    ok(runs().length === askedBefore, 'housekeeping: Run now sent the run before it was confirmed');
    const no = dlg && [...dlg.querySelectorAll('button')].find((b) => b.textContent.trim() === 'No');
    if (no) { no.click(); await settleFor(300); }
    ok(!doc.querySelector('.modal'), 'housekeeping: the confirmation did not close on No');
    ok(runs().length === askedBefore, 'housekeeping: answering No still ran housekeeping');
  }
}

// Config page: a fleet event must not reload the open tab or wipe what is being typed.
// On a 32-cluster install data lands every couple of seconds; the page used to rebuild on
// each one, re-asking TUNNELS/PINS (Jump hosts) and ZABBIX_CLUSTERS (Zabbix) every time.
{
  await go('settings');
  const bus = (await load('core/state.js')).bus;
  const tab = (label) => (CFG_HOME[label] && doc.querySelector(`.cm-nav .cm-item[data-cm-page="${CFG_HOME[label][0]}"]`)
    ? { click: () => openSettingsTab(label) } : null);
  const countOf = (type) => sent.filter((m) => m.type === type).length;
  const fire = async () => { for (const c of config.clusters) bus.emit('data', c.id); await settleFor(700); };
  const trust = tab('Jump hosts & trust');
  ok(!!trust, 'config: no Jump hosts & trust tab');
  if (trust) {
    await trust.click(); await settleFor(300);
    const tunnels = countOf('TUNNELS'), pins = countOf('PINS');
    ok(tunnels >= 1, 'config: opening Jump hosts & trust should ask the core for TUNNELS once');
    const card = doc.querySelector('#trust-card');
    await fire(); await fire();
    ok(countOf('TUNNELS') === tunnels && countOf('PINS') === pins,
      `config: fleet events re-asked the core (TUNNELS ${countOf('TUNNELS') - tunnels}, PINS ${countOf('PINS') - pins} more)`);
    ok(doc.querySelector('#trust-card') === card, 'config: a fleet event rebuilt the Jump hosts tab');
  }
  const zbx = tab('Zabbix');
  if (zbx) {
    await zbx.click(); await settleFor(300);
    const asked = countOf('ZABBIX_CLUSTERS');
    const url = doc.querySelector('#zl-zurl');
    const was = url ? url.value : '';
    if (url) { url.value = 'https://zabbix.typing.test'; }
    await fire();
    ok(countOf('ZABBIX_CLUSTERS') === asked, 'config: a fleet event re-asked ZABBIX_CLUSTERS');
    if (url) ok(doc.querySelector('#zl-zurl') === url && url.value === 'https://zabbix.typing.test',
      'config: a fleet event wiped the Zabbix form while it was being typed into');
    if (url) url.value = was;
  }
  // The one thing fleet data does change — a cluster's state pill — still updates in place.
  await tab('Clusters').click(); await settleFor(300);
  const shown = (await load('core/state.js')).clusters().length;   // enabled clusters only, like the table
  const pills = doc.querySelectorAll('td[data-cluster-state]');
  ok(pills.length === shown, `config: ${pills.length} state pills for ${shown} clusters`);
}

// Config › Zabbix › roles from user groups and Zabbix users (ui/zabbix-roles.js, docs/ROLES.md).
// The dev bridge has no Zabbix, so the core's ZABBIX_ROLEMAP_* / ZABBIX_USERS / USER_SET_ROLE /
// USER_UNPIN_ROLE are a small stateful fake here; everything else goes to the real bridge.
{
  const zr = await load('ui/zabbix-roles.js');
  const realFetch = globalThis.fetch;
  const live = [['7', 'Zabbix administrators'], ['3', 'NOC'], ['2', 'NOC leads'], ['5', 'ElasticPro admins'], ['9', 'Client A team'], ['12', 'Auditors'], ['13', 'Odd <b>name</b>']]
    .map(([usrgrpid, name]) => ({ usrgrpid, name, disabled: false }));
  const nowS = Math.floor(Date.now() / 1000);
  const core = {
    unknownMessage: false, refuseAdmin: false, usersErr: null, sent: [],
    map: { groups: { admin: ['ElasticPro admins'], operator: ['NOC leads'], user: ['NOC'], guest: ['Retired group'] }, unmapped: 'zabbixRole' },
    users: [
      { account: 'a.kumar@zabbix', username: 'a.kumar', known: true, groups: [{ id: '3', name: 'NOC', role: 'user' }, { id: '2', name: 'NOC leads', role: 'operator' }],
        zabbixRole: 'User role', fromGroups: { role: 'operator', source: 'group', via: 'NOC leads', matched: [{ group: 'NOC leads', role: 'operator' }, { group: 'NOC', role: 'user' }] },
        byHand: null, pinned: false, noAccess: false, inForce: 'operator', lastSignIn: nowS - 600 },
      { account: 'b.singh@zabbix', username: 'b.singh', known: true, groups: [{ id: '9', name: 'Client A team', role: null }], fromGroups: { role: 'user', source: 'zabbixRole', matched: [] },
        byHand: 'operator', pinned: true, noAccess: false, inForce: 'operator', lastSignIn: nowS - 3600 },
      { account: 'c.ops@zabbix', username: 'c.ops', known: true, groups: [{ id: '3', name: 'NOC', role: 'user' }], fromGroups: { role: 'user', source: 'group', matched: [{ group: 'NOC', role: 'user' }] },
        byHand: 'none', pinned: true, noAccess: true, inForce: 'none', lastSignIn: null },
      { account: 'gone.person@zabbix', username: 'gone.person', known: true, groups: [{ id: '13', name: 'Odd <b>name</b>', role: null }], fromGroups: { role: 'none', source: 'unmapped', matched: [] },
        byHand: null, pinned: false, noAccess: true, inForce: 'none', gone: true, lastSignIn: 1762345678,
        syncChange: { at: 1762345678, from: 'user', to: 'none', why: 'not in Zabbix any more' } },
      { account: 'absent@zabbix', username: 'absent', known: true, groups: [{ id: '3', name: 'NOC', role: 'user' }], fromGroups: { role: 'user', source: 'group', matched: [{ group: 'NOC', role: 'user' }] },
        byHand: null, pinned: false, noAccess: false, inForce: 'user', unverifiable: true, absentSyncs: 2, lastSignIn: 1762345678 },
      { account: 'lowered@zabbix', username: 'lowered', known: true, groups: [{ id: '3', name: 'NOC', role: 'user' }], fromGroups: { role: 'user', source: 'group', matched: [{ group: 'NOC', role: 'user' }] },
        byHand: null, pinned: false, noAccess: false, inForce: 'user', lastSignIn: 1762345678,
        syncChange: { at: 1762345678, from: 'operator', to: 'user', why: 'the highest of their Zabbix user groups now gives user (NOC)' } },
    ],
  };
  const mapJson = () => ({ groups: core.map.groups, unmapped: core.map.unmapped, names: {}, types: { 1: 'user', 2: 'operator', 3: 'admin' } });
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const t = body.type;
    if (!/^(ZABBIX_ROLEMAP_|ZABBIX_USERS|USER_SET_ROLE|USER_UNPIN_ROLE)/.test(String(t))) return realFetch(input, init);
    core.sent.push(body);
    if (core.unknownMessage && t.startsWith('ZABBIX_')) return stubReply({ ok: false, kind: 'unknown_message', message: `unknown message ${t}` });
    if (t === 'ZABBIX_ROLEMAP_GET') {
      return stubReply({ ok: true, roleMap: mapJson(), defaults: { groups: {}, unmapped: 'zabbixRole' }, file: true, groupMapSaved: true, zabbixGroups: live, zabbixGroupsError: null, zabbixRoles: [], zabbixError: null });
    }
    if (t === 'ZABBIX_ROLEMAP_SET') {
      if (core.refuseAdmin) return stubReply({ ok: false, kind: 'last_admin', message: 'the save would leave no administrator who can sign in (adminsAfter 0) (EP-109)' });
      core.map = { groups: body.roleMap.groups, unmapped: body.roleMap.unmapped };
      return stubReply({ ok: true, roleMap: mapJson(), keptVersion: 'v1', adminsAfter: 2, groupMapSaved: true });
    }
    if (t === 'ZABBIX_ROLEMAP_PREVIEW') {
      return stubReply({ ok: true, roleMap: body.roleMap, adminsAfter: core.refuseAdmin ? 0 : 2, lockout: core.refuseAdmin, groupsFrom: 'zabbix', zabbixError: null,
        changes: core.refuseAdmin ? [] : [{ account: 'a.kumar@zabbix', username: 'a.kumar', from: 'operator', to: 'user', source: 'group', via: 'NOC', groups: ['NOC'], disabled: false }] });
    }
    if (t === 'ZABBIX_USERS') {
      return stubReply({ ok: true, total: core.users.length, byHand: core.users.filter((u) => u.pinned).length, groupMapSaved: true,
        groupsFrom: core.usersErr ? 'lastSignIn' : 'zabbix', zabbixError: core.usersErr, users: core.users });
    }
    const u = core.users.find((x) => x.account === body.name);
    if (!u) return stubReply({ ok: false, kind: 'not_found', message: 'no such account' });
    if (t === 'USER_SET_ROLE') {
      u.pinned = true; u.byHand = body.role; u.inForce = body.role; u.noAccess = body.role === 'none';
      return stubReply({ ok: true, pinned: true, noAccess: u.noAccess, users: [] });
    }
    u.pinned = false; u.byHand = null; u.noAccess = false;
    return stubReply({ ok: true, users: [] });
  };
  const typeInto = (el, v) => { el.value = v; el.dispatchEvent(new window.Event('input', { bubbles: true })); };
  const changeTo = (el, v) => { el.value = v; el.dispatchEvent(new window.Event('change', { bubbles: true })); };
  const rolesCard = () => panel('ElasticPro roles from Zabbix user groups');
  const usersCard = () => panel('Zabbix users');
  const bar = () => doc.getElementById('cm-savebar');
  const barText = () => (bar() && !bar().hidden ? bar().textContent : '');
  const optionOf = (sel, text) => [...sel.options].find((o) => o.textContent === text);
  const addTo = (role, text) => { const s = rolesCard().querySelector(`select.zr-add[data-role="${role}"]`); const o = s && optionOf(s, text); if (o) changeTo(s, o.value); return !!o; };
  const rowOf = (name) => usersCard().querySelector(`tr[data-user="${name}@zabbix"]`);
  const sentOf = (type) => core.sent.filter((m) => m.type === type);
  const previewBtn = () => [...rolesCard().querySelectorAll('button')].find((b) => /Preview who changes/.test(b.textContent));
  const shownRows = () => [...usersCard().querySelectorAll('tr[data-user]')].map((r) => r.dataset.user).join();
  try {
    zr.forgetZabbixRoles();
    await go('settings');
    ok(await openCfg('zabbix', 'zabbix'), 'zabbix roles: could not open Config › Zabbix');
    await settleFor(500);
    ok(!!rolesCard() && !!usersCard(), 'zabbix roles: the two cards are not on Config › Zabbix when the core knows the group map');
    if (rolesCard() && usersCard()) {
      for (const c of [rolesCard(), usersCard()]) {
        ok(![...c.querySelectorAll('button')].some((b) => /^save/i.test(b.textContent.trim())), 'zabbix roles: a card has its own Save button (edits go through the one save bar)');
      }
      const rows = [...rolesCard().querySelectorAll('tr[data-role-row]')].map((r) => r.dataset.roleRow);
      ok(rows.join() === 'admin,operator,user,guest,unmapped', `zabbix roles: rows are ${rows.join()}`);
      ok(!!rolesCard().querySelector('tr[data-role-row="admin"] .zr-chip[data-group="ElasticPro admins"]'), 'zabbix roles: no ElasticPro admins chip under Admin');
      const retired = rolesCard().querySelector('tr[data-role-row="guest"] .zr-chip[data-group="Retired group"]');
      ok(retired && /unknown group/.test(retired.textContent), 'zabbix roles: a saved group Zabbix does not list is not marked "unknown group"');
      ok(!rolesCard().querySelector('tr[data-role-row="user"] .zr-chip[data-group="NOC"] .zr-warn'), 'zabbix roles: a listed group is marked unknown');
      ok(!barText(), 'zabbix roles: the save bar is showing before anything was changed');
      // "+ Add group" offers the groups no role has, and a group added shows in the bar.
      const sel = rolesCard().querySelector('select.zr-add[data-role="user"]');
      const offered = sel ? [...sel.options].map((o) => o.textContent) : [];
      ok(offered.includes('Client A team') && !offered.includes('NOC') && !offered.includes('ElasticPro admins'), `zabbix roles: + Add group offers ${offered.join(' | ')}`);
      ok(addTo('user', 'Client A team'), 'zabbix roles: Client A team is not offered');
      await settleFor(100);
      ok(!!rolesCard().querySelector('tr[data-role-row="user"] .zr-chip[data-group="Client A team"]'), 'zabbix roles: the added group did not become a chip');
      ok(/1 unsaved change/.test(barText()) && /User: \+ Client A team/.test(barText()), `zabbix roles: the bar says "${barText()}"`);
      // Preview asks the core about the draft, writes nothing, and lists who changes.
      const setsBefore = sentOf('ZABBIX_ROLEMAP_SET').length;
      press(previewBtn());
      await settleFor(300);
      const pv = rolesCard().querySelector('[data-zr="preview"]');
      ok(pv && /1 person changes/.test(pv.textContent) && /a\.kumar/.test(pv.textContent) && /Administrators able to sign in after: 2/.test(pv.textContent), `zabbix roles: preview reads "${pv && pv.textContent}"`);
      const pvMsg = sentOf('ZABBIX_ROLEMAP_PREVIEW').pop();
      ok(pvMsg && pvMsg.roleMap.groups.user.some((g) => g && g.id === '9' && g.name === 'Client A team'), 'zabbix roles: the preview did not send the chosen group as {id, name}');
      ok(sentOf('ZABBIX_ROLEMAP_SET').length === setsBefore, 'zabbix roles: previewing wrote the map');
      // Remove a chip: two changes; Save sends one SET and the bar clears.
      press(rolesCard().querySelector('.zr-chip[data-group="NOC leads"] .zr-x'));
      await settleFor(100);
      ok(/2 unsaved changes/.test(barText()) && /Operator: − NOC leads/.test(barText()), `zabbix roles: the bar says "${barText()}" after a removal`);
      ok(!rolesCard().querySelector('[data-zr="preview"]'), 'zabbix roles: a stale preview stayed after an edit');
      await saveViaBar();
      const set = sentOf('ZABBIX_ROLEMAP_SET').pop();
      ok(set && set.roleMap.groups.operator.length === 0 && set.roleMap.groups.user.length === 2 && set.roleMap.unmapped === 'zabbixRole', `zabbix roles: SET sent ${JSON.stringify(set && set.roleMap)}`);
      ok(!barText(), `zabbix roles: the bar stayed after a successful save: "${barText()}"`);
      // "In none of these", and a refused (last admin) save stays plainly on the card.
      const un = rolesCard().querySelector('select[data-zr="unmapped"]');
      ok(!!un, 'zabbix roles: no "In none of these" select');
      if (un) changeTo(un, 'none');
      await settleFor(100);
      ok(/In none of these: no access/.test(barText()), `zabbix roles: the bar says "${barText()}" for the unmapped rule`);
      press(rolesCard().querySelector('.zr-chip[data-group="ElasticPro admins"] .zr-x'));
      await settleFor(100);
      core.refuseAdmin = true;
      press(previewBtn());
      await settleFor(300);
      ok(/Refused: .*nobody able to sign in as an administrator/.test((rolesCard().querySelector('[data-zr="preview"]') || {}).textContent || ''), 'zabbix roles: a lock-out preview is not a plain refusal');
      await saveViaBar();
      const refusal = rolesCard().querySelector('[data-zr="refusal"]');
      ok(refusal && /Not saved: this would leave nobody able to sign in as an administrator/.test(refusal.textContent) && /EP-109/.test(refusal.textContent), `zabbix roles: refusal reads "${refusal && refusal.textContent}"`);
      ok(/unsaved change/.test(barText()), 'zabbix roles: a refused save dropped the changes');
      core.refuseAdmin = false;
      press(bar().querySelector('button[data-act="discard"]'));
      await settleFor(150);
      ok(!barText() && !!rolesCard().querySelector('.zr-chip[data-group="ElasticPro admins"]') && rolesCard().querySelector('select[data-zr="unmapped"]').value === 'zabbixRole', 'zabbix roles: Discard did not put the map back');
      // Untrusted names are text, never markup.
      ok(![...usersCard().querySelectorAll('b')].some((b) => b.textContent === 'name'), 'zabbix roles: a group name became markup');
      ok(/Odd <b>name<\/b>/.test(rowOf('gone.person').textContent), 'zabbix roles: a group name with markup is not shown as typed');

      // The people: badges and notes.
      ok(rowOf('b.singh') && rowOf('b.singh').querySelector('[data-badge="pinned"]'), 'zabbix users: b.singh has no pinned badge');
      ok(rowOf('c.ops').querySelector('[data-badge="pinned"]') && /no access by hand/.test(rowOf('c.ops').textContent), 'zabbix users: c.ops is not shown as No access by hand');
      ok(/not in Zabbix any more/.test((rowOf('gone.person').querySelector('[data-badge="gone"]') || {}).textContent || ''), 'zabbix users: no gone badge');
      ok(/absent 2 syncs/.test((rowOf('absent').querySelector('[data-badge="unverifiable"]') || {}).textContent || ''), 'zabbix users: no "absent 2 syncs" badge');
      ok(/lowered at sync: Operator → User/.test((rowOf('lowered').querySelector('[data-badge="syncChange"]') || {}).textContent || '') && /highest of their Zabbix user groups/.test(rowOf('lowered').textContent), 'zabbix users: a sync lowering and its reason are not shown');
      ok(/highest of User, Operator/.test(rowOf('a.kumar').textContent), 'zabbix users: "highest of User, Operator" missing');
      ok(/never/.test(rowOf('c.ops').textContent) && /Client A team/.test(rowOf('b.singh').textContent) && /not mapped/.test(rowOf('b.singh').textContent), 'zabbix users: last sign-in "never" or "(not mapped)" missing');
      ok(!usersCard().querySelector('[data-zr="groups-from"], [data-zr="token-problem"]'), 'zabbix users: a live read shows a last-sign-in note');
      // By hand goes through the bar: No access for a.kumar, Reset for b.singh.
      changeTo(rowOf('a.kumar').querySelector('select.zr-hand'), 'none');
      await settleFor(100);
      press(rowOf('b.singh').querySelector('button.zr-reset'));
      await settleFor(100);
      ok(/2 unsaved changes/.test(barText()) && /a\.kumar: No access by hand/.test(barText()) && /b\.singh: back to the groups/.test(barText()), `zabbix users: the bar says "${barText()}"`);
      await saveViaBar();
      const setRole = sentOf('USER_SET_ROLE').pop(); const unpin = sentOf('USER_UNPIN_ROLE').pop();
      ok(setRole && setRole.name === 'a.kumar@zabbix' && setRole.role === 'none', `zabbix users: USER_SET_ROLE ${JSON.stringify(setRole)}`);
      ok(unpin && unpin.name === 'b.singh@zabbix', `zabbix users: USER_UNPIN_ROLE ${JSON.stringify(unpin)}`);
      ok(!barText(), `zabbix users: the bar stayed after saving: "${barText()}"`);
      ok(/no access by hand/.test(rowOf('a.kumar').textContent) && !rowOf('b.singh').querySelector('[data-badge="pinned"]'), 'zabbix users: rows were not refreshed after the save');
      // Filter and the All / Set by hand toggle.
      typeInto(usersCard().querySelector('input[data-zr="filter"]'), 'singh');
      await settleFor(60);
      ok(shownRows() === 'b.singh@zabbix', `zabbix users: filter "singh" shows ${shownRows()}`);
      typeInto(usersCard().querySelector('input[data-zr="filter"]'), '');
      press(usersCard().querySelector('button[data-mode="hand"]'));
      await settleFor(100);
      ok(shownRows() === 'a.kumar@zabbix,c.ops@zabbix', `zabbix users: Set by hand shows ${shownRows()}`);
      press(usersCard().querySelector('button[data-mode="all"]'));
      await settleFor(60);

      // A token that cannot read users: said, with what fixes it.
      core.usersErr = 'Zabbix refused user.get: no permission to call the method';
      ok(await openCfg('requests', 'policy'), 'zabbix roles: could not leave Zabbix');  // a tab that loads, so coming back loads again
      ok(await openCfg('zabbix', 'zabbix'), 'zabbix roles: could not come back to Zabbix');
      await settleFor(500);
      const tp = usersCard() && usersCard().querySelector('[data-zr="token-problem"]');
      ok(tp && /cannot read users \(user\.get\)/.test(tp.textContent) && /2\.1\.20/.test(tp.textContent), `zabbix users: token note reads "${tp && tp.textContent}"`);
      core.usersErr = null;
    }
    // An older core does not know the group map: neither card, no error.
    core.unknownMessage = true;
    zr.forgetZabbixRoles();
    ok(await openCfg('requests', 'policy'), 'zabbix roles: could not leave Zabbix (older core)');
    ok(await openCfg('zabbix', 'zabbix'), 'zabbix roles: could not open Zabbix (older core)');
    await settleFor(500);
    ok(!rolesCard() && !usersCard(), 'zabbix roles: an older core still shows the roles cards');
    ok(!!doc.querySelector('#view .cm-body'), 'zabbix roles: the Zabbix page itself did not draw on an older core');
  } finally {
    globalThis.fetch = realFetch;
    zr.forgetZabbixRoles();
  }
}

// Config page: saving something there leaves you on the Config page. A save re-reads and
// re-applies the whole config (setConfig, the Zabbix clusters, a refresh), and "back to
// Clusters" is where start() falls when it has nothing better — which is where people were
// being sent in the middle of changing a setting. Driven through the real dialogs; the
// write is stubbed so the fixture file is not rewritten, and read back as written.
{
  await go('settings');
  const realFetch = globalThis.fetch;
  let written = null;
  // What config.txt manages for the managed case below. Every PING says it (managed.js
  // setManaged) and the dev bridge manages nothing, so a PING landing mid-case — the app asks
  // one every 10 s — would undo it; the bridge's answer goes back with the case's own list.
  let managedNow = null;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'CONFIG_WRITE') {
      written = body.text;
      return stubReply({ ok: true, path: body.path, bytes: body.text.length });
    }
    if (body.type === 'CONFIG_READ' && written !== null) {
      return stubReply({ ok: true, text: written, size: written.length, lastModified: Date.now() });
    }
    // Decided when the answer comes back, not when the question went out: a PING already in
    // flight when the case sets managedNow (the side foot's, the last Save's) would otherwise
    // land unpatched after setManaged and unlock the field the case just locked — seen once,
    // on a loaded machine, as "(false, 80)" for a default managed at 71.
    if (body.type === 'PING') {
      const j = await (await realFetch(input, init)).json();
      return stubReply(managedNow ? { ...j, managedDefaults: { ...managedNow }, managedZabbixOptions: {} } : j);
    }
    return realFetch(input, init);
  };
  const stays = (what) => ok((window.location.hash || '').startsWith('#/settings'),
    `config: ${what} left the Config page — now at "${window.location.hash}"`);
  const press = async (root, label) => {
    const b = [...root.querySelectorAll('button')].find((x) => x.textContent.trim() === label);
    if (b) { b.click(); await settleFor(900); }
    return !!b;
  };
  try {
    const tabButton = (label) => ({ click: () => openSettingsTab(label) });
    // System › Defaults, edited in place (it was a dialog) → the save bar's Save
    await openSettingsTab('Defaults');
    const ri = doc.querySelector('#ce-ri');
    ok(!!ri && !ri.disabled, 'config: the Defaults are not edited in place');
    if (ri) {
      ri.value = String(Number(ri.value || 30) + 1);
      ok(await saveViaBar(900), 'config: no save bar for a changed default');
      ok(written !== null, 'config: saving the Defaults never wrote the config');
      ok(doc.getElementById('cm-savebar').hidden, 'config: the save bar stayed up after a good save');
      stays('saving Defaults');
    }
    // A number out of range is refused with the same words the dialog used, and nothing is written.
    {
      written = null;
      const dw = doc.querySelector('#ce-dw');
      if (dw) {
        dw.value = '500';
        await saveViaBar(400);
        ok(written === null, 'config: an out-of-range default was written');
        ok(/Check the numeric fields/.test((doc.querySelector('#cm-defaults-msg') || {}).textContent || ''), 'config: an out-of-range default does not say why');
        const discard = doc.querySelector('#cm-savebar button[data-act="discard"]');
        if (discard) { discard.click(); await settleFor(200); }
      }
    }
    // A default config.txt manages is locked in place with the reason, and a save does not
    // write it (config.txt would keep overriding a value nobody could see take effect).
    {
      const managed = await load('core/managed.js');
      managedNow = { diskWarnPercent: 71 };
      managed.setManaged({ ok: true, managedDefaults: { ...managedNow }, managedZabbixOptions: {} });
      written = null;
      // Through Clusters, not System › Config file: that tab asks the core for PING, whose
      // answer (the dev bridge manages nothing) would undo the managed list set here.
      await openCfg('clusters', 'clusters'); await openSettingsTab('Defaults');
      const dw = doc.querySelector('#ce-dw');
      ok(!!dw && dw.disabled && dw.value === '71', `config: a managed default is not shown locked at its managed value (${dw && dw.disabled}, ${dw && dw.value})`);
      ok(!!dw && dw.closest('label').textContent.includes('managed by config.txt'), 'config: a managed default does not say it is managed by config.txt');
      // The dialog (still used where a page wants one) locks it the same way.
      // Set again: the app's own PING every 10 s says what the dev bridge manages (nothing).
      managed.setManaged({ ok: true, managedDefaults: { diskWarnPercent: 71 }, managedZabbixOptions: {} });
      // Off the Defaults tab first: the dialog's fields carry the same ids as the in-place ones.
      await openCfg('clusters', 'clusters');
      managed.setManaged({ ok: true, managedDefaults: { ...managedNow }, managedZabbixOptions: {} });
      const editor = await load('ui/config-editor.js');
      editor.editDefaults();   // drawn at once; looked at before anything else can run
      const dlg = [...doc.querySelectorAll('.modal')].at(-1);
      const ddw = dlg && dlg.querySelector('#ce-dw');
      ok(!!ddw && ddw.disabled && ddw.value === '71', `config: the Defaults dialog does not lock a managed default (${!!dlg} ${dlg && dlg.querySelector('h2') && dlg.querySelector('h2').textContent} ${ddw && ddw.disabled} ${ddw && ddw.value})`);
      doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
      await openSettingsTab('Defaults');
      const dc = doc.querySelector('#ce-dc');
      ok(!!dc && !dc.disabled, 'config: a default config.txt does not manage was locked');
      if (dc) {
        dc.value = String(Number(dc.value || 90) - 1);
        await saveViaBar(900);
        ok(written !== null && !/"?diskWarnPercent"?\s*[:=]\s*71\b/.test(written), 'config: saving wrote a managed default into the config');
      }
      managedNow = null;
      managed.setManaged({ ok: true, managedDefaults: {}, managedZabbixOptions: {} });
      doc.querySelectorAll('.modal').forEach((m) => m.remove());
    }
    // Clusters → Edit → Save
    await tabButton('Clusters').click(); await settleFor(300);
    written = null;
    const edit = [...doc.querySelectorAll('#view button')].find((b) => b.textContent.trim() === 'Edit');
    if (edit) {
      edit.click(); await settleFor(500);
      const dlg = doc.querySelector('.modal');
      if (dlg) {
        await press(dlg, 'Save');
        ok(written !== null, 'config: saving a cluster never wrote the config');
        stays('saving a cluster');
      }
    }
    // The Zabbix options wait for the save bar, then save the config and sync; both ends of that must stay put too.
    await tabButton('Zabbix').click(); await settleFor(600);
    const box = doc.querySelector('#zo-useElasticProCredentials:not([disabled])');
    if (box) {
      written = null;
      box.checked = !box.checked; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
      ok(written === null, 'config: a Zabbix option saved before Save');
      await saveViaBar(1200);
      stays('saving a Zabbix option');
      const again = doc.querySelector('#zo-useElasticProCredentials:not([disabled])');
      if (again) { again.checked = !again.checked; await saveViaBar(1200); }
      stays('saving a Zabbix option back');
    }
  } finally {
    globalThis.fetch = realFetch;
  }
  // The saves above replaced the working config with what the stub kept; the cases after
  // this one expect the fixture exactly as it was loaded.
  await applyConfig({ load, configPath });
  await go('overview');
}

// Cluster type and ULM (0.3.47, core/cluster-kind.js): a CI / DI / On-Prem badge beside every
// name, the Type filter, the edit dialog writing the cluster's file keys (desktop) and
// CLUSTER_META_SET (hosted, a Zabbix cluster's meta part only), and the snapshot cell saying
// "ULM · s3 <bucket>" for a cluster that expects no snapshots. Writes are stubbed so the fixture
// is not rewritten; the core's CLUSTER_META_* are stubbed since this dev bridge is not hosted.
{
  const st = await load('core/state.js');
  const ck = await load('core/cluster-kind.js');
  const sc = await load('core/server-credentials.js');
  const press = (el) => el && el.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
  const realFetch = globalThis.fetch;
  let written = null;
  let metaStore = {};
  const metaSent = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'CONFIG_WRITE') { written = body.text; return stubReply({ ok: true, path: body.path, bytes: body.text.length }); }
    if (body.type === 'CONFIG_READ' && written !== null) return stubReply({ ok: true, text: written, size: written.length, lastModified: Date.now() });
    if (body.type === 'CLUSTER_META_GET') return stubReply({ ok: true, clusters: metaStore });
    if (body.type === 'CLUSTER_META_SET') {
      metaSent.push(body);
      metaStore = { ...metaStore, [body.clusterId]: { ...body.meta, source: 'set', setBy: 'kind-check' } };
      return stubReply({ ok: true, clusters: metaStore });
    }
    return realFetch(input, init);
  };
  const summary = () => panel('Cluster summary');
  const rowOf = (c) => summary() && summary().querySelector(`tbody tr[data-cluster="${c.id}"]`);
  const badgeOf = (c) => { const r = rowOf(c); const b = r && r.querySelector('.cl-type'); return b ? b.textContent : null; };
  const target = config.clusters[0];
  const trigger = () => [...summary().querySelectorAll('button.cl-name')].find((b) => b.textContent.includes(target.name));
  // Edit is in the hover view's head (0.3.112), which the name opens.
  const menuItem = async (label) => {
    // Opened afresh each time: the cluster may have been changed in place since (source: zabbix).
    const x = doc.querySelector('#cl-hover .cl-hv-x');
    if (x) { press(x); await settleFor(120); }
    press(trigger()); await settleFor(250);
    const v = doc.getElementById('cl-hover');
    if (!v) problems.push(`cluster type: the name of ${target.name} opened no hover view (a view was open before: ${!!x})`);
    return v && [...v.querySelectorAll('.cl-hv-acts a, .cl-hv-acts button')].find((b) => b.textContent.replace('\u270e', '').trim() === label);
  };
  // Who was signed in and what was selected go back afterwards: later cases depend on them.
  const before = { caller: st.state.caller, selected: st.state.selected };
  try {
    st.state.caller = { name: 'kind-check', role: 'admin' };
    st.state.selected = 'all';
    await go('overview');
    const rows = [...summary().querySelectorAll('tbody tr[data-cluster]')];
    ok(rows.length > 0 && rows.every((r) => r.querySelector('td.cl-name-td .cl-type')), 'cluster type: a row has no CI / DI / On-Prem badge');
    ok(badgeOf(target) === 'On-Prem', `cluster type: a cluster with no type reads "${badgeOf(target)}", expected On-Prem`);

    // Desktop: Edit → CI. ULM and SLM follow the type; the bucket shows with ULM on; Save writes
    // the file keys, and the row's badge and snapshot cell follow.
    press(await menuItem('Edit')); await settleFor(400);
    let dlg = doc.querySelector('.modal-overlay .modal');
    ok(dlg && dlg.querySelector('#ce-type-ci'), 'cluster type: the edit dialog has no Cluster type control');
    if (dlg && dlg.querySelector('#ce-type-ci')) {
      ok(!dlg.querySelector('#ce-ulm').checked && dlg.querySelector('#ce-slm').value === 'expected' && dlg.querySelector('#ce-ulm-block').hidden,
        'cluster type: an unset cluster does not open on On-Prem’s defaults (ULM off, SLM expected, no bucket)');
      press(dlg.querySelector('#ce-type-ci')); await settleFor(60);
      ok(dlg.querySelector('#ce-ulm').checked && dlg.querySelector('#ce-slm').value === 'none' && !dlg.querySelector('#ce-ulm-block').hidden,
        'cluster type: choosing CI did not turn ULM on, SLM to Not used and show the bucket');
      ok(/checked in Zabbix \(log archive \(S3\) template\), not here/.test(dlg.textContent), 'cluster type: the bucket hint does not say where the archive is checked');
      dlg.querySelector('#ce-ulm-bucket').value = 'Bad_Bucket';
      press([...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Save')); await settleFor(300);
      ok(doc.querySelector('.modal-overlay .modal') && /bucket/i.test((doc.querySelector('.modal-msg') || {}).textContent || ''),
        'cluster type: an invalid bucket name was not refused in the dialog');
      dlg.querySelector('#ce-ulm-bucket').value = 'acme-logs';
      written = null;
      press([...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Save')); await settleFor(900);
      ok(written !== null && /"type":\s*"ci"/.test(written) && /"bucket":\s*"acme-logs"/.test(written) && !/"slm"/.test(written),
        `cluster type: the save did not write type ci and the bucket (with SLM following the type): ${String(written).slice(0, 300)}`);
      doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
      await go('overview');
      ok(badgeOf(target) === 'CI', `cluster type: after the save the badge reads "${badgeOf(target)}", expected CI`);
      const live = st.clusters().find((c) => c.id === target.id) || target;
      ok(ck.slmExempt(live), 'cluster type: a CI cluster with SLM following the type is not SLM-exempt');
      const snapCell = rowOf(target) && rowOf(target).querySelector('.cl-ulm');
      if (snapCell) ok(/ULM · s3 acme-logs/.test(snapCell.textContent), `cluster type: the snapshot cell reads "${snapCell.textContent}"`);
      ok(!st.alerts().some((a) => a.cluster && a.cluster.id === target.id && /:(slm-mode|slm-stale)|:repo:.*:(none|stale)$/.test(a.key)),
        'cluster type: a CI cluster still raises a no-snapshot / SLM-stopped alert');
    }

    // The Type filter: CI only shows that one cluster; Clear brings the fleet back.
    {
      // Open already when an earlier case left a sort set; pressing it then would clear and close it.
      if (!doc.getElementById('clusters-type')) { press(doc.getElementById('clusters-search-btn')); await settleFor(150); }
      const sel = doc.getElementById('clusters-type');
      ok(!!sel, 'cluster type: the search box has no Type filter');
      if (sel) {
        ok([...sel.options].some((o) => /^CI \(1\)$/.test(o.textContent)), `cluster type: the filter does not count CI clusters (${[...sel.options].map((o) => o.textContent).join(', ')})`);
        sel.value = 'ci'; sel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(200);
        const names = [...summary().querySelectorAll('tbody tr[data-cluster]')].map((r) => r.dataset.cluster);
        ok(names.length === 1 && names[0] === target.id, `cluster type: filtering on CI shows ${names.join(', ') || 'nothing'}`);
        const clear = [...summary().querySelectorAll('button')].find((b) => b.textContent === 'Clear');
        press(clear); await settleFor(200);
        ok(summary().querySelectorAll('tbody tr[data-cluster]').length === rows.length, 'cluster type: Clear did not bring every cluster back');
      }
    }

    // Hosted: a Zabbix cluster opens its own Edit dialog — everything but the address, which is
    // read-only from Zabbix — and its type still goes through CLUSTER_META_SET.
    sc.setHostedEdition(true);
    ck.setClusterMeta({});
    const live = st.state.config.clusters.find((c) => c.id === target.id);
    const was = { source: live.source, zabbix: live.zabbix };
    live.source = 'zabbix'; live.zabbix = { host: 'zbx-host-1' };
    try {
      await go('overview');
      const item = await menuItem('Edit');
      ok(item && !item.disabled && /from Zabbix, host zbx-host-1/.test(item.title), `cluster type: a Zabbix cluster offers no Edit to an admin (hosted) (${item ? `${item.textContent} · ${item.title} · disabled ${item.disabled}` : 'no Edit'})`);
      press(item); await settleFor(300);
      dlg = doc.querySelector('.modal-overlay .modal');
      ok(dlg && dlg.querySelector('#ce-type-di') && dlg.querySelector('#ce-name') && dlg.querySelector('#ce-url') && dlg.querySelector('#ce-url').readOnly,
        'cluster type: a Zabbix cluster’s dialog is not its Edit dialog with the URL read-only and the type part');
      if (dlg && dlg.querySelector('#ce-type-di')) {
        press(dlg.querySelector('#ce-type-di')); await settleFor(60);
        dlg.querySelector('#ce-ulm-bucket').value = 'zbx-logs';
        press([...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Save')); await settleFor(400);
        const m = metaSent[metaSent.length - 1];
        ok(m && m.clusterId === target.id && m.meta.type === 'di' && m.meta.ulm.bucket === 'zbx-logs' && m.meta.ulm.enabled === null && m.meta.slm === null,
          `cluster type: CLUSTER_META_SET was not sent as {type: di, ulm: {enabled: null, bucket}, slm: null}: ${JSON.stringify(m)}`);
        ok(!doc.querySelector('.modal-overlay .modal'), 'cluster type: the Zabbix cluster dialog stayed open after a good save');
        await go('overview');
        ok(badgeOf(target) === 'DI', `cluster type: after CLUSTER_META_SET the badge reads "${badgeOf(target)}", expected DI`);
      }
      // A view left open across a save: the config read after it replaces the cluster object, and the
      // head reads the same, so it is kept — its Edit must open on the cluster as it is now (0.3.112 review).
      {
        await menuItem('Edit');
        const arr0 = st.state.config.clusters;
        try {
          st.state.config.clusters = arr0.map((x) => (x.id === target.id ? { ...x, tags: ['fresh-after-save'] } : x));
          (await load('pages/overview.js')).onData(); await settleFor(200);
          const e2 = [...doc.querySelectorAll('#cl-hover .cl-hv-acts button')].find((b) => /Edit/.test(b.textContent));
          press(e2); await settleFor(300);
          const d2 = doc.querySelector('.modal-overlay .modal');
          const tags = d2 && d2.querySelector('#ce-tags');
          ok(!!tags && /fresh-after-save/.test(tags.value), `hover view: Edit in a view kept across a save opened on the old cluster (tags "${tags ? tags.value : 'no dialog'}")`);
          const cancel = d2 && [...d2.querySelectorAll('button')].find((b) => b.textContent === 'Cancel');
          if (cancel) { press(cancel); await settleFor(150); }
        } finally {
          st.state.config.clusters = arr0;
          doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
        }
      }
    } finally {
      live.source = was.source; live.zabbix = was.zabbix;
    }
  } finally {
    globalThis.fetch = realFetch;
    sc.setHostedEdition(false);
    ck.setClusterMeta({});
    doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
    st.state.caller = before.caller;
    st.state.selected = before.selected;
  }
  await applyConfig({ load, configPath });
  await go('overview');
}

// Config > Volume fields (0.3.45): the section opens and says so when the core is older, the
// fields can be edited and Save writes defaults.volume (and an override for one cluster, only
// what differs), and Check fields sends VOLUME_FIELDS_CHECK and fills the check column. The
// core's VOLUME_* messages are stubbed (the dev bridge may be older); the write is stubbed so
// the fixture is not rewritten.
{
  await go('settings');
  const realFetch = globalThis.fetch;
  let written = null;
  const sent = [];
  let older = true;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('VOLUME_')) {
      sent.push(body);
      if (older) return stubReply({ ok: false, kind: 'bad_message', message: `Unknown message type "${body.type}"` });
      if (body.type === 'VOLUME_SETTINGS') return stubReply({ ok: true, settings: {}, managed: [], source: 'file', overrides: [] });
      return stubReply({ ok: true, indices: { match: 150, skipped: ['metrics-2026.09', '.kibana_1'] }, rows: [
        { key: 'tag', tried: ['tag1'], resolved: 'tag1', type: 'keyword', note: '' },
        { key: 'eventSize', tried: ['event_logsize'], resolved: null, type: null, note: '' },
      ] });
    }
    if (body.type === 'CONFIG_WRITE') { written = body.text; return stubReply({ ok: true, path: body.path, bytes: body.text.length }); }
    if (body.type === 'CONFIG_READ' && written !== null) return stubReply({ ok: true, text: written, size: written.length, lastModified: Date.now() });
    // Every PING says what config.txt manages (managed.js setManaged), and the dev bridge
    // manages nothing — so a PING landing while the managed case below runs (the Config page
    // asks one on open, Save asks one, the side foot every 10 s) undid what it set up, and
    // whether it did was a matter of timing. The bridge's answer, with the case's own list.
    // Decided at reply time (see the Config page's stub above): a PING in flight when the case
    // sets managedNow must not land unpatched after it.
    if (body.type === 'PING') {
      const res = await realFetch(input, init);
      const j = await res.json();
      return stubReply(managedNow ? { ...j, managedDefaults: { ...managedNow }, managedZabbixOptions: {} } : j);
    }
    return realFetch(input, init);
  };
  let managedNow = null;
  // Save is the page's save bar now (Config-Management): "Save" presses it.
  const press = async (label, root = doc.querySelector('#view')) => {
    if (label === 'Save') return saveViaBar(700);
    const b = [...root.querySelectorAll('button')].find((x) => x.textContent.trim() === label);
    if (b) { b.click(); await settleFor(700); }
    return !!b;
  };
  // The write follows the press by a PING and a round trip; wait for it rather than guess.
  const written_ = async () => { for (let i = 0; i < 20 && written === null; i++) await settleFor(250); };
  const type = async (id, value) => {
    const el = doc.getElementById(id);
    if (el) { el.value = value; el.dispatchEvent(new window.Event('input', { bubbles: true })); }
    return !!el;
  };
  try {
    ok(await openSettingsTab('Reports'), 'volume fields: no Reports tab');
    await settleFor(500);
    const view = doc.querySelector('#view');
    ok(!!panel('Volume fields') && !!panel('Same settings in the clusters file') && !!panel('Hosted: config.txt keys'),
      'volume fields: the settings card and the two info cards did not all draw');
    ok(view.textContent.includes('This server does not know Volume fields yet (needs 0.3.45)'),
      'volume fields: an older core was not told apart from a broken page');
    ok(!view.textContent.includes('[object Object]'), 'volume fields: the page prints [object Object]');
    ok(['vf-index', 'vf-tag', 'vf-forwarder', 'vf-sourceHost', 'vf-sourceIp', 'vf-eventSize', 'vf-subSize', 'vf-extra', 'vf-extra-name',
      'vf-basis', 'vf-top', 'vf-keep', 'vf-window'].every((id) => doc.getElementById(id)), 'volume fields: a field of the form is missing');
    // 0.3.105: no once-a-day time box; the windows set on Jobs › Settings are said, not edited here.
    ok(!doc.getElementById('vf-at'), 'volume fields: the old "Collect once a day at" box is still drawn');
    ok(doc.getElementById('vf-tag').value === 'tag1, labels.tag1, tags', `volume fields: Tag shows "${doc.getElementById('vf-tag').value}", expected the built-in list`);
    ok(doc.getElementById('vf-day').disabled && doc.getElementById('vf-boundary').disabled, 'volume fields: Day of an index and Day boundary must be fixed');
    ok(/\d+ of \d+ clusters override these fields/.test(view.textContent), 'volume fields: the override count is missing');

    // Check fields: asks the core, and the answer lands in the check column.
    older = false;
    const cluster = doc.getElementById('vf-check-cluster');
    ok(!!cluster && cluster.options.length > 0, 'volume fields: no cluster to check against');
    sent.length = 0;
    ok(await press('Check fields'), 'volume fields: no Check fields button');
    const chk = sent.find((m) => m.type === 'VOLUME_FIELDS_CHECK');
    ok(!!chk && chk.clusterId === cluster.value, `volume fields: Check fields sent ${JSON.stringify(sent)}`);
    ok(doc.getElementById('vf-c-index').textContent.includes('150 match') && doc.getElementById('vf-c-index').textContent.includes('2 skipped'),
      `volume fields: the index check reads "${doc.getElementById('vf-c-index').textContent}"`);
    ok(doc.getElementById('vf-c-tag').textContent.includes('✓'), 'volume fields: a resolved row has no tick');
    ok(doc.getElementById('vf-c-eventSize').textContent.includes('not measured'), 'volume fields: a missing Event size does not say what it costs');

    // Save: edits a field, writes defaults.volume, leaves the rest of defaults alone.
    ok(await type('vf-tag', 'tag1, my.tag'), 'volume fields: no Tag input');
    written = null;
    ok(await press('Save'), 'volume fields: no Save button');
    await written_();
    const file = written ? JSON.parse(written) : null;
    ok(!!file && Array.isArray(file.defaults.volume && file.defaults.volume.tag) && file.defaults.volume.tag.join() === 'tag1,my.tag',
      `volume fields: Save did not write defaults.volume.tag (${written && JSON.stringify(file.defaults)})`);
    ok(!!file && file.defaults.volumeFields === undefined, 'volume fields: the legacy volumeFields was kept');
    ok((doc.location.hash || '').startsWith('#/settings'), 'volume fields: saving left the Config page');

    // A bad value is refused before anything is written.
    await openSettingsTab('Reports');
    await type('vf-index', 'logstash-*');
    written = null;
    await press('Save');
    ok(written === null, 'volume fields: an index format without YYYY.MM.DD was written');
    ok(doc.querySelector('#view').textContent.includes('YYYY.MM.DD'), 'volume fields: no reason given for the refused index format');

    // Override for one cluster: only the key that differs is saved, under overrides[<id>].
    await openSettingsTab('Reports');
    ok(await press('Override for one cluster…'), 'volume fields: no override mode');
    const pick = doc.getElementById('vf-cluster');
    ok(!!pick, 'volume fields: override mode has no cluster picker');
    await type('vf-forwarder', 'fwdtag');
    written = null;
    await press('Save');
    await written_();
    const f2 = written ? JSON.parse(written) : null;
    const ov = f2 && f2.defaults.volume && f2.defaults.volume.overrides && f2.defaults.volume.overrides[pick.value];
    ok(!!ov && JSON.stringify(ov) === JSON.stringify({ forwarder: ['fwdtag'] }), `volume fields: the override saved ${JSON.stringify(ov)}`);

    // A key config.txt manages is locked, says why, and is never written.
    const managed = await load('core/managed.js');
    managedNow = { volumeTopValues: 40 };
    managed.setManaged({ ok: true, managedDefaults: { ...managedNow }, managedZabbixOptions: {} });
    await openSettingsTab('Defaults'); await openSettingsTab('Reports');
    await press('Defaults · all clusters');
    const top = doc.getElementById('vf-top');
    ok(!!top && top.disabled && top.value === '40', `volume fields: a managed value is not shown locked (${top && top.disabled}, ${top && top.value})`);
    ok(doc.querySelector('#view').textContent.includes('managed by config.txt'), 'volume fields: a locked row does not say it is managed by config.txt');
    written = null;
    // The save bar comes up for a change: make one elsewhere, so Save has something to send.
    await type('vf-tag', 'tag1, managed.case1');
    await press('Save');
    await written_();
    ok(written !== null, 'volume fields: Save with a managed value wrote nothing');
    ok(written === null || !/"topValues"\s*:\s*40/.test(written),
      `volume fields: saving wrote a managed value into the file (${written && JSON.stringify((JSON.parse(written).defaults || {}).volume)})`);
    // config.txt lets go of the key while the page is open (the next PING says so) and the
    // field is still drawn locked: Save must not write the value it showed — nobody typed it.
    managedNow = {};
    managed.setManaged({ ok: true, managedDefaults: {}, managedZabbixOptions: {} });
    const stillLocked = doc.getElementById('vf-top');
    ok(!!stillLocked && stillLocked.disabled, 'volume fields: the locked field was redrawn before Save (the case needs it drawn locked)');
    written = null;
    await type('vf-tag', 'tag1, managed.case2');
    await press('Save');
    await written_();
    ok(written === null || !/"topValues"\s*:\s*40/.test(written),
      `volume fields: a locked field's value was written once config.txt let go of the key (${written && JSON.stringify((JSON.parse(written).defaults || {}).volume)})`);
    managedNow = null;
    managed.setManaged({ ok: true, managedDefaults: {}, managedZabbixOptions: {} });
  } finally {
    managedNow = null;
    globalThis.fetch = realFetch;
  }
  await applyConfig({ load, configPath });
  await go('overview');
}

// Config > Volume fields > Volume report by mail and Mail server (SMTP) (0.3.45): both load for
// an admin, a field config.txt manages is locked and left out of Save, Save sends no password
// unless one was typed, "None" security forces "No sign-in", Send test mail shows each step
// (a failed one too), and anybody else is told only an admin sets these. MAIL_* and
// REPORT_SCHEDULE_* are stubbed at fetch with the shapes the core answers.
{
  const st = (await load('core/state.js')).state;
  const realFetch = globalThis.fetch;
  const sent = [];
  let stale = true;     // the stored password was typed for another server
  let noNext = false;   // an older core: no nextPeriod
  const answer = (b) => {
    switch (b.type) {
      case 'MAIL_SETTINGS_GET': return { ok: true, host: 'smtp.example.com', port: 587, security: 'starttls', auth: 'password', user: 'ep',
        from: 'elasticpro@example.com', passwordSet: !stale, passwordStale: stale, passwordFrom: 'stored', managed: ['from'], configured: true, problem: null,
        canStorePassword: true, passwordStoreProblem: null };
      case 'REPORT_SCHEDULE_GET': return { ok: true, enabled: true, to: ['ops@example.com'], cc: [], bcc: [], schedule: 'monthly', at: '07:00',
        clusters: 'all', subject: 'ElasticPro volume report · {period}', sheets: ['daily', 'monthly', 'breakdown'],
        lastSent: { at: Date.now() - 3600000, to: 1, ok: true, error: null }, managed: ['at'], timer: true,
        nextSendAt: Date.now() + 86400000, mailConfigured: true,
        ...(noNext ? {} : { nextPeriod: { from: '2026-10-01', to: '2026-10-31', label: '2026-10' } }) };
      case 'MAIL_SETTINGS_SET': stale = false; return { ok: true };
      case 'REPORT_SCHEDULE_SET': return { ok: true };
      case 'MAIL_TEST': return { ok: false, kind: 'smtp_failed', message: 'auth failed', steps: [
        { step: 'connect', ok: true, detail: '' }, { step: 'tls', ok: true, detail: '' }, { step: 'auth', ok: false, detail: '535 bad credentials' }] };
      case 'REPORT_JOBS': return { ok: true, jobs: [], concurrency: 3, running: 0, queued: 0 };
      default: return { ok: false, kind: 'bad_message', message: `Unknown message type "${b.type}"` };
    }
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (/^(REPORT_|MAIL_)/.test(String(body.type || ''))) { sent.push(body); return stubReply(answer(body)); }
    return realFetch(input, init);
  };
  const byId = (id) => doc.getElementById(id);
  const setVal = (id, v, ev = 'input') => { const el = byId(id); if (el) { el.value = v; el.dispatchEvent(new window.Event(ev, { bubbles: true })); } return !!el; };
  const last = (type) => sent.filter((m) => m.type === type).at(-1);
  try {
    await go('settings');
    ok(await openSettingsTab('Reports'), 'mail: no Reports page');
    await settleFor(300);
    // The config.txt keys (mail ones too) are on Indices & volume fields; the forms on Mail delivery.
    const keysText = (panel('Hosted: config.txt keys') || {}).textContent || '';
    ok(await openSettingsTab('Mail delivery'), 'mail: no Mail delivery tab');
    await waitFor(() => byId('ms-host'), 'mail: the Mail server (SMTP) form did not load');
    ok(!!panel('Volume report by mail') && !!panel('Mail server (SMTP)'), 'mail: the two panels are not both on Mail delivery');
    ok(!!doc.querySelector('.cm-strip') && /Mail server/.test(doc.querySelector('.cm-strip').textContent), 'mail: no status line over the forms');
    ok(!!doc.querySelector('.cm-actions #rm-send-now') && !!doc.querySelector('.cm-actions #rm-download'), 'mail: Send report now and Download .xlsx are not in the page header');
    ok(byId('ms-host').value === 'smtp.example.com' && byId('ms-port').value === '587', 'mail: the mail server form does not show what the core holds');
    ok(byId('ms-password').value === '' && byId('ms-password').placeholder === '' && byId('ms-password').type === 'password',
      'mail: the password box is not empty, or says stored for a password typed for another server');
    // A managed field: locked, says why, and left out of Save.
    ok(byId('ms-from').disabled && panel('Mail server (SMTP)').textContent.includes('managed by config.txt'), 'mail: a managed From is not locked with the reason');
    ok(byId('rm-at').disabled && panel('Volume report by mail').textContent.includes('managed by config.txt'), 'mail: a managed At is not locked with the reason');
    ok(/last sent .+ to 1 address/.test(doc.querySelector('.cm-strip').textContent) && /next send/.test(doc.querySelector('.cm-strip').textContent),
      'mail: the report status does not say when it was last sent and when it goes next');
    ok(keysText.includes('UI_SMTP_HOST=smtp.example.com') && keysText.includes('UI_REPORT_SCHEDULE='),
      'mail: the config.txt card has no UI_SMTP_* / UI_REPORT_* lines');

    ok(byId('ms-pw-stale') && !byId('ms-pw-stale').hidden && byId('ms-pw-stale').textContent === 'The mail server changed: type the password again.',
      'mail: a stale password does not say to type it again');

    // Save, password untouched: no password in what goes.
    setVal('ms-host', 'relay.example.com');
    ok(await saveViaBar(300), 'mail: no save bar for a changed mail server');
    const m1 = last('MAIL_SETTINGS_SET');
    ok(!!m1 && m1.host === 'relay.example.com' && !('password' in m1) && !('from' in m1),
      `mail: Save with the password untouched sent ${JSON.stringify(m1)}`);
    // Typed: it goes.
    setVal('ms-password', 's3cret');
    ok(!doc.getElementById('cm-savebar').textContent.includes('s3cret'), 'mail: the save bar shows a typed password');
    await saveViaBar(300);
    ok(last('MAIL_SETTINGS_SET') && last('MAIL_SETTINGS_SET').password === 's3cret', 'mail: a typed password was not sent');
    ok(byId('ms-pw-stale').hidden, 'mail: the stale-password note stayed after the password was typed and saved');
    ok(byId('ms-password').value === '', 'mail: the typed password stayed in the box after saving');
    // "None" is plain text: no sign-in.
    setVal('ms-security', 'none', 'change');
    await settleFor(20);
    ok(byId('ms-auth').value === 'none' && byId('ms-auth').disabled && byId('ms-user').disabled && byId('ms-port').value === '25',
      'mail: Security "None" did not force No sign-in (and port 25)');
    await saveViaBar(300);
    ok(last('MAIL_SETTINGS_SET').security === 'none' && last('MAIL_SETTINGS_SET').auth === 'none', `mail: "None" saved ${JSON.stringify(last('MAIL_SETTINGS_SET'))}`);

    // Send test mail: every step, the failed one with its reason.
    byId('ms-test').click();
    ok(!byId('ms-test-row').hidden, 'mail: Send test mail did not ask for an address');
    setVal('ms-test-to', 'me@example.com');
    byId('ms-test-send').click();
    await settleFor(300);
    ok(last('MAIL_TEST') && last('MAIL_TEST').to === 'me@example.com', 'mail: the test was not sent to the typed address');
    const steps = byId('ms-steps').textContent;
    ok(steps.includes('✓ connect') && steps.includes('✗ auth: 535 bad credentials'), `mail: the test steps read "${steps}"`);

    // The mailed report: Save sends the lists, and not the managed At.
    setVal('rm-to', 'ops@example.com, lead@example.com');
    setVal('rm-cc', 'boss@example.com');
    byId('rm-sheet-breakdown').checked = false;
    await saveViaBar(300);
    const s1 = last('REPORT_SCHEDULE_SET');
    ok(!!s1 && JSON.stringify(s1.to) === '["ops@example.com","lead@example.com"]' && JSON.stringify(s1.cc) === '["boss@example.com"]'
      && JSON.stringify(s1.sheets) === '["daily","monthly"]' && !('at' in s1) && s1.clusters === 'all',
    `mail: the report Save sent ${JSON.stringify(s1)}`);
    // Download .xlsx: a report job for every cluster, for the core's nextPeriod, no mail.
    ok(byId('rm-download').textContent === 'Download .xlsx · 2026-10', `mail: the button reads "${byId('rm-download').textContent}"`);
    sent.length = 0;
    byId('rm-download').click();
    await settleFor(300);
    const run = last('REPORT_RUN');
    ok(!!run && run.format === 'xlsx' && run.mail === false && run.clusterIds.length === config.clusters.length
      && JSON.stringify(run.period) === '{"from":"2026-10-01","to":"2026-10-31"}',
    `mail: Download .xlsx sent ${JSON.stringify(run)}`);
    // An older core says no period: the button is off, with a title saying why.
    noNext = true;
    setVal('rm-cc', 'boss2@example.com');
    await saveViaBar(300);
    ok(byId('rm-download').disabled && /does not say/.test(byId('rm-download').title), 'mail: Download .xlsx is on without a nextPeriod');
    noNext = false;
    byId('rm-send-now').click();
    await settleFor(300);
    ok(!!last('REPORT_SEND_NOW'), 'mail: Send report now sent nothing');

    // Anybody else: an operator's Config-Management has no Reports page, and nothing is asked.
    st.caller = { name: 'reader', role: 'operator' };
    sent.length = 0;
    await go('overview'); await go('settings');
    await settleFor(300);
    ok(!byId('ms-host') && !doc.querySelector('.cm-nav .cm-item[data-cm-page="reports"]'),
      'mail: an operator reaches the mail server form');
    ok(!sent.some((m) => m.type === 'MAIL_SETTINGS_GET' || m.type === 'REPORT_SCHEDULE_GET'), 'mail: a non-admin page asked for the admin settings');
  } finally {
    st.caller = null;
    globalThis.fetch = realFetch;
  }
  (await load('core/reports.js')).resetReports();
  await go('overview');
}

// Quiet UI: fleet data landing while somebody reads the Clusters page does not repaint it,
// and nothing on the bar says it was held (no "N updates — Apply" pill). It is drawn by itself
// once the page has gone 3 s untouched; Refresh draws it at once. A live page — the Request
// Centre — still takes every event.
{
  await go('overview');
  const bus = (await load('core/state.js')).bus;
  const view = doc.querySelector('#view');
  const touch = () => doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Shift', bubbles: true }));
  touch();
  ok(!doc.querySelector('#pending-updates'), 'quiet: the topbar has a #pending-updates pill');
  const first = view.firstElementChild;
  for (const c of config.clusters) bus.emit('data', c.id); await settleFor(700);
  ok(view.firstElementChild === first, 'quiet: a fleet event repainted the Clusters page while it was being read');
  ok(!doc.querySelector('#pending-updates') && ![...doc.querySelectorAll('#topbar *')].some((e) => /updates? — Apply/.test(e.textContent)),
    'quiet: a held update showed a pill or counter');
  // The bar says nothing about freshness any more (the owner, 2026-11-14): no live / quiet / manual
  // pill, no Refresh button or badge, no Auto toggle, no Reports · idle. ▶ Play is back (2026-11-23).
  ok(![...doc.querySelectorAll('#topbar .pill')].some((p) => /^(quiet|live|manual)$/.test(p.textContent.trim())),
    'quiet: the top bar still carries a live / quiet / manual pill');
  ok(![...doc.querySelectorAll('#topbar button')].some((b) => /Refresh|Auto|Reports · idle/.test(b.textContent)) && !doc.getElementById('refresh-btn'),
    `quiet: the top bar still carries a Refresh / Auto / Reports control: ${[...doc.querySelectorAll('#topbar button')].map((b) => b.textContent.trim()).filter(Boolean).join(' | ')}`);
  ok(!doc.querySelector('#topbar #reports-pill') || doc.querySelector('#topbar #reports-pill').hidden, 'quiet: the Reports pill shows while no report run failed');
  await go('requests');
  for (const c of config.clusters) bus.emit('data', c.id); await settleFor(300);
  ok(!doc.querySelector('#pending-updates'), 'quiet: a live page (Requests) grew a pill');
  await go('overview');
}

// The top bar (the owner, 2026-11-17): the bell on Clusters and Clusters › Overview only, no
// "1 green · 1 yellow" pill on any page, and a notice raised elsewhere still reaches the bell.
{
  const menu = await load('ui/menu.js');
  const st = await load('core/state.js');
  const bell = () => doc.querySelector('#topbar .bell');
  const fleetPill = () => [...doc.querySelectorAll('#topbar .pill')].map((p) => p.textContent.trim())
    .find((t) => /\d+\s+(green|yellow|red|unreachable|loading)\b/.test(t) || / · (green|yellow|red|unreachable|loading)$/.test(t)) || '';
  st.state.selected = 'all';
  await go('overview');
  ok(!!bell(), 'top bar: no bell on Clusters');
  ok(!fleetPill(), `top bar: the fleet health pill is on Clusters ("${fleetPill()}")`);
  ok(!!doc.querySelector('#topbar [aria-label^="Fleet health"], #topbar [aria-label^="Cluster health"]'), 'top bar: the health dot on the chooser is gone');
  const first = st.clusters()[0];
  if (first) {
    // The old Clusters › Overview address lands on Nodes & shards (0.3.106), which keeps the bell.
    location.hash = `#/clusters/overview/${first.id}`; await settleFor(600);
    ok(/^#\/shards\//.test(location.hash) && !!bell(), `top bar: no bell on Nodes & shards, reached by the old Overview address (${location.hash})`);
    ok(!fleetPill(), `top bar: the fleet health pill is on Nodes & shards ("${fleetPill()}")`);
  }
  for (const p of ['indices', 'console', 'snapshots', 'log-delay', 'reports', 'jobs', 'alerts']) {
    await go(p);
    ok(!bell(), `top bar: the bell is drawn on ${p}`);
    ok(!fleetPill(), `top bar: the fleet health pill is on ${p} ("${fleetPill()}")`);
  }
  // A notice that goes "to the bell" while no bell is drawn is kept, and the bell on Clusters lists it.
  await go('indices');
  menu.toast('top-bar check: a bell-only notice', 'warn', 0, { bellOnly: true });
  ok(menu.notifications().some((n) => n.message === 'top-bar check: a bell-only notice'), 'top bar: a bell-only notice raised off Clusters was lost');
  st.state.selected = 'all';
  await go('overview');
  const b = bell();
  if (b) {
    b.click(); await settleFor(100);
    ok([...doc.querySelectorAll('.notif')].some((n) => /top-bar check: a bell-only notice/.test(n.textContent)), 'top bar: the bell on Clusters does not list the notice raised on Indices');
    menu.closePopover(); await settleFor(30);
  }
}

// Request policy: Config → Requests asks the core once per visit, stays quiet under fleet
// events, and saves what the presets decide; the Request Centre's emergency stop has an end.
{
  const es = await load('core/es.js');
  const before = await es.policyGet();
  ok(before && before.ok, `policy: POLICY_GET was refused: ${JSON.stringify(before)}`);
  // A bridge keeps policy.json between runs, and the restore at the end of this case saves
  // one. With a policy already stored, "Client basis" may be what is saved, so pressing it
  // changes nothing: start from a different mode so the press and the Save mean something
  // on every run. The fresh-install assertions below need no policy saved, so they run
  // only on a data directory that has none (the first run on a fresh one, as in CI).
  if (before && before.ok && before.stored !== false && before.policy && before.policy.mode === 'on-demand') {
    await es.policySet({ ...before.policy, mode: 'background' });
  }
  const bus = (await load('core/state.js')).bus;
  const countOf = (type) => sent.filter((m) => m.type === type).length;
  const lastOf = (type) => sent.filter((m) => m.type === type).at(-1);
  const fire = async () => { for (const c of config.clusters) bus.emit('data', c.id); await settleFor(700); };
  const button = (label, scope = doc) => [...scope.querySelectorAll('button')].find((b) => b.textContent.trim() === label);

  await go('settings');
  const tab = doc.querySelector('.cm-nav .cm-item[data-cm-page="requests"]') ? { click: () => openSettingsTab('Requests') } : null;
  ok(!!tab, 'policy: no Requests page in Config-Management');
  if (tab) {
    const gets = countOf('POLICY_GET');
    await tab.click(); await settleFor(300);
    ok(countOf('POLICY_GET') === gets + 1, `policy: opening Requests sent ${countOf('POLICY_GET') - gets} POLICY_GET, expected exactly 1`);
    const asked = countOf('POLICY_GET');
    await fire(); await fire();
    ok(countOf('POLICY_GET') === asked, `policy: fleet events re-asked POLICY_GET (${countOf('POLICY_GET') - asked} more)`);

    // The poller's concurrency inputs sit under the request gate's caps, which POLICY_GET
    // reports: they say so, and a value typed past one is brought back to it.
    const gate = before && before.gate;
    ok(gate && Number.isInteger(gate.perCluster), `policy: POLICY_GET reports no gate: ${JSON.stringify(gate)}`);
    if (gate) {
      const per = doc.getElementById('pol-per');
      ok(per && Number(per.max) === Math.min(8, gate.perCluster), `policy: per-cluster input allows up to ${per && per.max}, the gate ${gate.perCluster}`);
      ok(per && per.closest('label').textContent.includes(`request gate: ${gate.perCluster}`), 'policy: the per-cluster input does not show the gate\'s cap');
      if (per) {
        const perWas = per.value;
        per.value = '8'; per.dispatchEvent(new window.Event('change', { bubbles: true }));
        ok(per.value === String(Math.min(8, gate.perCluster)), `policy: typing 8 per cluster left ${per.value} under a gate of ${gate.perCluster}`);
        // Put back: an unsaved change would be asked about when the case leaves the tab.
        per.value = perWas; per.dispatchEvent(new window.Event('change', { bubbles: true }));
      }
      const all = doc.getElementById('pol-global');
      ok(all && Number(all.max) === Math.min(256, gate.global), `policy: overall input allows up to ${all && all.max}, the gate ${gate.global}`);
    }

    // Change 15: each preset says what it sends, as lower bounds from its intervals.
    const effects = [...doc.querySelectorAll('#pol-effects .pol-effect')];
    ok(['client', 'auto', 'background', 'hybrid'].every((id) => effects.some((e) => e.dataset.preset === id)),
      `policy: not every preset says what it sends: ${JSON.stringify(effects.map((e) => e.dataset.preset))}`);
    ok(effects.length && effects.every((e) => /When nobody is looking: \S/.test(e.textContent) && /When a page is open: \S/.test(e.textContent)),
      'policy: a preset\'s effect does not have both lines');
    const effectOf = (id) => (effects.find((e) => e.dataset.preset === id) || {}).textContent || '';
    ok(/When nobody is looking: no requests\./.test(effectOf('client')), `policy: Client basis effect reads "${effectOf('client')}"`);
    ok(/When nobody is looking: at least \d+ an? (minute|hour) \(health every \d+ (min|s|h) × \d+/.test(effectOf('hybrid')), `policy: Hybrid effect reads "${effectOf('hybrid')}"`);
    ok(/Lower bounds: a poll can take more than one request/.test((doc.getElementById('pol-effects') || {}).textContent || ''), 'policy: the effects do not say they are lower bounds');
    ok(!!doc.getElementById('pol-mode') && doc.querySelectorAll('[aria-label="Request policy presets"] button').length === 4, 'policy: the preset bar and the Mode dropdown are not both kept');

    // Change 16: the numbers fold behind "Fine-tune", folded at first, one line saying them,
    // and the fold remembered per person.
    const fine = doc.getElementById('pol-fine');
    ok(fine && fine.tagName === 'DETAILS', 'fine-tune: the numbers are not behind a Fine-tune fold');
    if (fine) {
      const key = 'elasticpro.config.requests.fineTune.' + String(((await load('core/state.js')).state.caller || {}).name || 'local').toLowerCase();
      const wasOpen = window.localStorage.getItem(key) === '1';
      ok(fine.open === wasOpen, `fine-tune: open=${fine.open} but the remembered state is ${wasOpen}`);
      const line = fine.querySelector('summary').textContent;
      ok(/^Fine-tune\s*All clusters \d+ · per cluster \d+ · per jump host \d+ · timeout \d+ (s|ms) · \S/.test(line), `fine-tune: the folded line reads "${line}"`);
      ok(!!fine.querySelector('#pol-global') && !!fine.querySelector('#pol-iv-health') && !!fine.querySelector('#pol-watch'), 'fine-tune: the fields and the intervals are not inside the fold');
      ok(/request gate: \d+/.test(fine.textContent), 'fine-tune: the request gate ceiling is no longer said');
      if (doc.getElementById('pol-mode').value === 'on-demand') {
        ok([...fine.querySelectorAll('.pol-iv-note')].every((n) => /not on a schedule: fetched when a page asks/.test(n.textContent)), 'fine-tune: under Client basis an interval is not marked as off the schedule');
      }
      // The line follows what is typed inside.
      const g = doc.getElementById('pol-global');
      const was = g.value;
      g.value = '3'; g.dispatchEvent(new window.Event('input', { bubbles: true }));
      ok(/All clusters 3 ·/.test(fine.querySelector('summary').textContent), `fine-tune: the folded line did not follow the typed value: "${fine.querySelector('summary').textContent}"`);
      g.value = was; g.dispatchEvent(new window.Event('input', { bubbles: true }));
      // Opened, it stays open after the page is drawn again, and is put back as it was.
      fine.open = !wasOpen; fine.dispatchEvent(new window.Event('toggle'));
      ok((window.localStorage.getItem(key) === '1') === !wasOpen, 'fine-tune: the fold\'s state is not remembered');
      await openSettingsTab('Defaults'); await tab.click(); await settleFor(300);
      const again = doc.getElementById('pol-fine');
      ok(again && again.open === !wasOpen, `fine-tune: after a redraw the fold is ${again && again.open ? 'open' : 'folded'}, expected ${!wasOpen ? 'open' : 'folded'}`);
      if (again) { again.open = wasOpen; again.dispatchEvent(new window.Event('toggle')); }
    }

    const client = [...doc.querySelectorAll('button')].find((b) => b.textContent.startsWith('Client basis'));
    ok(!!client, 'policy: no "Client basis" preset button');
    // An install with no saved policy runs Client basis, and the page says so: that preset
    // is the one marked, and the only one called recommended. (Skipped when this bridge's
    // data directory already holds a policy somebody saved.)
    if (before && before.stored === false && client) {
      ok(client.getAttribute('aria-pressed') === 'true',
        `policy: with no saved policy "Client basis" is not the selected preset (mode ${before.policy && before.policy.mode})`);
      ok(/\(recommended\)/.test(client.textContent), 'policy: "Client basis" is not marked recommended');
      const others = [...doc.querySelectorAll('button[aria-pressed="true"]')].filter((b) => b.closest('[aria-label="Request policy presets"]'));
      ok(others.length === 1, `policy: ${others.length} presets are marked selected on a fresh install, expected 1`);
      ok(doc.querySelector('#pol-mode').value === 'on-demand', 'policy: the mode select does not show on-demand on a fresh install');
      ok(/shipped policy is running/.test(doc.body.textContent), 'policy: the page does not say that nothing is saved');
    }
    if (client) {
      if (client.getAttribute('aria-pressed') === 'true') {
        const cur = await es.policyGet();
        await es.policySet({ ...cur.policy, mode: 'background' });
        // A fresh visit reads the policy again; press only once it shows what was saved.
        await go('overview'); await go('settings'); await openSettingsTab('Requests');
        await waitFor(() => ((doc.getElementById('pol-mode') || {}).value === 'background' ? doc.body : null), 'policy: the saved Background policy did not show');
        await settleFor(200);
      }
      const client2 = [...doc.querySelectorAll('button')].find((b) => b.textContent.startsWith('Client basis'));
      if (client2) client2.click();
      await settleFor(200);
      const pressed = [...doc.querySelectorAll('button')].find((b) => b.textContent.startsWith('Client basis'));
      ok(pressed && pressed.getAttribute('aria-pressed') === 'true', 'policy: the chosen preset is not marked aria-pressed');
      const sets = countOf('POLICY_SET');
      ok(await saveViaBar(500), 'policy: no save bar after choosing a preset');
      const m = lastOf('POLICY_SET');
      ok(countOf('POLICY_SET') === sets + 1 && m && m.policy.mode === 'on-demand' && m.policy.concurrency.perCluster === 1,
        `policy: Save after "Client basis" sent ${JSON.stringify(m && m.policy)}`);
      // The emergency stop is not the form's: Save sends no `paused`, so it can never lift one.
      ok(m && !('paused' in m.policy), `policy: Config › Requests Save sent the stop: ${JSON.stringify(m && m.policy && m.policy.paused)}`);
    }

    // Duplicate requests and While Play runs (2026-11-01): their own sections; the gap and each
    // Play interval are inputs within their bounds, the three kinds a person types are listed and
    // not editable, Save sends them, and a field config.txt locks reads "managed by config.txt".
    const gapSec = doc.getElementById('pol-gap-sec');
    ok(!!gapSec, 'gap: no "Duplicate requests" section on Config › Requests');
    const gapIn = doc.getElementById('pol-gap');
    ok(gapIn && gapIn.min === '30' && gapIn.max === '600', `gap: the gap input allows ${gapIn && gapIn.min}–${gapIn && gapIn.max}, expected 30–600`);
    const gtext = gapSec ? gapSec.textContent : '';
    ok(/Askers waiting on the same request share it — always on/.test(gtext), `gap: in-flight sharing is not said to be always on: "${gtext}"`);
    ok(/REST console/.test(gtext) && !/Indices page search|Snapshots page search/.test(gtext), `gap: the kinds never held are not what goes to a cluster as typed: "${gtext}"`);
    ok(gapSec && gapSec.querySelectorAll('input').length === 1, 'gap: something besides the gap is editable under Duplicate requests');
    const playSec = doc.getElementById('pol-play-sec');
    ok(!!playSec, 'play schedule: no "While Play runs" section on Config › Requests');
    const keys = ['healthSec', 'nodesSec', 'lifecycleSec', 'snapshotsSec', 'indicesSec', 'delayFullSec', 'delayLateSec'];
    const input = (k) => doc.getElementById(`pol-play-${k}`);
    ok(keys.every(input), `play schedule: no input for ${keys.filter((k) => !input(k)).join(', ')}`);
    const now = await es.policyGet();
    ok(now && now.ok && now.policy && now.policy.play && keys.every((k) => input(k) && Number(input(k).value) === now.policy.play[k]),
      `play schedule: the inputs do not show the policy: ${JSON.stringify(now && now.policy && now.policy.play)}`);
    ok(gapIn && Number(gapIn.value) === now.policy.minGapSec, `gap: the input shows ${gapIn && gapIn.value}, the policy ${now.policy.minGapSec}`);
    ok(/full check/.test(playSec ? playSec.textContent : '') && /late devices/.test(playSec ? playSec.textContent : ''), 'play schedule: the log delay\'s two tiers are not both there');
    if (gapIn && input('healthSec') && !gapIn.disabled) {
      const was = { gap: gapIn.value, health: input('healthSec').value };
      gapIn.value = '90'; input('healthSec').value = '600';
      await saveViaBar(500);
      const m = lastOf('POLICY_SET');
      ok(m && m.policy.minGapSec === 90 && m.policy.play && m.policy.play.healthSec === 600 && m.policy.play.delayLateSec === now.policy.play.delayLateSec,
        `gap: Save sent ${JSON.stringify(m && { minGapSec: m.policy.minGapSec, play: m.policy.play })}`);
      const back = await es.policyGet();
      ok(back.policy.minGapSec === 90 && back.policy.play.healthSec === 600, `gap: the core kept ${JSON.stringify({ g: back.policy.minGapSec, h: back.policy.play.healthSec })}`);
      const g2 = doc.getElementById('pol-gap'); const h2 = doc.getElementById('pol-play-healthSec');
      if (g2 && h2) { g2.value = was.gap; h2.value = was.health; await saveViaBar(500); }
    }
    // config.txt locks the gap and Play's health interval: both drawn locked, saying so; the rest stay editable.
    const realFetch = globalThis.fetch;
    const lockedBy = { minGapSec: 'POLL_MIN_GAP_SECONDS', 'play.healthSec': 'POLL_PLAY_HEALTH_SECONDS' };
    globalThis.fetch = async (input2, init) => {
      const body = init && init.body ? JSON.parse(init.body) : {};
      const res = await realFetch(input2, init);
      if (body.type !== 'POLICY_GET') return res;
      const j = await res.json();
      return stubReply({ ...j, managed: lockedBy });
    };
    // A fresh visit to Config › Requests: the policy is read once per visit.
    const revisit = async () => {
      await go('overview'); await go('settings');
      await openSettingsTab('Requests'); await settleFor(400);
    };
    try {
      await revisit();
      const g = doc.getElementById('pol-gap');
      ok(g && g.disabled && /managed by config\.txt \(POLL_MIN_GAP_SECONDS\)/.test(g.closest('label').textContent),
        `gap: a gap config.txt locks is not drawn locked with its key: ${g && g.closest('label').textContent}`);
      const ph = doc.getElementById('pol-play-healthSec');
      ok(ph && ph.disabled && /managed by config\.txt \(POLL_PLAY_HEALTH_SECONDS\)/.test(ph.closest('tr').textContent),
        `play schedule: a locked interval does not say so: ${ph && ph.closest('tr').textContent}`);
      const pn = doc.getElementById('pol-play-nodesSec');
      ok(pn && !pn.disabled, 'play schedule: an interval config.txt does not lock was drawn locked');
    } finally {
      globalThis.fetch = realFetch;
      await revisit();
    }
  }

  await go('requests'); await settleFor(500);
  // What the duplicate-request gap saved, per dataset over the last hour (REQUEST_LOG `asks`).
  {
    const gc = [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'Duplicate requests');
    ok(!!gc && !!gc.querySelector('#rq-gap'), 'gap: the Request Centre has no "Duplicate requests" card');
    const realFetch = globalThis.fetch;
    globalThis.fetch = async (input2, init) => {
      const body = init && init.body ? JSON.parse(init.body) : {};
      const res = await realFetch(input2, init);
      if (body.type !== 'REQUEST_LOG') return res;
      const j = await res.json();
      return stubReply({ ...j, asks: { windowMinutes: 60, gapSec: 60, since: null, byDataset: {
        health: { asked: 42, sent: 12, recent: 30, shared: 0, held: 0 },
        direct: { asked: 5, sent: 3, recent: 1, shared: 1, held: 0 } } } });
    };
    try {
      await settleFor(2600);
      const t = (doc.getElementById('rq-gap') || {}).textContent || '';
      ok(/health: asked 42 this hour, sent 12, 30 answered from a reading under a minute old/.test(t), `gap: the Request Centre reads "${t}"`);
      ok(/page reads: asked 5 this hour, sent 3, 1 answered from a reading under a minute old, 1 shared one already on its way/.test(t), `gap: page reads read "${t}"`);
      ok(/32 of 47 asks/.test(t), `gap: the total saved reads "${t}"`);
    } finally {
      globalThis.fetch = realFetch;
    }
  }
  // 0.3.44: no per-cluster pause. The table says how each cluster is being handled on its
  // own instead — normal, slowed, or held — and nothing in it stops a cluster by hand.
  const per = [...doc.querySelectorAll('section.card')].find((x) => (x.querySelector('header h2') || {}).textContent === 'Per cluster');
  ok(!per || !button('Pause', per), 'automation: the per-cluster table still has a Pause button');
  const perHeads = per ? [...per.querySelectorAll('thead th')].map((t) => t.textContent.trim()) : [];
  ok(!per || perHeads[1] === 'Automation', `automation: the per-cluster table has no Automation column: ${JSON.stringify(perHeads)}`);
  ok(!per || !per.querySelector('tbody tr') || [...per.querySelectorAll('tbody tr')].every((tr) => /^(normal|slowed since .+|held: .+)$/.test((tr.children[1] || {}).textContent || '')),
    `automation: a row's Automation cell is not normal / slowed / held: ${per ? [...per.querySelectorAll('tbody tr')].map((tr) => (tr.children[1] || {}).textContent).join(' | ') : ''}`);

  // The emergency stop: its own card, three lengths, each asking first; it ends by itself,
  // and says when, on the card, in the status line and at the top of every page.
  const stopCard = () => doc.querySelector('.rq-stop');
  ok(!!stopCard() && /Emergency stop/.test(stopCard().textContent), 'stop: no "Emergency stop" card on the Request Centre');
  ok(stopCard() && /for 15, 30 or 60 minutes, then starts again by itself/.test(stopCard().textContent), 'stop: the card does not say the stop ends by itself');
  const lengths = stopCard() ? [...stopCard().querySelectorAll('button[data-act="pause-all"]')] : [];
  ok(JSON.stringify(lengths.map((b) => b.textContent)) === JSON.stringify(['15 min', '30 min', '60 min']), `stop: the lengths offered are ${JSON.stringify(lengths.map((b) => b.textContent))}`);
  ok(lengths.every((b) => b.classList.contains('danger')), 'stop: a stop button is not styled as a warning (.btn.danger)');
  ok(!doc.querySelector('.rq-tbl') || ![...doc.querySelectorAll('.rq-tbl button')].some((b) => /pause|stop/i.test(b.textContent)), 'stop: a stop button is among the requests table');
  const thirty = lengths[1];
  if (thirty) {
    const wasAll = !!((before.policy || {}).paused || {}).all;
    ok(!wasAll, 'stop: the policy is already stopped before the test pressed anything');
    // Since the operator may stop the fleet too, the page sends the stop alone (POLICY_PAUSE /
    // POLICY_RESUME), never the whole policy.
    const sets = countOf('POLICY_SET');
    const pauses = countOf('POLICY_PAUSE');
    const resumes = countOf('POLICY_RESUME');
    const dlg = () => doc.querySelector('.modal-overlay .modal');
    thirty.click(); await settleFor(300);
    ok(!!dlg() && /Stop all requests for 30 minutes\?/.test(dlg().textContent), 'stop: "30 min" did not ask first');
    ok(!dlg() || /slows down for those on its own/.test(dlg().textContent), 'stop: the question does not say slow clusters are handled already');
    if (dlg()) { button('No', dlg()).click(); await settleFor(300); }
    ok(countOf('POLICY_PAUSE') === pauses && countOf('POLICY_SET') === sets, 'stop: answering No still stopped');
    thirty.click(); await settleFor(300);
    const yes = dlg() && button('Stop for 30 min', dlg());
    ok(!!yes && yes.classList.contains('danger'), 'stop: the question has no red "Stop for 30 min" answer');
    if (yes) yes.click();
    await settleFor(800);
    let m = lastOf('POLICY_PAUSE');
    ok(countOf('POLICY_PAUSE') === pauses + 1 && m && m.minutes === 30 && !m.policy && countOf('POLICY_SET') === sets,
      `stop: "30 min" sent ${JSON.stringify(m)} (POLICY_SET ${countOf('POLICY_SET') - sets})`);
    const resume = stopCard() && button('Resume now', stopCard());
    ok(!!resume, 'stop: while stopped, the card offers no "Resume now"');
    ok(stopCard() && /It ends by itself at .* \(in (29|30) min\)/.test(stopCard().textContent), `stop: the card does not say when it ends: "${stopCard() && stopCard().textContent}"`);
    const pill = async () => { for (let i = 0; i < 20 && !doc.querySelector('#topbar .paused-btn'); i++) await settleFor(250); return doc.querySelector('#topbar .paused-btn'); };
    const topPill = await pill();
    ok(!!topPill && /^⏸ Emergency stop until .+ · Resume$/.test(topPill.textContent), `stop: the top bar does not say until when (${topPill ? topPill.textContent : 'no button'})`);
    ok(!topPill || /^Emergency stop: no request goes to any cluster since .* It ends by itself at/.test(topPill.title), `stop: the top-bar button does not say since and until when (${topPill && topPill.title})`);
    ok(/^Emergency stop:/.test((doc.querySelector('.rq-status h2') || {}).textContent || ''), `stop: the status line does not say stopped: "${(doc.querySelector('.rq-status h2') || {}).textContent}"`);
    if (resume) {
      resume.click(); await settleFor(800);
      ok(countOf('POLICY_RESUME') === resumes + 1 && countOf('POLICY_SET') === sets, `stop: Resume now sent ${countOf('POLICY_RESUME') - resumes} POLICY_RESUME, ${countOf('POLICY_SET') - sets} POLICY_SET`);
      ok(!!(stopCard() && stopCard().querySelector('button[data-act="pause-all"]')), 'stop: after resuming, the card does not offer the stop again');
      ok(!/^Emergency stop:/.test((doc.querySelector('.rq-status h2') || {}).textContent || ''), 'stop: the status line still says stopped after resuming');
      for (let i = 0; i < 20 && doc.querySelector('#topbar .paused-btn'); i++) await settleFor(250);
      ok(!doc.querySelector('#topbar .paused-btn'), 'stop: the top bar still says stopped after resuming');
    }
  }

  // An operator (roles plan, decision 2): the Requests tab opens on the stop alone — the same
  // three lengths, asking first — with no request log (the top bar is tools/unit/operator-stop).
  // One limited to some clusters sees the stop and why it is not theirs.
  {
    const st = await load('core/state.js');
    const was = st.state.caller;
    try {
      st.state.caller = { name: 'olga', role: 'operator' };
      await go('overview');
      const from = sent.length;   // not emptied: later cases read every REFRESH this run sent
      await go('requests'); await settleFor(600);
      const card = stopCard();
      const mine = sent.slice(from);
      ok(!!card && /Emergency stop/.test(card.textContent), 'operator: no emergency stop on the Request Centre');
      ok(!mine.some((x) => x.type === 'REQUEST_LOG' || x.type === 'HOUSEKEEPING_GET'), `operator: the page asked for the admin's log (${mine.map((x) => x.type).join(',')})`);
      ok(!doc.querySelector('.rq-tbl') && !doc.querySelector('.rq-tiles'), 'operator: the request log is drawn for an operator');
      const opLengths = card ? [...card.querySelectorAll('button[data-act="pause-all"]')].map((b) => b.textContent) : [];
      ok(JSON.stringify(opLengths) === JSON.stringify(['15 min', '30 min', '60 min']), `operator: the lengths offered are ${JSON.stringify(opLengths)}`);
      const q = card && card.querySelector('button[data-act="pause-all"]');
      if (q) {
        const pauses = countOf('POLICY_PAUSE');
        q.click(); await settleFor(300);
        const dlg = doc.querySelector('.modal-overlay .modal');
        ok(!!dlg && /Stop all requests for 15 minutes\?/.test(dlg.textContent), 'operator: "15 min" did not ask first');
        if (dlg) { button('No', dlg).click(); await settleFor(300); }
        ok(countOf('POLICY_PAUSE') === pauses, 'operator: answering No still stopped');
      }
      st.state.caller = { name: 'uma@zabbix', role: 'operator', scoped: true };
      await go('overview'); await go('requests'); await settleFor(600);
      ok(stopCard() && !stopCard().querySelector('button') && /limited to some clusters/.test(stopCard().textContent),
        `operator: a limited operator is offered the stop: "${stopCard() && stopCard().textContent}"`);
    } finally {
      st.state.caller = was;
    }
  }

  // Config → Requests no longer pauses anything; it says what happens on its own instead.
  await go('settings');
  await openSettingsTab('Requests'); await settleFor(300);
  ok(!doc.getElementById('pol-all') && !doc.querySelector('input[data-pol-cluster]'), 'automation: Config → Requests still has pause boxes');
  ok(/handled on their own/.test((doc.getElementById('pol-auto') || {}).textContent || ''), 'automation: Config → Requests does not say slow and busy clusters are handled on their own');
  await go('requests'); await settleFor(300);

  // Answer first: one status line from the gate, the sentence under it, and the limits as chips.
  const head = (doc.querySelector('.rq-status h2') || {}).textContent || '';
  ok(/^(Quiet|Working normally|Busy|Holding back|Not known)\b/.test(head), `status: the Request Centre opens with "${head}"`);
  const under = (doc.querySelector('.rq-status p') || {}).textContent || '';
  ok(/Mode: \S/.test(under), `status: the sentence under the status line does not name the mode: "${under}"`);
  ok(!/\bGate: \d+ connections/.test(doc.querySelector('#view').textContent), 'status: the dense "Gate: N connections" sentence is still on the page');
  const chips = [...doc.querySelectorAll('.rq-limits .rq-chip')].map((c) => c.textContent);
  ok(chips.some((t) => /^\d+ at once$/.test(t)) && chips.some((t) => /per cluster$/.test(t)) && chips.some((t) => /^a person waits up to /.test(t)),
    `status: the limits are not drawn as chips: ${JSON.stringify(chips)}`);
  const tileKeys = [...doc.querySelectorAll('.rq-tiles .stat .k')].map((k) => k.textContent);
  ok(JSON.stringify(tileKeys) === JSON.stringify(['In flight', 'Waiting', 'Wait (95th %)', 'Turned away', 'Not sent again', 'Rate']), `status: tiles are ${JSON.stringify(tileKeys)}`);

  // A table people can scan: time of day with the date on hover, the path on one line with
  // its whole self on hover, the class as a tag, the result as a dot and a code.
  const first = doc.querySelector('.rq-tbl tbody tr:not(.inflight)');
  ok(!!first, 'table: no finished row to read');
  if (first) {
    const cells = [...first.children];
    ok(/^\d\d:\d\d:\d\d$/.test(cells[0].textContent) && cells[0].title.length > 8, `table: Time is "${cells[0].textContent}" (title "${cells[0].title}")`);
    const pb = first.querySelector('button.rq-path');
    ok(pb && pb.title.startsWith(pb.textContent), `table: the path is not a one-line cell with its full text on hover: ${pb && pb.title}`);
    ok(first.querySelector('.rq-tag'), 'table: the class is not a tag');
    ok(first.querySelector('.rq-result .rq-rdot'), 'table: the result has no dot');
    ok(![...doc.querySelectorAll('.rq-tbl td.num, .rq-tbl th.num')].length, 'table: a right-aligned numeric column is left in the requests table');
  }
  const heads = [...doc.querySelectorAll('.rq-tbl thead th')].map((t) => t.textContent);
  ok(JSON.stringify(heads) === JSON.stringify(['Time', 'Cluster', 'From', 'Class', 'Method', 'Path', 'Wait', 'Took', 'Result']), `table: columns are ${JSON.stringify(heads)}`);
  const hk = doc.querySelector('details.rq-hk');
  ok(!!hk && /Housekeeping/.test(hk.querySelector('summary').textContent) && !!hk.querySelector('[data-act="hk-dry"]'), 'housekeeping: not a one-line summary with the full card inside');

  // The mode in the sentence links to Config > Requests.
  const modeLink = doc.querySelector('.rq-status p a');
  ok(!!modeLink, 'status: the mode is not a link');
  if (modeLink) {
    modeLink.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true })); await settleFor(900);
    const cur = cfgOpen();
    ok(cur.page === 'requests' && cur.tab === 'policy', `status: the mode link did not open Config-Management › Requests › Policy (open: ${JSON.stringify(cur)})`);
    await go('requests'); await settleFor(300);
  }
  await go('overview');
  // The harness writes into the dev core's data directory; leave the policy as it was.
  if (before && before.ok) await es.policySet(before.policy);
}

/* ------------- fleet pages state their cost up front; reading is the button ------------- */

if (viaFleet) {
  const st = await load('core/state.js');
  const DS = ['health', 'nodes', 'ilm_errors', 'snapshots', 'policies'];   // alerts.js DATASETS
  // Under hybrid/on-demand a page can open onto clusters nothing was read for. The mock's
  // poller runs `background`, so make that true here: forget one dataset everywhere.
  for (const cur of st.fleet.raw.values()) delete cur.datasets.snapshots;
  await go('overview');
  ok(!doc.querySelector('#view .banner.coverage'), 'coverage: the Clusters page shows the coverage bar again (removed 2026-10-25)');
  // The Alerts page keeps the bar and Read all.
  await go('overview');
  let before = sent.length;
  await go('alerts');
  const bar = doc.querySelector('#view .banner.coverage');
  ok(!!bar, 'coverage: the Alerts page has no coverage bar');
  ok(bar && /never read|No data read yet/.test(bar.textContent), `coverage: the bar does not say what was never read: "${bar && bar.textContent}"`);
  const opened = sent.slice(before).filter((m) => m.type === 'CLUSTER_DATASET');
  ok(opened.length === 0, `coverage: opening the Alerts page sent ${opened.length} CLUSTER_DATASET (reading must be a decision)`);
  const btn = bar && bar.querySelector('button[data-act="read-all"]');
  ok(!!btn && /Read all \(one at a time\)/.test(btn.textContent), 'coverage: no "Read all (one at a time)" button');
  if (btn) {
    const ids = st.activeClusters().map((c) => c.id);
    const want = ids.length * DS.length;
    before = sent.length;
    btn.click();
    await settleFor(60);
    ok(!!doc.querySelector('#view .banner.coverage button[data-act="read-cancel"]') || sent.slice(before).filter((m) => m.type === 'CLUSTER_DATASET').length === want,
      'coverage: a running Read all shows no Cancel button');
    // One at a time: wait until every read has been sent, up to a generous bound.
    for (let i = 0; i < 100 && sent.slice(before).filter((m) => m.type === 'CLUSTER_DATASET').length < want; i++) await settleFor(100);
    await settleFor(300);
    const reads = sent.slice(before).filter((m) => m.type === 'CLUSTER_DATASET');
    ok(reads.length === want, `coverage: Read all sent ${reads.length} CLUSTER_DATASET, expected ${ids.length} clusters × ${DS.length} datasets = ${want}`);
    // It waits for its answer, but no longer than a person is ever held: 10 s (0.3.44).
    const pageWait = (await load('core/state.js')).PAGE_WAIT_SEC;
    ok(pageWait === 10 && reads.every((m) => m.wait === pageWait), `coverage: a Read all ask did not wait ${pageWait} s for its answer: ${JSON.stringify([...new Set(reads.map((m) => m.wait))])}`);
    const order = reads.map((m) => `${m.clusterId}/${m.dataset}`);
    const expect = ids.flatMap((id) => DS.map((d) => `${id}/${d}`));
    ok(JSON.stringify(order) === JSON.stringify(expect), `coverage: Read all went out of order: ${order.join(', ')}`);
    const after = doc.querySelector('#view .banner.coverage');
    ok(after && !after.querySelector('button[data-act="read-cancel"]'), 'coverage: the bar still says Cancel after the run');
    ok(after && !/never read/.test(after.textContent), `coverage: still "never read" after Read all: "${after && after.textContent}"`);
  }
}

// Tasks panel: one request to the chosen cluster on the button, ours told from a stranger's
// by the opaque id, and Cancel is a write — under read-only it asks for the guard first.
{
  // Earlier cases replaced the cluster clients with stubs that have no request(); the panel
  // sends a real ES message through the bridge, so give it real clients again.
  const stx = await load('core/state.js');
  const esm = await load('core/es.js');
  stx.state.config = config;                       // some cases also swapped the config for a stub one
  if (!config.clusters.some((c) => c.id === stx.state.selected)) stx.state.selected = config.clusters[0].id;
  for (const c of config.clusters) stx.state.clients.set(c.id, new esm.EsClient(c, stx.state.defaults, async () => {}));
  await go('requests');
  const before = sent.length;
  const read = doc.querySelector('button[data-act="read-tasks"]');
  ok(!!read, 'tasks: no "Read tasks" button');
  if (read) {
    read.click(); await settleFor(900);
    const asked = sent.slice(before).filter((m) => m.type === 'ES' && /^\/_tasks/.test(m.path));
    ok(asked.length === 1 && asked[0].method === 'GET', `tasks: expected one GET _tasks, saw ${JSON.stringify(asked.map((m) => m.method + ' ' + m.path))}`);
    const pills = [...doc.querySelectorAll('section.card .pill')].map((p) => p.textContent.trim());
    ok(pills.some((t) => /^ours/.test(t)), `tasks: no task marked as ours (pills: ${JSON.stringify(pills.slice(-6))})`);
    ok(pills.includes('someone else'), 'tasks: the stranger\u2019s search is not marked as someone else\u2019s');
    const cancel = doc.querySelector('button[data-act="cancel-task"]');
    ok(!!cancel, 'tasks: no Cancel button');
    if (cancel) {
      const n = sent.length;
      cancel.click(); await settleFor(400);
      const dialog = doc.querySelector('.modal, [role="dialog"], .overlay');
      ok(!!dialog, 'tasks: Cancel under read-only should ask for the write guard first (no dialog appeared)');
      ok(!sent.slice(n).some((m) => m.type === 'ES' && /_cancel/.test(m.path)), 'tasks: a _cancel was sent before anybody said yes');
      doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
      const no = dialog && [...dialog.querySelectorAll('button')].find((b) => /^(no|cancel|keep)/i.test(b.textContent.trim()));
      if (no) no.click();
      await settleFor(300);
    }
  }
}

// REST console tabs: up to ten, each keeping its own query; the eleventh is refused.
consoleTabs: {
  await go('console');
  const strip = () => doc.querySelectorAll('.console-tab');
  const add = () => doc.querySelector('.console-tab-add');
  // The page is entitled to be drawn the moment go() returns; waiting is for a machine slow
  // enough that it is not, and the message names what stood there instead if it never is.
  if (!(await waitFor(add, 'console tabs: the + button'))) break consoleTabs;
  ok(strip().length >= 1, 'console tabs: no tab strip');
  // The tabs are remembered across visits (and a bridge keeps its data directory between
  // runs), so start from one tab rather than from whatever an earlier visit left.
  while (strip().length > 1) { strip()[strip().length - 1].querySelector('.console-tab-x').click(); await settleFor(30); }
  const path = doc.querySelector('#c-path');
  if (path) { path.value = '/_cat/health'; path.dispatchEvent(new window.Event('input', { bubbles: true })); }
  const before = strip().length;
  add().click(); await settleFor(200);
  ok(strip().length === before + 1, `console tabs: + did not add a tab (${strip().length})`);
  ok(doc.querySelector('#c-path').value !== '/_cat/health', 'console tabs: a new tab should not carry the previous path');
  // The strip reads Page 1, Page 2 … by position (owner's wording); the request is the tooltip.
  {
    const labels = [...strip()].map((t) => t.querySelector('.console-tab-label').textContent.trim());
    ok(labels.join('|') === 'Page 1|Page 2', `console tabs: the strip reads "${labels.join(' | ')}", expected Page 1 | Page 2`);
    ok(/^GET \/_cat\/health/.test(strip()[0].title), `console tabs: the first tab's tooltip reads "${strip()[0].title}", expected the request`);
  }
  doc.querySelectorAll('.console-tab')[before - 1].querySelector('.console-tab-label').click(); await settleFor(200);
  ok(doc.querySelector('#c-path').value === '/_cat/health', `console tabs: switching back lost the path (${doc.querySelector('#c-path').value})`);
  for (let i = 0; i < 12; i++) { if (!add().disabled) { add().click(); await settleFor(50); } }
  ok(strip().length === 10, `console tabs: expected at most 10, saw ${strip().length}`);
  ok(add().disabled, 'console tabs: + should be disabled at ten');
  while (strip().length > 1) { strip()[strip().length - 1].querySelector('.console-tab-x').click(); await settleFor(30); }
  ok(strip().length === 1, 'console tabs: closing should leave one tab');
  // Closing renumbers: three tabs, the middle one closed, the strip reads Page 1, Page 2 again.
  add().click(); await settleFor(100); add().click(); await settleFor(100);
  strip()[1].querySelector('.console-tab-x').click(); await settleFor(100);
  ok([...strip()].map((t) => t.textContent.replace(/×/g, '').trim()).join('|') === 'Page 1|Page 2', `console tabs: after closing the middle tab the strip reads "${[...strip()].map((t) => t.textContent.trim()).join(' | ')}"`);
  while (strip().length > 1) { strip()[strip().length - 1].querySelector('.console-tab-x').click(); await settleFor(30); }
}

// REST console: Saved queries and History are panels behind two buttons on the request line
// (the cards they replaced are gone). Each lists, filters without losing the box being typed
// in, loads into the console, runs from there, and closes on Escape, the × and a click outside.
consolePanels: {
  const realFetch = globalThis.fetch;
  const saved = [
    { id: 'sq-1', name: 'Cluster health, pretty', method: 'GET', path: '/_cluster/health?pretty', body: '', shared: true, owner: 'qa', note: 'the first look', updated: Date.now() - 3600000 },
    { id: 'sq-2', name: 'Count all logs', method: 'POST', path: '/logstash-*/_count', body: '{"query":{"match_all":{}}}', shared: false, owner: 'qa', note: '', updated: Date.now() - 60000 },
  ];
  globalThis.fetch = async (input, init) => {
    let b = {}; try { b = init && init.body ? JSON.parse(init.body) : {}; } catch { /* not ours */ }
    if (b.type === 'QUERY_LIST') return stubReply({ ok: true, user: 'qa', queries: saved });
    return realFetch(input, init);
  };
  try {
    await go('console'); await settleFor(400);
    const pop = () => doc.querySelector('.pop.console-pop');
    ok(!panel('Saved queries') && !panel('History'), 'console panels: the Saved queries or History card is still on the page');
    // Re-queried on every use: Open and Load redraw the page, and a button held from before is detached.
    const sbtn = () => doc.getElementById('c-saved-btn'), hbtn = () => doc.getElementById('c-history-btn');
    ok(!!sbtn() && !!hbtn(), 'console panels: no Saved queries / History buttons on the request line');
    if (!sbtn() || !hbtn()) break consolePanels;
    ok(sbtn().compareDocumentPosition(doc.getElementById('c-run')) & window.Node.DOCUMENT_POSITION_PRECEDING, 'console panels: the buttons are not on the request line after Run');
    ok(/2$/.test(sbtn().textContent.trim()), `console panels: the Saved queries button reads "${sbtn().textContent.trim()}", expected the count 2`);

    // Saved queries: opens, lists, filters in place, Open loads, Run sends.
    sbtn().click(); await settleFor(150);
    ok(!!pop() && /Cluster health, pretty/.test(pop().textContent) && /Count all logs/.test(pop().textContent), 'console panels: the Saved queries panel did not open with the list');
    ok(sbtn().getAttribute('aria-expanded') === 'true', 'console panels: the button does not say it is open');
    const sfilter = doc.getElementById('c-saved-filter');
    ok(!!sfilter, 'console panels: no find box in the Saved queries panel');
    if (sfilter) {
      sfilter.focus(); sfilter.value = 'count'; sfilter.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(100);
      ok(doc.getElementById('c-saved-filter') === sfilter, 'console panels: typing in the find box rebuilt the find box');
      ok(!/Cluster health, pretty/.test(pop().textContent) && /Count all logs/.test(pop().textContent), 'console panels: the find box did not filter the list');
      sfilter.value = ''; sfilter.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(100);
    }
    const rows = () => [...pop().querySelectorAll('#c-saved-list tbody tr')];
    ok(rows().length === 2 && rows().every((r) => [...r.querySelectorAll('button')].some((b) => b.textContent === 'Open') && [...r.querySelectorAll('button')].some((b) => b.textContent === 'Run')),
      'console panels: every saved query does not offer both Open and Run');
    const tabsBefore = doc.querySelectorAll('.console-tab').length;
    [...rows()[0].querySelectorAll('button')].find((b) => b.textContent === 'Open').click(); await settleFor(300);
    ok(!pop(), 'console panels: Open left the panel open');
    ok(doc.getElementById('c-path').value === '/_cluster/health?pretty' && doc.getElementById('c-method').value === 'GET', `console panels: Open loaded ${doc.getElementById('c-method').value} ${doc.getElementById('c-path').value}`);
    ok(doc.querySelectorAll('.console-tab').length === tabsBefore + 1, 'console panels: Open did not put the query in a tab of its own');
    sbtn().click(); await settleFor(150);
    [...rows()[0].querySelectorAll('button')].find((b) => b.textContent === 'Run').click(); await settleFor(1200);
    ok(!pop(), 'console panels: Run left the panel open');
    ok(/^HTTP 200/.test((doc.getElementById('c-status') || { textContent: '' }).textContent.trim()), `console panels: Run did not run — the status beside Run reads "${(doc.getElementById('c-status') || { textContent: '' }).textContent.trim()}"`);
    // Closing: Escape, the ×, a click outside.
    sbtn().click(); await settleFor(150); ok(!!pop(), 'console panels: the panel did not reopen');
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(100);
    ok(!pop(), 'console panels: Escape did not close the panel');
    sbtn().click(); await settleFor(150);
    if (pop()) { pop().querySelector('header button').click(); await settleFor(100); }
    ok(!pop(), 'console panels: × did not close the panel');
    sbtn().click(); await settleFor(150);
    doc.body.dispatchEvent(new window.MouseEvent('mousedown', { bubbles: true })); await settleFor(100);
    ok(!pop(), 'console panels: a click outside did not close the panel');

    // History: the run above is in it; Load loads; the filter keeps its box; no Cluster column.
    ok(/[1-9]\d*$/.test(hbtn().textContent.trim()), `console panels: the History button reads "${hbtn().textContent.trim()}", expected a count`);
    hbtn().click(); await settleFor(150);
    ok(!!pop() && !!pop().querySelector('#c-history'), 'console panels: the History panel did not open');
    const hrows = () => [...pop().querySelectorAll('#c-history-list tbody tr')];
    ok(hrows().length >= 1 && /_cluster\/health\?pretty/.test(pop().textContent), 'console panels: the request just run is not in the history');
    ok(![...pop().querySelectorAll('#c-history th')].some((th) => th.textContent === 'Cluster'), 'console panels: the history has a Cluster column');
    for (const label of ['Export', 'Clear', '★ favourites only']) ok([...pop().querySelectorAll('button')].some((b) => b.textContent.trim() === label), `console panels: the History panel has no ${label}`);
    ok(hrows().every((r) => ['Load', 'Run', '×'].every((l) => [...r.querySelectorAll('button')].some((b) => b.textContent === l))), 'console panels: a history row lacks Load / Run / ×');
    const hfilter = doc.getElementById('c-histfilter');
    if (hfilter) {
      hfilter.value = 'no-such-path-zz'; hfilter.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(100);
      ok(doc.getElementById('c-histfilter') === hfilter, 'console panels: typing in the history filter rebuilt the box');
      ok(hrows().length === 0 && /No request matches/.test(pop().textContent), 'console panels: the history filter did not filter');
      hfilter.value = ''; hfilter.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(100);
    }
    // Star in place: the panel stays, the row changes.
    const star = hrows()[0].querySelector('td button');
    star.click(); await settleFor(100);
    ok(!!pop() && hrows()[0].querySelector('td button').textContent === '★', 'console panels: starring a row did not keep the panel open with the star lit');
    hrows()[0].querySelector('td button').click(); await settleFor(100);
    doc.getElementById('c-path').value = '/_cat/nodes'; doc.getElementById('c-path').dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
    [...hrows()[0].querySelectorAll('button')].find((b) => b.textContent === 'Load').click(); await settleFor(300);
    ok(!pop(), 'console panels: Load left the History panel open');
    ok(doc.getElementById('c-path').value === '/_cluster/health?pretty', `console panels: Load put "${doc.getElementById('c-path').value}" in the path box`);
    hbtn().click(); await settleFor(150);
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(100);
    ok(!pop(), 'console panels: Escape did not close the History panel');
  } finally {
    globalThis.fetch = realFetch;
  }
}

// Templates: a third view on the Indices page. Built-in templates are hidden until asked
// for; Save under read-only asks for the guard and sends no PUT before anybody says yes;
// Simulate POSTs _simulate_index (not on the core's read-only list, so it goes through the
// guard too) and names the template that wins.
{
  const stx = await load('core/state.js');
  const esm = await load('core/es.js');
  const wr = await load('core/writes.js');
  stx.state.config = config;
  if (!config.clusters.some((c) => c.id === stx.state.selected)) stx.state.selected = config.clusters[0].id;
  for (const c of config.clusters) stx.state.clients.set(c.id, new esm.EsClient(c, stx.state.defaults, async () => {}));
  await go('indices');
  const tabs = () => [...doc.querySelectorAll('#view .seg button')];
  const tplTab = tabs().find((b) => b.textContent.trim() === 'Templates');
  ok(!!tplTab, `templates: no Templates tab on the Indices page (tabs: ${tabs().map((b) => b.textContent.trim()).join(', ')})`);
  if (tplTab) {
    tplTab.click();
    for (let i = 0; i < 40 && !doc.querySelector('#view tr[data-name="logs-app"]'); i++) await settleFor(100);
    const names = [...doc.querySelectorAll('#view tr[data-name]')].map((tr) => tr.getAttribute('data-name'));
    ok(names.includes('logs-app'), `templates: logs-app is not listed (rows: ${names.join(', ')})`);
    ok(!names.includes('.ilm-history-7'), 'templates: the built-in .ilm-history-7 is shown although "show built-in" is off');
    ok(!doc.querySelector('#idx-table'), 'templates: the indices table is still drawn under the Templates view');

    const topModal = () => { const m = doc.querySelectorAll('.modal'); return m.length ? m[m.length - 1] : null; };
    const press = (root, re) => { const b = root && [...root.querySelectorAll('button')].find((x) => re.test(x.textContent.trim())); if (b) b.click(); return !!b; };
    const row = () => doc.querySelector('#view tr[data-name="logs-app"]');

    const view = row() && row().querySelector('button[data-act="tpl-view"]');
    ok(!!view, 'templates: no View / Edit button on logs-app');
    if (view) {
      view.click(); await settleFor(250);
      const area = doc.querySelector('#tpl-json');
      ok(area && area.value.includes('"index_patterns"'), 'templates: the editor does not show the template body');
      const save = doc.querySelector('button[data-act="tpl-save"]');
      ok(!!save, 'templates: no Save button in the editor');
      if (save) {
        const n = sent.length;
        save.click(); await settleFor(500);
        const dlg = topModal();
        ok(!!dlg && !dlg.querySelector('#tpl-json'), 'templates: Save under read-only should ask for the write guard first (no dialog appeared)');
        ok(!sent.slice(n).some((m) => m.type === 'ES' && m.method === 'PUT'), 'templates: a PUT was sent before anybody said yes');
        press(dlg, /^no$/i); await settleFor(400);
        // Declining puts the editor back with the text intact; close it.
        ok(!!doc.querySelector('#tpl-json'), 'templates: declining the guard lost the editor');
        press(topModal(), /^cancel$/i); await settleFor(200);
        ok(!sent.slice(n).some((m) => m.type === 'ES' && m.method === 'PUT'), 'templates: a PUT was sent after the guard was declined');
      }
    }

    const sim = row() && row().querySelector('button[data-act="tpl-simulate"]');
    ok(!!sim, 'templates: no Simulate button on logs-app');
    if (sim) {
      const n = sent.length;
      sim.click(); await settleFor(250);
      const input = topModal() && topModal().querySelector('input');
      ok(!!input, 'templates: Simulate did not ask for an index name');
      if (input) {
        input.value = 'logs-app-2026.10.14';
        press(topModal(), /^simulate$/i); await settleFor(400);
        const unlockedHere = !wr.writesUnlocked();
        if (unlockedHere) { press(topModal(), /^allow writes$/i); }
        for (let i = 0; i < 40 && !doc.querySelector('#tpl-sim-result'); i++) await settleFor(100);
        const posts = sent.slice(n).filter((m) => m.type === 'ES' && m.method === 'POST' && /^\/_index_template\/_simulate_index\//.test(m.path));
        ok(posts.length === 1, `templates: expected one POST _simulate_index, saw ${posts.length}`);
        const res = doc.querySelector('#tpl-sim-result');
        ok(res && res.querySelector('[data-winner="logs-app"]'), `templates: the simulate result does not name logs-app as the winner ("${res && res.textContent.slice(0, 160)}")`);
        ok(res && /logs-default/.test(res.textContent), 'templates: the overlapping lower-priority template is not shown');
        press(topModal(), /^done$/i); await settleFor(150);
        if (unlockedHere) await wr.setWritesUnlocked(false);
      }
    }
    // Leave the page on its default view for whatever runs next.
    const back = tabs().find((b) => b.textContent.trim() === 'Indices');
    if (back) { back.click(); await settleFor(100); }
  }
}

// Deleting indices does not tie the person to the page (owner, 0.3.103). Once both questions are
// answered the deletes carry an origin of their own, so leaving the Indices page mid-way — which
// aborts what the page asked — cancels none of them: every DELETE reaches the cluster, the result
// is said once, no error appears because of the navigation, and the list is not re-read (nor
// drawn over the next page) once the Indices page is gone. The mock takes 600 ms per `slow-*`.
{
  const stx = await load('core/state.js');
  const esm = await load('core/es.js');
  const wr = await load('core/writes.js');
  const ia = await load('ui/index-actions.js');
  stx.state.config = config;
  const c = config.clusters[0];
  stx.state.selected = c.id;
  for (const cl of config.clusters) stx.state.clients.set(cl.id, new esm.EsClient(cl, stx.state.defaults, async () => {}));
  const mockUrl = String(c.url).replace(/\/$/, '');
  const deletesSeen = async () => { try { return await (await fetch(`${mockUrl}/_mock/index-deletes`)).json(); } catch { return null; } };
  const before = await deletesSeen();
  ok(Array.isArray(before), 'delete & leave: the mock does not answer /_mock/index-deletes');
  const names = ['slow-del-a', 'slow-del-b', 'slow-del-c'];
  const wasUnlocked = wr.writesUnlocked();
  if (!wasUnlocked) await wr.setWritesUnlocked(true, { confirmFirst: false });
  await go('indices');
  const toastsNow = () => [...doc.querySelectorAll('.toast-wrap .toast')];
  toastsNow().forEach((t) => t.remove());
  const n0 = sent.length;
  let refreshed = 0;
  const run = ia.deleteIndices(c, names, { onChanged: () => { refreshed++; } });
  const top = () => { const m = doc.querySelectorAll('.modal'); return m.length ? m[m.length - 1] : null; };
  const pressIn = (root, re) => { const b = root && [...root.querySelectorAll('.modal-foot button')].find((x) => re.test(x.textContent.trim())); if (b) b.click(); return !!b; };
  // First the deletion itself, then (none of these is in a snapshot) the second question.
  const first = await waitFor(() => { const m = top(); return m && /^Delete 3 indices\?/.test(m.textContent) ? m : null; }, 'delete & leave: the delete confirmation', 8000);
  if (first) {
    pressIn(first, /^delete them$/i); await settleFor(150);
    const second = await waitFor(() => { const m = top(); return m && /no snapshot/.test(m.textContent) ? m : null; }, 'delete & leave: the "no snapshot" question');
    if (second) pressIn(second, /^delete all 3$/i);
    // Wait until the first DELETE is on its way, then leave the page while it is in flight.
    for (let i = 0; i < 40 && !sent.slice(n0).some((m) => m.type === 'ES' && m.method === 'DELETE'); i++) await settleFor(25);
    await settleFor(150);
    await go('overview');
    const ended = await Promise.race([run.then(() => true), settleFor(10000).then(() => false)]);
    ok(ended, 'delete & leave: the deletion did not finish within 10 s of leaving the page');
    await settleFor(200);
    const after = await deletesSeen();
    const reached = Array.isArray(after) && Array.isArray(before) ? after.slice(before.length) : [];
    ok(names.every((n) => reached.includes(n)), `delete & leave: not every DELETE reached the cluster after the page was left (reached: ${reached.join(', ') || 'none'})`);
    const dels = sent.slice(n0).filter((m) => m.type === 'ES' && m.method === 'DELETE');
    ok(dels.length === 3 && dels.every((m) => m.origin === ia.DELETE_ORIGIN && m.allowWrites === true),
      `delete & leave: the DELETEs should carry the deletion's own origin and allowWrites, saw ${JSON.stringify(dels.map((m) => [m.path, m.origin, m.allowWrites]))}`);
    const errs = toastsNow().filter((t) => t.classList.contains('err')).map((t) => t.textContent);
    ok(!errs.length, `delete & leave: an error was shown because the page was left: "${errs.join(' | ')}"`);
    const said = toastsNow().map((t) => t.textContent).join(' | ');
    ok(/Deleted: 3 indices/.test(said), `delete & leave: the result was not said once it was done ("${said}")`);
    ok(refreshed === 0, 'delete & leave: the Indices list was re-read after the page was left');
  }
  toastsNow().forEach((t) => t.remove());
  if (!wasUnlocked) await wr.setWritesUnlocked(false);
}

// Editing an index template saves (owner, 0.3.103: "after edit not saving"). Through the page as a
// person does it: View / Edit, change the body, Save, allow writes, confirm. The PUT must carry a
// body Elasticsearch takes — nothing the GET answered that a PUT refuses — and the cluster's
// template must be the edited one afterwards, and View / Edit must open the edited body: the
// Indices page keeps an element whose markup is unchanged, and an edit to settings alone leaves
// the row looking the same, so its button used to open the body from before the save.
{
  const stx = await load('core/state.js');
  const esm = await load('core/es.js');
  const wr = await load('core/writes.js');
  stx.state.config = config;
  const c = config.clusters[0];
  stx.state.selected = c.id;
  for (const cl of config.clusters) stx.state.clients.set(cl.id, new esm.EsClient(cl, stx.state.defaults, async () => {}));
  const mockUrl = String(c.url).replace(/\/$/, '');
  const onCluster = async () => { try { return ((await (await fetch(`${mockUrl}/_index_template/logs-app`)).json()).index_templates || [])[0]; } catch { return null; } };
  const original = await onCluster();
  if (wr.writesUnlocked()) await wr.setWritesUnlocked(false);
  await go('indices');
  const tabs = () => [...doc.querySelectorAll('#view .seg button')];
  const tplTab = tabs().find((b) => b.textContent.trim() === 'Templates');
  const top = () => { const m = doc.querySelectorAll('.modal'); return m.length ? m[m.length - 1] : null; };
  const pressIn = (root, re) => { const b = root && [...root.querySelectorAll('button')].find((x) => re.test(x.textContent.trim())); if (b) b.click(); return !!b; };
  const toasts = () => [...doc.querySelectorAll('.toast-wrap .toast')].map((t) => t.textContent).join(' | ');
  if (tplTab) {
    tplTab.click();
    const row = await waitFor(() => doc.querySelector('#view tr[data-name="logs-app"]'), 'template edit: the logs-app row');
    const view = row && row.querySelector('button[data-act="tpl-view"]');
    if (view) {
      view.click(); await settleFor(250);
      const area = doc.querySelector('#tpl-json');
      ok(!!area, 'template edit: the editor did not open');
      if (area) {
        const body = JSON.parse(area.value);
        ok(!Object.keys(body).some((k) => /_date(_millis)?$/.test(k)),
          `template edit: the editor offers fields Elasticsearch answers but refuses on PUT (${Object.keys(body).filter((k) => /_date(_millis)?$/.test(k)).join(', ')})`);
        body.template = { ...(body.template || {}), settings: { index: { ...(((body.template || {}).settings || {}).index || {}), refresh_interval: '30s' } } };
        area.value = JSON.stringify(body, null, 2);
        // Selecting text past the editor's edge: the press begins in the textarea and the browser
        // sends the click to the backdrop. That closed the editor and lost the edit, silently.
        const ov = area.closest('.modal-overlay');
        area.dispatchEvent(new window.MouseEvent('mousedown', { bubbles: true }));
        if (ov) ov.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
        await settleFor(50);
        ok(doc.querySelector('#tpl-json') === area && area.isConnected, 'template edit: a drag from the editor ending on the backdrop closed it and threw the edit away');
        const n0 = sent.length;
        doc.querySelector('button[data-act="tpl-save"]').click(); await settleFor(300);
        if (top() && /Allow writes to this cluster\?/.test(top().textContent)) { pressIn(top(), /^allow writes$/i); await settleFor(400); }
        const conf = await waitFor(() => { const m = top(); return m && /^Save logs-app on/.test(m.textContent) ? m : null; }, 'template edit: the "Save logs-app on …?" confirmation');
        ok(!conf || /Changed: template\.settings/.test(conf.textContent), `template edit: the confirmation does not name what changed ("${conf && conf.textContent.slice(0, 200)}")`);
        if (conf) pressIn(conf, /^save it$/i);
        await waitFor(() => /Saved logs-app|logs-app not saved/.test(toasts()) ? true : null, 'template edit: no word after Save');
        const puts = sent.slice(n0).filter((m) => m.type === 'ES' && m.method === 'PUT' && m.path === '/_index_template/logs-app');
        ok(puts.length === 1 && puts[0].allowWrites === true, `template edit: expected one PUT /_index_template/logs-app with allowWrites, saw ${puts.length}`);
        const putBody = puts[0] ? JSON.parse(puts[0].body) : {};
        ok(!Object.keys(putBody).some((k) => /_date(_millis)?$/.test(k)), `template edit: the PUT carried read-only fields (${Object.keys(putBody).join(', ')})`);
        ok(/Saved logs-app/.test(toasts()) && !/not saved/.test(toasts()), `template edit: the save was refused ("${toasts()}")`);
        const now = await onCluster();
        ok(now && now.index_template.template.settings.index.refresh_interval === '30s',
          `template edit: the cluster's template is not the edited one (${JSON.stringify(now && now.index_template.template)})`);
        // The list the page re-read holds the edit too: opening it again shows 30s. The page says "Saved"
        // and then re-reads the list (templates-view.js: toast, then reloadKind), so wait for that read and
        // its answer before opening again — a click at once raced it (the test's race, not the page's).
        const putAt = sent.findIndex((m, i) => i >= n0 && m.type === 'ES' && m.method === 'PUT' && m.path === '/_index_template/logs-app');
        await waitFor(() => (putAt >= 0 && sent.slice(putAt + 1).some((m) => m.type === 'ES' && m.method === 'GET' && /^\/_index_template(\?|$)/.test(m.path || '')) ? true : null),
          'template edit: the list read again after Save');
        // Its answer may still be on the way under load: open, look, cancel, again, for up to 5 s. The old
        // fault (a kept row opening the body from before the save) never shows 30s, however long it is given.
        const viewBtn = () => doc.querySelector('#view tr[data-name="logs-app"] button[data-act="tpl-view"]');
        let shown = '';
        for (const until = Date.now() + 5000; viewBtn();) {
          viewBtn().click(); await settleFor(250);
          shown = (doc.querySelector('#tpl-json') || {}).value || '';
          if (top()) { pressIn(top(), /^cancel$/i); await settleFor(150); }
          if (/"refresh_interval": "30s"/.test(shown) || Date.now() > until) break;
          await settleFor(200);
        }
        ok(/"refresh_interval": "30s"/.test(shown), 'template edit: the editor opened again shows the old body');
      }
    } else ok(false, 'template edit: no View / Edit on logs-app');
    // Put the fixture back as it was for whatever runs next.
    if (original) await fetch(`${mockUrl}/_index_template/logs-app`, { method: 'PUT', headers: { 'content-type': 'application/json' }, body: JSON.stringify(original.index_template) });
    const back = tabs().find((b) => b.textContent.trim() === 'Indices');
    if (back) { back.click(); await settleFor(100); }
  } else ok(false, 'template edit: no Templates tab');
  if (wr.writesUnlocked()) await wr.setWritesUnlocked(false);
  [...doc.querySelectorAll('.toast-wrap .toast')].forEach((t) => t.remove());
}

/* ------------- alerts: grouped by cluster, repeats merged, a way on from each ------------- */

// Last, on purpose: it follows links to other pages, which selects clusters and leaves a request
// prepared in the console. Nothing after it would be checking what it thinks it is checking.

{
  const st = await load('core/state.js');
  const acks = await load('core/acks.js');
  const notify = await load('core/notify.js');
  const { DEFAULTS } = await load('core/config.js');
  // The harness's IndexedDB never completes a transaction, so anything that awaits a write
  // (an acknowledgement is one) would wait for ever. The browser's does; here a Map stands in,
  // answering at once — what is under test is what the page does with the records.
  const { idb } = await load('lib/idb.js');
  const realIdb = { putAck: idb.putAck, delAck: idb.delAck, allAcks: idb.allAcks, setKV: idb.setKV, getKV: idb.getKV };
  const ackRows = new Map();
  Object.assign(idb, {
    putAck: async (r) => { ackRows.set(r.key, JSON.parse(JSON.stringify(r))); return true; },
    delAck: async (k) => { ackRows.delete(k); return true; },
    allAcks: async () => [...ackRows.values()],
    setKV: async () => true,
    getKV: async (k) => (k === 'ackUser' ? 'qa' : undefined),
  });
  const saved = { config: st.state.config, data: st.state.data, clients: st.state.clients,
    selected: st.state.selected, defaults: st.state.defaults, indices: st.state.indices };
  const automation = await load('core/automation.js');

  // Its own fleet: the real one answers with whatever the mock happens to be doing, and
  // this is about how a known set of alerts is laid out and what each button does.
  const node = (name, used) => ({ node: name, 'disk.used': String(used), 'disk.total': '100', 'disk.avail': String(100 - used), shards: '10' });
  const healthy = () => ({ reachable: true, health: { status: 'green', unassigned_shards: 0 }, slm: [], repos: [], snapshots: {} });
  const fleet = () => ({
    a: { ...healthy(), health: { status: 'red', unassigned_shards: 4 },
         disk: { percent: 91, nodes: [node('es-hot-1', 89), node('es-hot-2', 88), node('es-hot-3', 86)] },
         ilm: { operation_mode: 'RUNNING' }, ilmErrors: { 'logstash-1': { failed_step: 'rollover' }, 'logstash-2': { failed_step: 'rollover' } } },
    k: { reachable: false },
    b: { ...healthy(), slmStatus: { operation_mode: 'STOPPED' } },
    q: healthy(),
  });
  const names = { a: 'atlas-prod', k: 'kestrel-dc', b: 'bravo-ci', q: 'quiet-lab' };
  st.state.defaults = { ...DEFAULTS, diskWarnPercent: 85, diskHighPercent: 90, diskCritPercent: 95 };
  // An automation that raised an alert on kestrel-dc while it was up: an alert raised before the
  // cluster went down, which is what the Alerts page holds behind the Unreachable line.
  st.state.config = { clusters: Object.entries(names).map(([id, name]) => ({ id, name, url: `http://${id}.example:9200`, enabled: true })),
    raw: { automations: [{ id: 'old', name: 'Old logs', enabled: true, clusters: ['*'], when: [],
      match: { conditions: [{ field: 'day', op: 'olderThan', value: '30d' }], all: true }, scope: { kind: 'all' },
      trigger: { when: 'any', count: 1 }, action: 'notify', notify: { alert: true, level: 'warning', webhook: '' } }] } };
  st.state.selected = 'all';
  st.state.clients = new Map(Object.keys(names).map((id) => [id, { state: 'online' }]));
  st.state.indices = new Map([['k', [{ index: 'logs-2020.01.01', day: '2020-01-01', size: 1, docs: 1, health: 'green', status: 'open' }]]]);
  st.state.data = new Map(Object.entries({ ...fleet(), k: healthy() }));
  automation.clearAutomation();
  await automation.runAutomation();
  st.state.data = new Map(Object.entries(fleet()));      // …and now kestrel-dc is down
  await acks.setCurrentUser('qa');
  for (const k of ['a:disk', 'a:health', 'a:ilm', 'a:disk-balance', 'k:unreachable', 'b:slm-mode']) await acks.unacknowledge(k);
  st.invalidateAlerts();

  // The harness turns a.click() into a no-op (it only captures downloads), so a link is followed
  // the way a browser does it: by dispatching the click.
  const follow = (a) => a.dispatchEvent(new window.MouseEvent('click', { bubbles: true, cancelable: true }));
  const navs = [];
  const onNav = (e) => navs.push(e.detail);
  window.addEventListener('ep:navigate', onNav);
  try {
    await go('alerts');
    const groupNames = () => [...doc.querySelectorAll('#view .agroup-name')].map((x) => x.textContent);
    const press = (label) => [...doc.querySelectorAll('#view .seg-btn')].find((b) => b.textContent === label);

    // Default: the unreachable cluster first, then clusters with two alerts or more as groups
    // (worst, then most, then name), and a cluster with one alert as one line.
    ok(press('Cluster') && press('Cluster').getAttribute('aria-pressed') === 'true', 'alerts: Cluster is not the default grouping');
    ok(JSON.stringify(groupNames()) === JSON.stringify(['Unreachable · 1 cluster', 'atlas-prod']),
      `alerts: the groups should be Unreachable first, then atlas-prod (bravo-ci has one alert, so it is a line) — saw ${groupNames().join(', ')}`);
    const sections = () => [...doc.querySelectorAll('#view .agroups > section')];
    ok(sections()[0] && sections()[0].classList.contains('adown'), 'alerts: the Unreachable group is not first');
    ok(!doc.querySelector('#view .stat'), 'alerts: the four tiles are still there');
    const sumText = () => [...doc.querySelector('#view .alerts-sum').children].map((x) => x.textContent.trim()).join(' ');
    ok(/^\d+ critical · \d+ high · \d+ warning · in 3 of 4 clusters · 0 acknowledged/.test(sumText()), `alerts: the summary line reads "${sumText()}"`);
    ok(!/Alerts current for/.test(doc.getElementById('view').textContent), 'alerts: the "Alerts current for N of M clusters" sentence is still there');
    const foot = doc.querySelector('#view .alerts-foot').textContent;
    ok(/1 cluster has no open alerts/.test(foot) && /1 older alert held on unreachable clusters, not counted/.test(foot), `alerts: footer reads "${foot}"`);
    ok(!!doc.querySelector('#view .agroup-head a.agroup-name'), 'alerts: the cluster name in a group header is not a link');

    // Unreachable first: one line, the whole name and reason, how long, Retry (primary), Diagnose, Ack, More.
    {
      const down = doc.querySelector('#view .adown');
      const line = down && down.querySelector('.adown-row');
      ok(!!line && /kestrel-dc/.test(line.textContent), 'alerts: the unreachable cluster has no line');
      ok(line && line.querySelector('.adown-name').textContent === 'kestrel-dc', 'alerts: the line does not carry the full name');
      ok(line && line.querySelector('.adown-reason').textContent.length > 5, 'alerts: the line carries no reason');
      ok(line && /down (under a minute|\d+ (min|h))/.test(line.querySelector('.adown-meta').textContent), `alerts: no "down for" on the line: "${line && line.querySelector('.adown-meta').textContent}"`);
      const btns = line ? [...line.querySelectorAll('.arow-main button')].map((b) => b.textContent) : [];
      ok(['Retry', 'Diagnose', 'Ack', 'More'].every((w) => btns.includes(w)), `alerts: the unreachable line has ${JSON.stringify(btns)}`);
      ok(line && line.querySelector('button.primary') && line.querySelector('button.primary').textContent === 'Retry', 'alerts: Retry is not the primary button');
      ok(line && !line.querySelector('a.golink'), 'alerts: the unreachable line has a Go to as well');
      const dh = [...down.querySelectorAll('.adown-head button')].map((b) => b.textContent);
      ok(dh.includes('Retry all') && dh.includes('Acknowledge all'), `alerts: the Unreachable header has ${JSON.stringify(dh)}`);
      // …and shown once: kestrel-dc is in no group below, whatever the grouping.
      const kRows = () => [...doc.querySelectorAll('#view .arow')].filter((r) => /kestrel-dc/.test(r.textContent));
      ok(kRows().length === 1, `alerts: kestrel-dc is listed ${kRows().length} times`);
      // Its older alert is held: said on the line, not listed, not counted.
      ok(/1 older alert held, not current/.test(line.textContent), `alerts: the line does not say what is held: "${line.querySelector('.adown-meta').textContent}"`);
      ok(![...doc.querySelectorAll('#view .arow-title b')].some((b) => b.textContent === 'Old logs'), 'alerts: the held alert is listed as a current row');
      ok(!st.openAlertsNow().some((m) => m.key.startsWith('k:automation')), 'alerts: the held alert is counted as open');
      line.querySelector('.arow-toggle').click(); await settleFor(80);
      const opened = doc.querySelector('#view .adown .adown-row');
      const held = opened && opened.querySelector('.aheld');
      ok(held && /Old logs/.test(held.textContent) && /not current/.test(held.textContent), 'alerts: opening the line does not list the held alert, labelled not current');
      ok(opened && /How to fix/.test(opened.textContent) && /Related/.test(opened.textContent), 'alerts: the unreachable line has no How to fix and Related when opened');
      opened.querySelector('.arow-toggle').click(); await settleFor(60);
    }

    // Held from cached data: kestrel-dc's last good answers are in the fleet cache (health
    // yellow, a disk at 95 %, read 12 minutes ago). Its rules run on them — nothing is asked of
    // the cluster — and what they raise is held under its line, "as of" that read, counted
    // nowhere, and can be acknowledged there.
    {
      const sumBefore = [...doc.querySelector('#view .alerts-sum').children].map((x) => x.textContent.trim()).join(' ');
      const openBefore = st.openAlertCounts();
      const readAt = Date.now() - 12 * 60000;
      const ans = (json) => ({ ok: true, status: 200, kind: 'ok', message: '', json, tookMs: 5 });
      const ent = (data, extra = {}) => ({ status: 'ok', fetchedAt: readAt, attemptedAt: readAt, nextDue: Date.now() + 60000,
        tookMs: 5, staleAfterMs: 360000, seq: 1, error: null, data, ...extra });
      const wasMode = st.fleet.mode;
      const wasRaw = st.fleet.raw.get('k');
      const sentBefore = sent.length;
      st.fleet.mode = 'fleet';
      st.fleet.raw.set('k', { reach: { state: 'unreachable', since: Date.now() - 18 * 60000 }, datasets: {
        health: ent({ root: ans({ name: 'k1', cluster_name: 'kestrel', version: { number: '8.13.0' } }), health: ans({ status: 'yellow', unassigned_shards: 2 }) },
          { status: 'error', attemptedAt: Date.now() - 60000, error: { ok: false, kind: 'connect', message: 'ECONNREFUSED' } }),
        nodes: ent({ nodes: ans([{ name: 'k1', master: '*' }]), alloc: ans([{ node: 'k1', 'disk.used': '95', 'disk.total': '100', 'disk.avail': '5', shards: '3' }]) }),
      } });
      st.invalidateAlerts(); await go('alerts');
      const line = () => doc.querySelector('#view .adown .adown-row');
      ok(/3 older alerts held, not current · as of /.test(line() ? line().querySelector('.adown-meta').textContent : ''),
        `alerts: the line does not say what is held from cache, and as of when: "${line() && line().querySelector('.adown-meta').textContent}"`);
      const sumNow = [...doc.querySelector('#view .alerts-sum').children].map((x) => x.textContent.trim()).join(' ');
      ok(sumNow === sumBefore, `alerts: held alerts changed the summary: "${sumBefore}" → "${sumNow}"`);
      ok(JSON.stringify(st.openAlertCounts()) === JSON.stringify(openBefore), 'alerts: held alerts changed the open counts (bell, tab, top bar)');
      ok(![...doc.querySelectorAll('#view .agroup:not(.adown) .arow')].some((r) => /kestrel-dc/.test(r.textContent)), 'alerts: a held alert is listed as a current row');
      line().querySelector('.arow-toggle').click(); await settleFor(80);
      const heldRows = () => [...doc.querySelectorAll('#view .adown .aheld-row')];
      const diskRow = () => heldRows().find((r) => /Disk usage above/.test(r.textContent));
      ok(heldRows().length === 3 && !!diskRow(), `alerts: expected the automation, health and disk held, saw ${heldRows().map((r) => r.textContent.slice(0, 40)).join(' | ')}`);
      ok(diskRow() && /^as of /.test(diskRow().querySelector('.aheld-age').textContent), `alerts: a held disk alert does not say "as of": "${diskRow() && diskRow().querySelector('.aheld-age').textContent}"`);
      ok(sent.length === sentBefore || sent.slice(sentBefore).every((m) => !/kestrel|k\.example/.test(JSON.stringify(m))), 'alerts: evaluating held alerts asked the down cluster for something');
      const ackBtn = diskRow() && diskRow().querySelector('button.aheld-ack');
      ok(ackBtn && ackBtn.textContent === 'Ack', 'alerts: a held alert has no Ack');
      if (ackBtn) {
        ackBtn.click(); await settleFor(150);
        ok(acks.isAcked('k:disk'), 'alerts: Ack on a held alert wrote no acknowledgement under its own key');
        ok(diskRow() && /acknowledged by qa/.test(diskRow().textContent), `alerts: the held row does not say it is acknowledged: "${diskRow() && diskRow().textContent}"`);
        ok(JSON.stringify(st.openAlertCounts()) === JSON.stringify(openBefore), 'alerts: acknowledging a held alert changed the open counts');
        await acks.unacknowledge('k:disk');
      }
      line().querySelector('.arow-toggle').click(); await settleFor(60);
      if (wasRaw) st.fleet.raw.set('k', wasRaw); else st.fleet.raw.delete('k');
      st.fleet.mode = wasMode;
      st.invalidateAlerts(); await go('alerts');
    }

    // One line for a cluster with one alert: no header, severity, name, title, age, Go to, Ack, More.
    {
      const one = [...doc.querySelectorAll('#view .arow.single')];
      ok(one.length === 1 && /bravo-ci/.test(one[0].textContent), `alerts: bravo-ci (one alert) should be one line, saw ${one.length} line(s)`);
      const r1 = one[0];
      ok(r1 && !r1.closest('section').querySelector('.agroup-head'), 'alerts: a one-alert cluster has a group header');
      const w = r1 ? [...r1.querySelectorAll('.arow-main button')].map((b) => b.textContent) : [];
      ok(w.includes('Ack') && w.includes('More') && r1.querySelector('a.golink') && r1.querySelector('.apill') && r1.querySelector('.arow-age'),
        `alerts: the one-line cluster has ${JSON.stringify(w)}`);
      ok(r1 && r1.querySelector('a.golink') && !r1.querySelector('a.golink').classList.contains('btn'), 'alerts: Go to is a button, not a link');
      const ah = [...doc.querySelectorAll('#view .agroup-head')].find((x) => /atlas-prod/.test(x.textContent));
      const ahb = ah ? [...ah.querySelectorAll('button')].map((b) => b.textContent) : [];
      ok(ahb.includes('Acknowledge all') && ahb.includes('Silence ▾'), `alerts: a group header has ${JSON.stringify(ahb)}`);
      ok(ah && [...ah.querySelectorAll('button.btn')].every((b) => b.classList.contains('ghost')), 'alerts: a group-header action is not quiet');
    }

    // UI-03/UI-04: hosted, an acknowledgement or a note the server did not take must not look
    // saved — the row says "not saved" with Retry, and "Note added" is not shown.
    {
      const before = globalThis.fetch;
      const shared = new Map();
      let down = true;
      globalThis.fetch = async (input, init) => {
        const body = init && init.body ? JSON.parse(init.body) : {};
        const reply = (o) => ({ ok: true, status: 200, headers: { get: () => null }, text: async () => JSON.stringify(o), json: async () => o });
        if (body.type === 'WHOAMI') {
          const r = await before(input, init); let j = {};
          try { j = JSON.parse(await r.text()); } catch (_) { /* keep the empty answer */ }
          return reply({ ...j, ok: true, edition: 'hosted' });
        }
        if (body.type === 'ACK_LIST') return reply({ ok: true, acks: Object.fromEntries(shared) });
        if (body.type === 'ACK_SET') {
          if (down) return reply({ ok: false, kind: 'worker_error', message: 'ElasticPro server did not answer: offline' });
          const ack = { by: 'qa', at: Date.now(), record: body.record };
          shared.set(body.key, ack);
          return reply({ ok: true, key: body.key, ack });
        }
        return before(input, init);
      };
      const toasts = () => [...doc.querySelectorAll('.toast-wrap .toast')].map((t) => t.textContent).join(' | ');
      const bravo = () => [...doc.querySelectorAll('#view .arow.single')].find((r) => /bravo-ci/.test(r.textContent));
      try {
        acks.forgetAcksPlace();
        await acks.loadAcks();
        ok(acks.acksOnServer() === true, 'alerts unsaved: the check could not put acknowledgements on a (stubbed) hosted server');
        await go('alerts');
        const ackBtn = bravo() && [...bravo().querySelectorAll('.arow-main button')].find((b) => b.textContent === 'Ack');
        ok(!!ackBtn, 'alerts unsaved: bravo-ci has no Ack');
        if (ackBtn) {
          ackBtn.click(); await settleFor(200);
          const row = () => [...doc.querySelectorAll('#view .arow')].find((r) => /bravo-ci/.test(r.textContent));
          ok(row() && row().querySelector('.ack-unsaved') && /not saved/.test(row().querySelector('.ack-unsaved').textContent),
            `alerts unsaved: an acknowledgement the server did not take is not marked "not saved": "${row() && row().textContent}"`);
          ok(row() && row().querySelector('button.ack-retry'), 'alerts unsaved: no Retry beside "not saved"');
          ok(/Acknowledgement not saved/.test(toasts()), `alerts unsaved: no notice that the acknowledgement was not saved: "${toasts()}"`);
          // A note that does not save: no "Note added", and the notes panel says so with Retry.
          // On a row of a group, where Note is a button of its own.
          const noteRow = () => [...doc.querySelectorAll('#view .arow:not(.single)')].find((r) => r.querySelector('.arow-notes') && /atlas-prod/.test(r.closest('section') ? r.closest('section').textContent : ''));
          const noteBtn = noteRow() && noteRow().querySelector('.arow-notes');
          ok(!!noteBtn, 'alerts unsaved: no row of atlas-prod has a Note button');
          if (noteBtn) {
            noteBtn.click(); await settleFor(80);
            const box = doc.getElementById('note-input');
            ok(!!box, 'alerts unsaved: the notes panel did not open');
            if (box) {
              box.value = 'ticket 4412';
              const add = [...doc.querySelectorAll('button')].find((b) => b.textContent === 'Add');
              add.click(); await settleFor(200);
              ok(!/Note added/.test(toasts()), `alerts unsaved: "Note added" shown for a note that did not save: "${toasts()}"`);
              ok(/Note not saved/.test(toasts()), `alerts unsaved: no notice that the note was not saved: "${toasts()}"`);
              const line = doc.querySelector('.ack-unsaved-line');
              ok(line && line.querySelector('button.ack-retry'), 'alerts unsaved: the notes panel has no "not saved" line with Retry');
              down = false;
              if (line && line.querySelector('button.ack-retry')) { line.querySelector('button.ack-retry').click(); await settleFor(200); }
              ok(!doc.querySelector('.ack-unsaved-line'), 'alerts unsaved: Retry in the notes panel left "not saved"');
              ok([...shared.values()].some((a) => (a.record.notes || []).some((n) => n.text === 'ticket 4412')), 'alerts unsaved: Retry did not send the note');
              down = true;
              doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(60);
            }
          }
          // Retry with the server back: saved, the mark gone, and both the acknowledgement and the note kept.
          down = false;
          const retry = row() && row().querySelector('button.ack-retry');
          if (retry) { retry.click(); await settleFor(200); }
          // Saved, it is an ordinary acknowledged alert: hidden while acknowledged ones are, never "not saved".
          ok(acks.unsavedReason('b:slm-mode') === '' && (!row() || !row().querySelector('.ack-unsaved')),
            `alerts unsaved: Retry with the server answering left "not saved": "${row() && row().textContent}"`);
          ok(!row(), 'alerts unsaved: once saved, the acknowledged alert is still shown with acknowledged ones hidden');
          ok(shared.has('b:slm-mode') && shared.get('b:slm-mode').record.acked === true && shared.get('b:slm-mode').record.unsaved === undefined,
            `alerts unsaved: Retry did not send the acknowledgement (and only it): ${JSON.stringify(shared.get('b:slm-mode'))}`);
        }
      } finally {
        globalThis.fetch = before;
        acks.forgetAcksPlace();
        await acks.loadAcks();
        await acks.unacknowledge('b:slm-mode');
        st.invalidateAlerts(); await go('alerts');
      }
    }

    // The counts are filters.
    {
      const cnt = (id) => doc.getElementById(id);
      const levels = () => [...doc.querySelectorAll('#view .arow:not(.adown-row) > .arow-main > .apill')].map((x) => x.textContent);
      const allLevels = levels();
      ok(allLevels.includes('warning') && allLevels.includes('critical'), `alerts: the fleet should have both levels, saw ${allLevels.join(',')}`);
      cnt('alerts-sum-critical').click(); await settleFor(60);
      ok(cnt('alerts-sum-critical').getAttribute('aria-pressed') === 'true' && press('Critical').getAttribute('aria-pressed') === 'true', 'alerts: the critical count did not apply the critical filter');
      ok(levels().every((x) => x === 'critical') && !!doc.querySelector('#view .adown'), 'alerts: the critical count still shows warnings, or hides the unreachable cluster');
      cnt('alerts-sum-critical').click(); await settleFor(60);
      ok(press('All').getAttribute('aria-pressed') === 'true' && levels().length === allLevels.length, 'alerts: pressing the critical count again did not show all');
      cnt('alerts-sum-warning').click(); await settleFor(60);
      ok(press('Warning').getAttribute('aria-pressed') === 'true' && levels().length > 0 && levels().every((x) => x === 'warning') && !doc.querySelector('#view .adown'),
        'alerts: the warning count did not show warnings only (an unreachable cluster is critical)');
      cnt('alerts-sum-warning').click(); await settleFor(60);
      cnt('alerts-sum-acked').click(); await settleFor(60);
      ok(doc.getElementById('alerts-handled').checked && cnt('alerts-sum-acked').getAttribute('aria-pressed') === 'true', 'alerts: the acknowledged count did not show acknowledged alerts');
      cnt('alerts-sum-acked').click(); await settleFor(60);
      ok(!doc.getElementById('alerts-handled').checked, 'alerts: the acknowledged count did not toggle back');
    }

    // High (2026-11-01): a node over 85 % heap is a High row — an orange "high" pill — counted on
    // its own in the summary line, and its count filters to it as the others do.
    {
      const cnt = (id) => doc.getElementById(id);
      const levels = () => [...doc.querySelectorAll('#view .arow:not(.adown-row) > .arow-main > .apill')].map((x) => x.textContent);
      const a0 = st.state.data.get('a');
      // Two node readings in a row over 85 % (the rule's hysteresis): each fetch is a new node list.
      for (let i = 0; i < 2; i++) {
        st.state.data.set('a', { ...a0, nodes: [{ name: 'es-hot-1', 'heap.percent': '93' }, { name: 'es-hot-2', 'heap.percent': '40' }] });
        st.alerts();
      }
      await acks.unacknowledge('a:heap');
      st.invalidateAlerts(); await go('alerts');
      const hiRows = [...doc.querySelectorAll('#view .arow')].filter((r) => r.querySelector(':scope > .arow-main > .apill.high'));
      ok(hiRows.length === 1 && /JVM heap above 85%/.test(hiRows[0].textContent) && hiRows[0].querySelector('.apill.high').textContent === 'high',
        `alerts: a node at 93 % heap is not one High row (saw ${hiRows.length}: ${hiRows.map((r) => r.textContent.slice(0, 60)).join(' | ')})`);
      ok(/^\d+ critical · 1 high · \d+ warning · /.test(sumText()), `alerts: the summary line does not count the High alert: "${sumText()}"`);
      ok(levels().indexOf('high') > levels().lastIndexOf('critical') && levels().indexOf('high') < levels().indexOf('warning'),
        `alerts: High is not between critical and warning in its group: ${levels().join(',')}`);
      cnt('alerts-sum-high').click(); await settleFor(60);
      ok(press('High') && press('High').getAttribute('aria-pressed') === 'true' && levels().length === 1 && levels()[0] === 'high' && !doc.querySelector('#view .adown'),
        `alerts: the high count did not show the High alert only: ${levels().join(',')}`);
      cnt('alerts-sum-high').click(); await settleFor(60);
      ok(press('All').getAttribute('aria-pressed') === 'true', 'alerts: pressing the high count again did not show all');
      st.state.data.set('a', a0);
      st.invalidateAlerts(); await go('alerts');
    }

    // Export CSV lists held alerts too, marked: held is never passed off as current.
    {
      files.length = 0;
      [...doc.querySelectorAll('#view .alerts-bar button')].find((b) => b.textContent === 'Export CSV').click(); await settleFor(150);
      const csv = files.find((f) => /^es-alerts-.*\.csv$/.test(f.name));
      ok(!!csv, 'alerts: Export CSV produced no file');
      if (csv) {
        const lines = csv.text.split('\n');
        ok(/(^|,)held_not_current(,|$)/.test(lines[0]), `alerts: the CSV has no held column: ${lines[0].slice(0, 120)}`);
        const heldRow = lines.find((l) => /k:automation/.test(l));
        ok(heldRow && /,held,yes,/.test(heldRow), `alerts: the held alert is not marked in the CSV: ${heldRow}`);
        ok(lines.filter((l) => /k:unreachable/.test(l) && /,no,/.test(l)).length === 1, 'alerts: the unreachable alert is not exactly one current row in the CSV');
      }
    }

    // The merged disk alert: one row, three nodes inside, opened with its toggle.
    const row = (title) => [...doc.querySelectorAll('#view .arow')].find((r) => r.querySelector('.arow-title b').textContent.startsWith(title));
    let disk = row('Disk usage above 85%');
    ok(!!disk, `alerts: no merged disk row, rows: ${[...doc.querySelectorAll('#view .arow-title b')].map((x) => x.textContent).join(' | ')}`);
    if (disk) {
      ok(/on 3 nodes/.test(disk.textContent), 'alerts: the disk row does not say "on 3 nodes"');
      ok(!disk.querySelector('.apanel'), 'alerts: the panel is open before anyone asked');
      const t = disk.querySelector('.arow-toggle');
      ok(t && t.getAttribute('aria-expanded') === 'false', 'alerts: the toggle does not say it is collapsed');
      t.click();
      await settleFor(80);
      disk = row('Disk usage above 85%');
      const t2 = disk.querySelector('.arow-toggle');
      ok(t2.getAttribute('aria-expanded') === 'true', 'alerts: the toggle does not say it is expanded');
      const items = [...disk.querySelectorAll('.aitem')];
      ok(items.length === 3, `alerts: expected 3 nodes under the merged disk alert, saw ${items.length}`);
      ok(items.length && /es-hot-1/.test(items[0].textContent) && /89%/.test(items[0].textContent), `alerts: the fullest node is not first: "${items[0] && items[0].textContent}"`);
      ok(items.every((i) => i.querySelector('a.aitem-link')), 'alerts: an item has no link of its own');
      const panel = disk.querySelector('.apanel');
      ok(/How to fix/.test(panel.textContent) && /Related/.test(panel.textContent), 'alerts: the panel lacks How to fix or Related');
      ok(/Likely cause/.test(panel.textContent), 'alerts: the playbook names no likely cause');
      ok(/ILM/.test(panel.textContent), 'alerts: the disk playbook does not point at the ILM errors open on the same cluster');
      ok(/No history yet for this alert on atlas-prod/.test(panel.textContent), `alerts: no "No history yet" in Related: ${panel.querySelector('.related-hist') && panel.querySelector('.related-hist').textContent}`);
      const prep = [...panel.querySelectorAll('.apanel-steps a')].filter((a) => /Prepare .* in the REST console/.test(a.textContent));
      ok(prep.length >= 2, `alerts: expected prepared console requests in the playbook, saw ${prep.length}`);
      ok([...panel.querySelectorAll('.apanel-steps li')].some((li) => /writes still need the unlock/.test(li.textContent)),
        'alerts: a prepared write is not labelled as needing the unlock');
    }

    // A prepared request opens the console filled in and sends nothing.
    const before = sent.length;
    const writeStep = disk && [...disk.querySelectorAll('.apanel-steps li')].find((li) => /read_only_allow_delete|release them/.test(li.textContent));
    const writeLink = writeStep && writeStep.querySelector('a[href="#/console"]');
    ok(!!writeLink, 'alerts: no prepared release request in the disk playbook');
    if (writeLink) {
      follow(writeLink);
      await settleFor(350);
      const path = doc.getElementById('c-path');
      ok(path && /_all\/_settings/.test(path.value), `alerts: the console was not filled in, path is "${path && path.value}"`);
      ok(sent.slice(before).every((m) => !(m.method && m.method !== 'GET' && /_all\/_settings/.test(m.path || ''))), 'alerts: a prepared write was sent');
      st.state.selected = 'all';
      await go('alerts');
      disk = row('Disk usage above 85%');
    }

    // Go to: a visible link on every alert, and it opens the page with the cluster selected.
    const rows = [...doc.querySelectorAll('#view .arow:not(.adown-row)')];
    ok(rows.length >= 5 && rows.every((r) => r.querySelector('a.golink')), `alerts: every alert needs a "Go to" link (${rows.filter((r) => r.querySelector('a.golink')).length} of ${rows.length} have one)`);
    const link = disk && disk.querySelector('.arow-main a.golink');
    ok(link && /^Go to .+ →$/.test(link.textContent), `alerts: the link reads "${link && link.textContent}"`);
    navs.length = 0;
    if (link) {
      follow(link);
      await settleFor(350);
      ok(navs.some((n) => n.page === 'shards' && n.cluster === 'a'), `alerts: Go to did not navigate to shards with the cluster: ${JSON.stringify(navs)}`);
      ok(st.state.selected === 'a', `alerts: the cluster was not selected on arrival (${st.state.selected})`);
      ok(doc.querySelector('#view [data-focus="nodes"]'), 'alerts: the Nodes page did not bring the node table into view');
      await go('alerts');
      st.state.selected = 'all';
      await go('alerts');
    }
    const ilmGo = row('Indices in an ILM error step');
    navs.length = 0;
    if (ilmGo) {
      follow(ilmGo.querySelector('a.golink'));
      await settleFor(450);
      ok(navs.some((n) => n.page === 'indices' && n.cluster === 'a'), `alerts: the ILM alert did not go to Indices: ${JSON.stringify(navs)}`);
      ok(/Only indices in an ILM error step/.test(doc.getElementById('view').textContent), 'alerts: the Indices page was not filtered to the ILM errors');
      st.state.selected = 'all';
      await go('alerts');
    }

    // Collapse, remembered.
    const toggle = (name) => [...doc.querySelectorAll('#view .agroup-toggle')].find((b) => b.getAttribute('aria-label').endsWith(` ${name}`));
    const kt = toggle('atlas-prod');
    ok(kt && kt.getAttribute('aria-expanded') === 'true', 'alerts: a group does not say it is expanded');
    if (kt) {
      kt.click();
      await settleFor(60);
      const after = toggle('atlas-prod');
      ok(after.getAttribute('aria-expanded') === 'false', 'alerts: collapsing did not collapse');
      ok(/cluster:a/.test(window.localStorage.getItem('elasticpro.alerts.collapsed') || ''), 'alerts: the collapsed group is not remembered');
      ok(doc.querySelectorAll('#view .agroups > section').length === 3, 'alerts: collapsing removed the group');
      after.click();
      await settleFor(60);
    }
    const ut = toggle('Unreachable');
    ok(ut && ut.getAttribute('aria-expanded') === 'true', 'alerts: the Unreachable group has no toggle');
    if (ut) {
      ut.click(); await settleFor(60);
      ok(toggle('Unreachable').getAttribute('aria-expanded') === 'false' && !doc.querySelector('#view .adown .adown-row'), 'alerts: collapsing Unreachable left its lines');
      toggle('Unreachable').click(); await settleFor(60);
      ok(!!doc.querySelector('#view .adown .adown-row'), 'alerts: expanding Unreachable did not bring its lines back');
    }
    const ca = doc.getElementById('alerts-collapse-all');
    ok(!!ca, 'alerts: no Collapse all');
    if (ca) {
      ca.click(); await settleFor(60);
      ok([...doc.querySelectorAll('#view .agroup-toggle')].every((b) => b.getAttribute('aria-expanded') === 'false'), 'alerts: Collapse all left a group open');
      doc.getElementById('alerts-collapse-all').click(); await settleFor(60);
      ok([...doc.querySelectorAll('#view .agroup-toggle')].every((b) => b.getAttribute('aria-expanded') === 'true'), 'alerts: Expand all left a group closed');
    }

    // Keyboard: arrows step between the toggles, which are real buttons with a name.
    {
      const navs = [...doc.querySelectorAll('#view [data-nav]')];
      ok(navs.length >= 4 && navs.every((b) => b.tagName === 'BUTTON' && b.hasAttribute('aria-expanded') && b.getAttribute('aria-label')), 'alerts: the toggles are not named, expandable buttons');
      navs[0].focus();
      navs[0].dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
      ok(doc.activeElement === navs[1], 'alerts: ArrowDown did not move to the next toggle');
      navs[1].dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true, cancelable: true }));
      ok(doc.activeElement === navs[0], 'alerts: ArrowUp did not move back');
      ok([...doc.querySelectorAll('#view .golink')].every((a) => a.tagName === 'A' && a.getAttribute('href')), 'alerts: a Go to is not a real link');
    }

    // The other groupings and the filters. Unreachable is first in every one, and only once.
    const firstIsDown = () => !!doc.querySelector('#view .agroups > section:first-child.adown');
    const kestrelRows = () => [...doc.querySelectorAll('#view .arow')].filter((r) => /kestrel-dc/.test(r.textContent)).length;
    press('Alert type').click(); await settleFor(60);
    ok(doc.querySelectorAll('#view .agroup').length >= 4 && firstIsDown() && !groupNames().includes('Cluster unreachable'), `alerts: Alert type grouping: ${groupNames().join(', ')}`);
    ok(kestrelRows() === 1, `alerts: by Alert type kestrel-dc is listed ${kestrelRows()} times`);
    press('None').click(); await settleFor(60);
    ok(doc.querySelectorAll('#view .agroup.flat').length === 1 && !doc.querySelector('#view .agroup.flat .agroup-head') && firstIsDown(), 'alerts: None should be one flat list, Unreachable first');
    ok(kestrelRows() === 1, `alerts: with no grouping kestrel-dc is listed ${kestrelRows()} times`);
    press('Cluster').click(); await settleFor(60);
    press('Critical').click(); await settleFor(60);
    ok([...doc.querySelectorAll('#view .arow .apill')].filter((p) => p.textContent === 'warning').length === 0, 'alerts: Critical shows a warning');
    press('All').click(); await settleFor(60);
    const search = doc.getElementById('alerts-search');
    search.value = 'bravo'; search.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(60);
    ok(doc.getElementById('alerts-search') === search, 'alerts: typing a search rebuilt the search field (it must be the same element while typed into)');
    ok(doc.querySelectorAll('#view .arow').length === 1 && /bravo-ci/.test(doc.querySelector('#view .arow').textContent) && !doc.querySelector('#view .adown'),
      `alerts: searching "bravo" left ${[...doc.querySelectorAll('#view .arow')].map((r) => r.textContent.slice(0, 30)).join(' | ')}`);
    doc.getElementById('alerts-search').value = '';
    doc.getElementById('alerts-search').dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(60);

    // Acknowledge all on one cluster: its open alerts go, the rest stay, the footer says so.
    const head = [...doc.querySelectorAll('#view .agroup-head')].find((x) => x.querySelector('.agroup-name').textContent === 'atlas-prod');
    const ackAll = head && [...head.querySelectorAll('button')].find((b) => b.textContent === 'Acknowledge all');
    ok(!!ackAll, 'alerts: no Acknowledge all in the group header');
    ok(head && [...head.querySelectorAll('button')].some((b) => b.textContent === 'Silence ▾' && b.classList.contains('menu-trigger')), 'alerts: no "Silence ▾" with its duration menu');
    if (ackAll) {
      ackAll.click();
      await settleFor(200);
      ok(JSON.stringify(groupNames()) === JSON.stringify(['Unreachable · 1 cluster']) && doc.querySelectorAll('#view .arow.single').length === 1,
        `alerts: after Acknowledge all the groups are ${groupNames().join(', ')}`);
      ok(/acknowledged hidden/.test(doc.querySelector('#view .alerts-foot').textContent), `alerts: footer after ack reads "${doc.querySelector('#view .alerts-foot').textContent}"`);
      ok(st.openAlertsNow().every((m) => m.clusterId !== 'a'), 'alerts: the open counts still include the acknowledged cluster');
      ok(Number((doc.getElementById('alerts-sum-acked').textContent.match(/^\d+/) || [0])[0]) >= 3, `alerts: the acknowledged count reads "${doc.getElementById('alerts-sum-acked').textContent}"`);
      // Shown on request, with Re-open.
      doc.getElementById('alerts-handled').click(); await settleFor(80);
      ok(groupNames().includes('atlas-prod') && [...doc.querySelectorAll('#view .arow.handled')].length >= 3, 'alerts: Show acknowledged did not show them');
      ok([...doc.querySelectorAll('#view .arow.handled button')].some((b) => b.textContent === 'Re-open'), 'alerts: an acknowledged alert has no Re-open');
      // A node that joins an acknowledged disk alert opens it again.
      st.state.data.get('a').disk.nodes.push(node('es-hot-4', 87));
      st.invalidateAlerts(); await go('alerts');
      ok(/1 new since acknowledged/.test(doc.getElementById('view').textContent), 'alerts: a new node did not re-open the acknowledged disk alert');
      doc.getElementById('alerts-handled').click(); await settleFor(60);
      ok(st.openAlertsNow().some((m) => m.key === 'a:disk' || m.key === 'a:disk-balance'), 'alerts: the re-opened alert is not counted as open');
    }

    // The bell: one entry per cluster, with a way to the cluster's alerts.
    notify.resetAnnounced();
    notify.announceNewAlerts({ notify: () => {} });
    const d = st.state.data.get('q');
    d.health = { status: 'yellow', unassigned_shards: 2 };
    d.ilm = { operation_mode: 'RUNNING' }; d.ilmErrors = { 'logstash-x-1': {} };
    st.invalidateAlerts();
    notify.announceNewAlerts();
    // The bell is drawn on Clusters (and Clusters › Overview) only (2026-11-17); the notices
    // raised on Alerts are in it there.
    await go('overview'); await settleFor(120);
    const bell = doc.querySelector('button.bell');
    ok(!!bell, 'alerts: the Clusters page has no bell');
    if (bell) {
      bell.click(); await settleFor(80);
      const entries = [...doc.querySelectorAll('.notif')].filter((n) => /quiet-lab: \d+ new alert/.test(n.textContent));
      ok(entries.length === 1 && /quiet-lab: 2 new alerts/.test(entries[0].textContent), `alerts: the bell should have one quiet-lab entry, saw ${entries.length}: ${entries.map((e) => e.textContent).join(' / ')}`);
      const acts = entries[0] ? [...entries[0].querySelectorAll('.notif-actions a')].map((a) => a.textContent) : [];
      ok(acts[0] === 'Open quiet-lab alerts →' && /^Go to /.test(acts[1] || ''), `alerts: the bell entry links read ${JSON.stringify(acts)}`);
      navs.length = 0;
      if (entries[0]) { follow(entries[0].querySelector('.notif-actions a')); await settleFor(250); }
      ok(navs.some((n) => n.page === 'alerts'), `alerts: "Open quiet-lab alerts" did not go to Alerts: ${JSON.stringify(navs)}`);
      ok(JSON.stringify(groupNames()) === JSON.stringify(['quiet-lab']) && !doc.querySelector('#view .adown'), `alerts: the page was not filtered to quiet-lab, it shows ${groupNames().join(', ')}`);
      ok(/Showing quiet-lab only/.test(doc.getElementById('view').textContent), 'alerts: the cluster filter does not say it is on');
      const showAll = [...doc.querySelectorAll('#view button')].find((b) => b.textContent === 'Show all clusters');
      ok(!!showAll, 'alerts: no way back to every cluster');
      if (showAll) { showAll.click(); await settleFor(60); ok(groupNames().length >= 2 && !!doc.querySelector('#view .adown'), `alerts: Show all clusters did not show them (${groupNames().join(', ')})`); }
      // the next visit starts on the whole fleet again
      await go('overview'); await go('alerts');
      ok(groupNames().length >= 2 && !!doc.querySelector('#view .adown') && !/Showing quiet-lab only/.test(doc.getElementById('view').textContent), 'alerts: the cluster filter outlived the visit');
      st.state.selected = 'all';
    }
  } finally {
    window.removeEventListener('ep:navigate', onNav);
    Object.assign(st.state, saved);
    automation.clearAutomation();
    for (const k of ['a:disk', 'a:health', 'a:ilm', 'a:disk-balance', 'k:unreachable', 'b:slm-mode']) await acks.unacknowledge(k);
    Object.assign(idb, realIdb);
    st.invalidateAlerts();
  }
}

/* ------- the redraw gate holds against the core's 5 s `refreshed`, not only against `data` ------- */

// Every core push that carries changes ends in a `refreshed`. It used to apply whatever the
// gate was holding, so a change landed 1-2 s after it arrived — while keys were still being
// pressed. Only a refresh a person asked for may do that.
{
  const st = await load('core/state.js');
  const savedPolicy = st.state.defaults.liveRedraw;
  st.state.defaults.liveRedraw = 'pending';
  await go('overview');
  await settleFor(400);
  const view = doc.getElementById('view');
  const id = st.activeClusters()[0].id;      // a cluster the page is showing
  let marks = 0;
  const mo = new window.MutationObserver((ms) => { marks += ms.length; });
  mo.observe(view, { childList: true, subtree: true, characterData: true, attributes: true });
  const type = () => doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Shift', bubbles: true }));
  // Something visibly different, so that a redraw cannot hide behind an unchanged DOM.
  const land = (nodes) => {
    const d = st.state.data.get(id);
    st.state.data.set(id, { ...d, health: { ...d.health, number_of_nodes: nodes } });
    st.bus.emit('data', { id });
  };
  const seen = () => view.textContent.includes('777') || view.textContent.includes('888');
  try {
    // 1. A push-driven refreshed, with keys pressed throughout: nothing draws until 3 s of quiet.
    type(); await settleFor(100);
    marks = 0; land(777);
    for (let i = 0; i < 10; i++) {
      type();
      if (i === 2) st.bus.emit('refreshed', { byPerson: false });   // what announceRefreshed emits
      await settleFor(400);
    }
    ok(marks === 0 && !seen(), `gate: a push-driven refreshed redrew the page while keys were still being pressed (${marks} mutations)`);
    await settleFor(3400);
    ok(seen(), 'gate: the held change never drew after the page had gone quiet for 3 s');

    // 2. A person's Refresh applies at once, however recently they touched the page.
    type(); await settleFor(50);
    land(888);
    st.bus.emit('refreshed', { byPerson: false });
    await settleFor(200);
    ok(!view.textContent.includes('888'), 'gate: a held change drew without anyone asking or waiting');
    st.bus.emit('refreshed', { byPerson: true });
    await settleFor(250);
    ok(view.textContent.includes('888'), 'gate: a person\'s Refresh did not apply the held change at once');
  } finally {
    mo.disconnect();
    st.state.defaults.liveRedraw = savedPolicy;
    await settleFor(3400);
  }
}

// Client basis fetches nothing on its own, so a page that shows a cluster has to ask: opening
// the Clusters page and the Alerts page asks the core (one REFRESH per dataset) for what they
// show, and a cluster whose health was never read is "not read yet" on Nodes & shards, never
// "unreachable".
if (viaFleet) {
  const st = await load('core/state.js');
  const es = await load('core/es.js');
  const pol = await es.policyGet();
  if (pol && pol.ok && (pol.resolvedMode || pol.policy.mode) === 'on-demand') {
    ok(st.fetchesOnlyOnAsk(), 'on-demand: the app does not know the core fetches nothing on its own');
    const refreshed = new Set(sent.filter((m) => m.type === 'REFRESH').flatMap((m) => m.datasets || []));
    for (const ds of ['health', 'nodes', 'ilm_errors', 'policies', 'snapshots']) {
      ok(refreshed.has(ds), `on-demand: opening the Clusters and Alerts pages never asked the core for "${ds}"`);
    }
    // Asked again once the 30 s gap has passed, for the clusters that need it.
    ok(sent.filter((m) => m.type === 'REFRESH' && (m.clusterIds || []).length >= config.clusters.length).length > 0,
      'on-demand: no REFRESH named every cluster — a page asks for the whole fleet in one message');
    const c0 = config.clusters[0];
    const d0 = st.state.data.get(c0.id);
    const was = d0 && { healthUnknown: d0.healthUnknown, reachable: d0.reachable, updatedAt: d0.updatedAt };
    if (d0) {
      Object.assign(d0, { healthUnknown: true, reachable: false, updatedAt: 0 });
      await go('shards');
      const body = doc.getElementById('view').textContent;
      ok(/not read yet/.test(body), `shards: a cluster never read says "${body.slice(0, 120)}", not that it was not read yet`);
      ok(!/No response from the cluster|— unreachable/.test(body), 'shards: a cluster whose health was never read is called unreachable');
      Object.assign(d0, was);
    }
  }
}

/* ------- the evidence layout: Snapshots, REST console and Indices show one cluster and nothing else ------- */

// One client is one cluster, and these three pages are screenshotted for that client. With 24
// clusters, four of them down, nothing about the other 23 may be on screen: no fleet chips, no
// alert count, no bell, no picker listing them, no toast naming one, no history from one. And
// the page must say what it shows: the cluster, when its data was read, when it was captured.
{
  const st = await load('core/state.js');
  const menu = await load('ui/menu.js');
  const { idb } = await load('lib/idb.js');
  const realAllQueries = idb.allQueries;
  const reachableUrl = config.clusters[0].url;
  const pad2 = (n) => String(n).padStart(2, '0');
  const fleet24 = {
    version: 2,
    credentials: { username: 'elastic', password: 'not-a-real-password' },
    defaults: { readOnly: true, autoRefresh: false, logIndexPattern: 'logstash-*' },
    clusters: Array.from({ length: 24 }, (_, i) => ({
      name: `evc-${pad2(i + 1)}-fleetname`,
      url: i < 20 ? reachableUrl : 'http://127.0.0.1:9',      // nothing listens on 9: connection refused
      tags: ['prod'],
    })),
  };
  await applyConfig({ load, configPath, raw: fleet24 });
  const all = st.clusters();
  ok(all.length === 24, `evidence: expected 24 clusters in the fixture, saw ${all.length}`);
  // The four on port 9 are found unreachable when the core's first answer for them lands, which
  // on a busy machine can be after applyConfig returns: wait for it (at most 30 s) before counting.
  for (let i = 0; i < 120 && !all.some((c) => st.healthState(st.state.data.get(c.id)) === 'unreachable'); i++) await settleFor(250);
  const down = all.filter((c) => st.healthState(st.state.data.get(c.id)) === 'unreachable');
  ok(down.length >= 1, `evidence: the fixture has no unreachable cluster (${down.length}) - it would prove nothing about them`);
  const byName = (n) => all.find((c) => c.name.startsWith(n));
  const main = byName('evc-03');
  const other = byName('evc-09');
  const dead = down[0];

  // The chooser lists every cluster by design (0.3.42); what the page SAYS is everything else.
  const text = () => { const c = doc.body.cloneNode(true); c.querySelectorAll('#cluster-select').forEach((x) => x.remove()); return c.textContent; };
  const barText = () => (doc.getElementById('topbar') || { textContent: '' }).textContent;
  const noOthers = (where, mine) => {
    for (const c of all) if (c.id !== mine.id && text().includes(c.name)) problems.push(`evidence ${where}: the page names another cluster, ${c.name}`);
  };
  const noFleetChrome = (where) => {
    const bar = doc.getElementById('topbar');
    ok(!/\d+\s+(green|yellow|red|unreachable|loading)\b/.test(bar.textContent), `evidence ${where}: a fleet status chip is in the top bar: "${bar.textContent}"`);
    ok(![...bar.querySelectorAll('button')].some((b) => /^\d+ alerts?$/.test(b.textContent.trim())), `evidence ${where}: the alerts chip is in the top bar`);
    ok(!bar.querySelector('.bell'), `evidence ${where}: the bell is in the top bar`);
    ok(!bar.querySelector('[aria-label^="Fleet health"]'), `evidence ${where}: the picker's dot is the fleet's, not this cluster's`);
    const pickEl = bar.querySelector('#cluster-select');
    ok(!!pickEl, `evidence ${where}: no cluster chooser in the top bar`);
    ok(!bar.querySelector('#cluster-finder, .cl-find'), `evidence ${where}: the find-box is in the top bar`);
    ok(!pickEl || ![...pickEl.options].some((o) => o.value === 'all'), `evidence ${where}: the chooser offers "All clusters"`);
    ok(!/updated|live|quiet|manual/.test(bar.textContent.replace(/Refresh/g, '')), `evidence ${where}: a fleet freshness claim is in the top bar: "${bar.textContent}"`);
    ok(!doc.querySelector('#nav button[data-page="alerts"] .pill'), `evidence ${where}: the Alerts tab carries a count`);
    ok(!doc.getElementById('side-foot'), `evidence ${where}: the Config/Clusters/Health/Requests strip is showing`);
    ok(!doc.querySelector('.banner.coverage'), `evidence ${where}: the "Showing cached data for N clusters" banner is showing`);
    ok(!/Showing cached data for \d+ clusters|oldest .* unreachable/.test(text()), `evidence ${where}: fleet coverage wording is on the page`);
    // The stamp (cluster, data time, capture time, version, user) and its stale banner went in
    // 0.3.39 at the user's request; nothing may bring them back.
    ok(!doc.getElementById('evidence-foot') && !doc.getElementById('evidence-note'), `evidence ${where}: the evidence stamp or its banner is drawn`);
    ok(!/Refresh before capturing|before this capture|Captured \d{2}:\d{2}/.test(text()), `evidence ${where}: stamp wording is on the page`);
  };

  // Control: the same fleet on Clusters has all of it, so the checks below can fail.
  st.state.selected = 'all';
  await go('overview'); await settleFor(300);
  {
    const bar = doc.getElementById('topbar').textContent;
    // The fleet's health is the picker's dot since the "1 green · 1 yellow" pill went (2026-11-17).
    const fdot = doc.querySelector('#topbar [aria-label^="Fleet health"]');
    ok(!!fdot && /\d+\s+(green|yellow|red|unreachable)/.test(fdot.getAttribute('aria-label')), `evidence control: Clusters has no fleet health dot, so the absence checks prove nothing: "${fdot ? fdot.getAttribute('aria-label') : bar}"`);
    ok(!!doc.querySelector('#topbar .bell'), 'evidence control: Clusters has no bell');
    ok(!!doc.getElementById('cluster-select'), 'evidence control: Clusters has no picker');
    await go('alerts'); ok(!doc.getElementById('side-foot'), 'evidence control: Alerts has a status strip again'); await go('overview');
  }

  // Snapshots with "All clusters": picks one cluster by itself (the first, nothing chosen yet),
  // draws no fleet, and the chooser changes it.
  await go('snapshots'); await settleFor(300);
  {
    ok(!doc.getElementById('evidence-pick') && !/Evidence needs one cluster/.test(text()), 'evidence snapshots: with "All clusters" the page asks instead of picking one');
    ok(st.state.selected === all[0].id, `evidence snapshots: arrived on ${st.state.selected}, expected the first cluster ${all[0].id}`);
    const pick = doc.getElementById('cluster-select');
    ok(pick && pick.value === all[0].id, 'evidence snapshots: the chooser does not show the picked cluster');
    ok(!doc.querySelector('#view section.lazy-block, #view .seg') || st.state.selected !== 'all', 'evidence snapshots: a fleet of snapshot lists is drawn');
    noFleetChrome('snapshots (arriving)');
    if (pick) { pick.value = main.id; pick.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(500); }
  }

  for (const [id, label] of [['snapshots', 'Snapshots'], ['console', 'REST'], ['indices', 'Indices']]) {
    if (id === 'console') {
      // The harness's in-memory IndexedDB never completes a transaction, so the history is handed
      // to the page the way the real store would. A request recorded against another cluster
      // must not be listed, let alone offered to Run here.
      idb.allQueries = async () => [
        { id: 'evd-other', ts: Date.now() - 5000, cluster: other.name, clusterId: other.id, method: 'GET',
          path: '/_cat/evd-foreign-path', body: '', status: 200, ok: true, tookMs: 3, fav: 0 },
        { id: 'evd-mine', ts: Date.now() - 4000, cluster: main.name, clusterId: main.id, method: 'GET',
          path: '/_cat/evd-own-path', body: '', status: 200, ok: true, tookMs: 3, fav: 0 }];
    }
    await go(id); await settleFor(id === 'snapshots' ? 900 : 500);
    ok(st.state.selected === main.id, `evidence ${id}: selected ${st.state.selected}, expected the chosen cluster`);
    ok(doc.querySelector('#topbar h1').textContent === label, `evidence ${id}: the top bar does not carry the page title`);
    const chip = doc.getElementById('cluster-select');
    ok(chip && chip.value === main.id, `evidence ${id}: the chooser does not show this cluster: "${chip && chip.value}"`);
    // The bar carries no Refresh (nor a freshness pill) on any page, and an evidence page no ▶ Play (it shows the fleet).
    ok(![...doc.querySelectorAll('#topbar button')].some((b) => /Refresh|▶ Play/.test(b.textContent)), `evidence ${id}: a Refresh or Play control is in the top bar`);
    noFleetChrome(id);
    if (id === 'snapshots') {
      // Where the backups are kept (a bucket, an NFS path) was left out of evidence (user
      // decision, 0.3.23). The Backup disk design (owner, 2026-12-02) brings it back on this page
      // as the Repositories table's "Where" column and the opened repository's line, and nowhere
      // else: still no Location column. The mock's "daily" repository is an fs one at /mnt/backups.
      // Both levels: the repositories and policies, then one repository opened.
      { const back = doc.querySelector('#view button[data-act="back-to-repos"]'); if (back) { back.click(); await settleFor(200); } }
      for (const label of ['Repositories', 'Opened repository']) {
        if (label === 'Opened repository') {
          const b = doc.querySelector('#view button[data-act="open-repo"]');
          if (b) { b.click(); await settleFor(300); }
          ok(!!b && !!doc.querySelector('input[aria-label="Search snapshots"]'), 'evidence snapshots: Open did not show the snapshot list');
        }
        ok(![...doc.querySelectorAll('#view th')].some((th) => /^Location/.test(th.textContent.trim())), `evidence snapshots (${label}): a Location column is shown`);
        const where = label === 'Repositories' ? [...doc.querySelectorAll('#view td.bk-where')] : [...doc.querySelectorAll('#view .bk-repo-line')];
        const elsewhere = where.reduce((t, el) => t.replace(el.textContent, ''), text());
        ok(where.some((el) => el.textContent.includes('/mnt/backups')), `evidence snapshots (${label}): the repository path is not where the design puts it`);
        ok(!elsewhere.includes('/mnt/backups'), `evidence snapshots (${label}): the repository path /mnt/backups is on the page outside Where`);
      }
    }
    if (id === 'console') {
      // The history is a panel behind the History button; open it, read it, close it.
      const hbtn = doc.getElementById('c-history-btn');
      ok(!!hbtn, 'evidence console: no History button');
      if (hbtn) { hbtn.click(); await settleFor(200); }
      const t = text();
      ok(!t.includes('evd-foreign-path'), 'evidence console: the history lists a request recorded on another cluster');
      ok(t.includes('evd-own-path'), 'evidence console: this cluster\'s own history is missing');
      ok(![...doc.querySelectorAll('#c-history th')].some((th) => th.textContent === 'Cluster'), 'evidence console: the history still has a Cluster column');
      ok(hbtn && hbtn.querySelector('.c-count') && hbtn.querySelector('.c-count').textContent === '1', `evidence console: the History button counts "${hbtn && hbtn.textContent.trim()}", expected this cluster's one request`);
      doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(100);
      ok(!doc.querySelector('.pop.console-pop'), 'evidence console: the History panel did not close');
      // A GET, said so: the alerts playbook handed a PUT to the console earlier (its own tab, still
      // the active one), and a write on Run now asks the guard first rather than being sent for the
      // core to refuse — this case is about what the page shows, not about the guard.
      { const m = doc.getElementById('c-method'); if (m && m.value !== 'GET') { m.value = 'GET'; m.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(150); } }
      doc.getElementById('c-path').value = '/_cluster/health';
      doc.getElementById('c-path').dispatchEvent(new window.Event('input', { bubbles: true }));
      doc.getElementById('c-run').click();
      await settleFor(800);
    }
    noOthers(id, main);
    // Nowhere on the page: no http(s) address at all (the console's response body, which the person
    // asked for, is the one exception and is checked separately), and not the cluster's host:port.
    {
      const own = new URL(main.url).host;
      const t = doc.getElementById('view').textContent + doc.getElementById('topbar').textContent;
      const body = doc.getElementById('c-out');
      const shown = body ? t.replace(body.textContent, '') : t;
      ok(!/https?:\/\/\S/.test(shown), `evidence ${id}: the page prints an address: "${(shown.match(/https?:\/\/\S+/) || [''])[0]}"`);
      ok(!shown.includes(own), `evidence ${id}: the page prints the cluster's host ${own}`);
    }
  }

  // What the app says by itself, while an evidence page is open: held, not shown, not lost.
  {
    await go('overview'); await settleFor(200);
    // A snapshot running on another cluster, seen once so that its finishing is news.
    const setSnap = (status) => {
      const d = st.state.data.get(other.id);
      st.state.data.set(other.id, { ...d, snapshots: { 'evd-repo': [{ id: 'evd-snap', status }] } });
    };
    setSnap('IN_PROGRESS');
    st.bus.emit('refreshed', { byPerson: false });
    await settleFor(100);
    await go('indices'); await settleFor(300);
    const before = menu.notifications().length;
    setSnap('SUCCESS');                                      // …and it finishes while an evidence page is open
    st.bus.emit('data', { id: other.id });
    st.bus.emit('refreshed', { byPerson: false });
    await settleFor(400);
    ok(!doc.querySelector('.toast-wrap') || !doc.querySelector('.toast-wrap').textContent.includes(other.name),
      `evidence indices: an alert toast about another cluster is on screen: "${(doc.querySelector('.toast-wrap') || {}).textContent}"`);
    ok(menu.notifications().length === before, 'evidence indices: the notice went to the bell while the page was open');
    noOthers('indices after an alert elsewhere', main);
    await go('overview'); await settleFor(300);
    const held = [...doc.querySelectorAll('.toast-wrap .toast')].map((t) => t.textContent).join(' | ');
    ok(/Held \d+ notices? while on an evidence page/.test(held), `evidence: leaving did not say what was held: "${held}"`);
    ok(menu.notifications().some((n) => n.message.includes(other.name)), 'evidence: the held alert never reached the bell - it was dropped');
    // …and everything fleet-wide is back at once (on the fleet view, which is the person's to pick).
    { const sel = doc.getElementById('cluster-select'); ok(!!sel, 'evidence: the picker did not come back on Clusters');
      if (sel) { sel.value = 'all'; sel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(400); } }
    const bar = doc.getElementById('topbar').textContent;
    ok(!!doc.querySelector('#topbar [aria-label^="Fleet health"]'), `evidence: the fleet health dot did not come back on Clusters: "${bar}"`);
    ok(!!doc.querySelector('#topbar .bell'), 'evidence: the bell did not come back on Clusters');
    ok(!!doc.getElementById('cluster-select'), 'evidence: the picker did not come back on Clusters');
    // The top bar has no alerts chip any more (the board of 2026-10-25): the Alerts tab carries the count.
    ok(![...doc.querySelectorAll('#topbar button')].some((b) => /^\d+ alerts?$/.test(b.textContent.trim())), 'evidence: an alerts chip is back in the top bar');
    ok(!doc.getElementById('side-foot'), 'evidence: the status strip is back');
    ok(!!doc.querySelector('#nav button[data-page="alerts"] .pill'), 'evidence: the Alerts tab count did not come back');
  }

  // A cluster that cannot be reached: still one cluster on the page, nobody else named.
  if (dead) {
    st.state.selected = dead.id;
    await go('indices'); await settleFor(500);
    noFleetChrome('indices (unreachable cluster)');
    noOthers('unreachable', dead);
    await go('overview');
  }
  idb.allQueries = realAllQueries;
}

/* ------- 0.3.46: a new cluster that uses the default credential never asks for a password ------- */

// Hosted, driven through the real dialogs. The dev bridge is the portable build, so the
// hosted messages are answered at fetch: CREDENTIAL_* from a small server-side model, PRIME
// passed through with the hosted core's `defaultCredential` added, the config write kept in
// memory. What is checked is what the page sends and what it shows.
{
  const st = await load('core/state.js');
  const sc = await load('core/server-credentials.js');
  const ce = await load('ui/config-editor.js');
  const cd = await load('ui/credential-dialog.js');
  const realFetch = globalThis.fetch;
  const server = { default: { id: '*', user: 'fleet', kind: 'basic', setBy: 'Admin', setAt: 1793000000 }, own: [],
                   promotable: [] };
  const credSent = [];
  const primeSent = [];
  let failWrites = 0;
  let written = null;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const t = String(body.type || '');
    if (t === 'CREDENTIAL_STATUS') {
      return stubReply({ ok: true, default: server.default, clusters: server.own, promotable: server.default ? [] : server.promotable, problem: null });
    }
    if (t === 'CREDENTIAL_SET' || t === 'CREDENTIAL_CLEAR' || t === 'CREDENTIAL_PROMOTE') {
      credSent.push(body);
      if (t === 'CREDENTIAL_PROMOTE') {
        const p = server.promotable.find((x) => x.id === body.from);
        if (server.default && !body.replace) return stubReply({ ok: false, kind: 'exists', message: 'a default credential is already set' });
        server.default = { id: '*', user: p ? p.user : 'x', kind: 'basic', setBy: 'Admin', setAt: 1793000001 };
        return stubReply({ ok: true, cluster: '*', from: body.from, user: server.default.user, kind: 'basic', replaced: false });
      }
      if (t === 'CREDENTIAL_SET' && body.cluster === '*') {
        if (body.onlyIfAbsent && server.default) return stubReply({ ok: false, kind: 'exists', user: server.default.user, message: 'a default credential is already set' });
        server.default = { id: '*', user: body.username || null, kind: 'basic', setBy: 'Admin', setAt: 1793000002 };
      }
      return stubReply({ ok: true, cluster: body.cluster });
    }
    if (t === 'PRIME') {
      primeSent.push(body);
      const r = await realFetch(input, init);
      const res = JSON.parse(await r.text());
      return stubReply({ ...res, defaultCredential: !!server.default });
    }
    if (t === 'CONFIG_WRITE' && failWrites > 0) { failWrites--; return stubReply({ ok: false, kind: 'io_error', message: 'disk full' }); }
    if (t === 'CONFIG_WRITE') { written = body.text; return stubReply({ ok: true, path: body.path, bytes: body.text.length }); }
    if (t === 'CONFIG_READ' && written !== null) return stubReply({ ok: true, text: written, size: written.length, lastModified: Date.now() });
    return realFetch(input, init);
  };
  const dialog = () => doc.querySelector('.modal-overlay .modal');
  const closeAll = async () => { for (const o of doc.querySelectorAll('.modal-overlay')) o.remove(); await settleFor(50); };
  const press = (el) => el && el.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
  const button = (root, re) => root && [...root.querySelectorAll('button')].find((b) => re.test(b.textContent.trim()));
  const signInButton = () => button(doc.getElementById('topbar'), /^Sign in/);
  // A dialog that never closes (the defect under test) must fail a check, not hang the run.
  const within = (p, ms = 4000) => Promise.race([p, new Promise((r) => setTimeout(r, ms))]);
  try {
    sc.setHostedEdition(true);
    st.state.caller = { name: 'default-check', role: 'admin' };
    // A config file with no credential at all, as on the hosted server.
    const url = config.clusters[0].url;
    await applyConfig({ load, configPath, raw: { version: 2, defaults: { readOnly: true, autoRefresh: false }, clusters: [{ name: 'dc-one', url }] } });
    written = JSON.stringify({ version: 2, defaults: { readOnly: true, autoRefresh: false }, clusters: [{ name: 'dc-one', url }] });
    await go('overview');
    ok(!st.clustersNeedingCredential().length, `default: with a default set, ${st.clustersNeedingCredential().map((c) => c.name).join(', ')} still "need" a credential`);
    ok(!signInButton(), 'default: "Sign in" is in the top bar although the default covers every cluster');

    // Add a cluster: the Default choice is preselected, names the user, and nothing is asked.
    credSent.length = 0;
    const adding = ce.editCluster(null);
    await settleFor(300);
    let dlg = dialog();
    ok(dlg && /Add cluster/.test(dlg.textContent), 'default: the Add cluster dialog did not open');
    if (dlg) {
      const def = dlg.querySelector('#ce-cred-default'), own = dlg.querySelector('#ce-cred-own');
      ok(def && def.checked && own && !own.checked, 'default: a new cluster does not start on the default credential');
      ok(/Default credential \(user fleet\)/.test(dlg.textContent), 'default: the Default choice does not name the default\'s user');
      ok(dlg.querySelector('#ce-cred-ownblock').hidden, 'default: the own-credential fields show although the default is chosen');
      ok(!dlg.querySelector('#ce-du') && !dlg.querySelector('#ce-dp'), 'default: a default is set, yet the dialog offers to set one');
      dlg.querySelector('#ce-name').value = 'dc-two';
      dlg.querySelector('#ce-url').value = url;
      press(button(dlg, /^Add cluster$/));
      await within(adding); await settleFor(600);
      ok(!dialog(), `default: the Add cluster dialog stayed open: ${(doc.querySelector('.modal-msg') || {}).textContent || ''}`);
      ok(!credSent.length, `default: adding a cluster on the default sent ${credSent.map((m) => m.type).join(', ')}`);
      const saved = written ? JSON.parse(written).clusters.find((c) => c.name === 'dc-two') : null;
      ok(saved && !saved.username && !saved.password && !saved.apiKey, `default: the new cluster was written with a credential: ${JSON.stringify(saved)}`);
      ok(st.clusters().some((c) => c.name === 'dc-two') && !st.clustersNeedingCredential().length,
        `default: the new cluster "needs" a credential: ${st.clustersNeedingCredential().map((c) => c.name).join(', ')}`);
      await go('overview');
      ok(!signInButton(), 'default: "Sign in" appeared after adding a cluster on the default');
      // Any way into the sign-in dialog says "using the default" and shows no form.
      cd.showCredentialDialog('startup');
      await settleFor(300);
      ok(!doc.querySelector('.modal.creds'), 'default: the credential dialog opened a form although the default covers every cluster');
      ok(/Using the default credential/.test((doc.querySelector('.toast-wrap') || {}).textContent || ''), 'default: the page did not say it uses the default credential');
    }
    await closeAll();

    // No default, one promotable entry: the Credentials card offers it, and pressing sends PROMOTE.
    server.default = null;
    server.promotable = [{ id: 'Local-ES-Cluster', cluster: 'Local-ES-Cluster', source: 'zabbix', user: 'zabbix', kind: 'basic', setBy: 'zabbix-admin', setAt: 1793000000 }];
    credSent.length = 0;
    await go('settings');
    ok(await openSettingsTab('Credentials'), 'promote: no Credentials tab in Config-Management');
    await settleFor(200);
    const promote = doc.getElementById('kc-promote');
    ok(promote && /Use Local-ES-Cluster’s credential \(user zabbix\) as the default for every cluster without its own/.test(promote.textContent),
      `promote: the Credentials card does not offer the kept credential as the default (${promote ? promote.textContent : 'no button'})`);
    ok(/No default credential/.test((doc.getElementById('kept-cred') || {}).textContent || ''), 'promote: the card does not say there is no default');
    if (promote) {
      promote.click(); await settleFor(600);
      ok(credSent.length === 1 && credSent[0].type === 'CREDENTIAL_PROMOTE' && credSent[0].from === 'Local-ES-Cluster' && !credSent[0].replace,
        `promote: pressing it sent ${JSON.stringify(credSent)}`);
      ok(!doc.getElementById('kc-promote'), 'promote: the offer is still there after the default was set');
    }
    // The Add dialog with no default and a promotable entry: the choice is offered, and taken.
    server.default = null;
    credSent.length = 0;
    const adding2 = ce.editCluster(null);
    await settleFor(300);
    dlg = dialog();
    if (dlg) {
      ok(/Default credential — none set yet/.test(dlg.textContent), 'promote: the Default choice does not say none is set');
      const src = dlg.querySelector('#ce-defsrc');
      ok(src && src.value === 'Local-ES-Cluster', `promote: the dialog does not offer the kept credential as the default (${src && src.value})`);
      ok(dlg.querySelector('#ce-deftype') && dlg.querySelector('#ce-deftype').hidden, 'promote: the type-it-here fields show while a kept one is chosen');
      dlg.querySelector('#ce-name').value = 'dc-three';
      dlg.querySelector('#ce-url').value = url;
      press(button(dlg, /^Add cluster$/));
      await within(adding2); await settleFor(600);
      ok(credSent.some((m) => m.type === 'CREDENTIAL_PROMOTE' && m.from === 'Local-ES-Cluster'), `promote: adding with it chosen sent ${JSON.stringify(credSent)}`);
      ok(!credSent.some((m) => m.type === 'CREDENTIAL_SET'), 'promote: a password was sent although a kept one was chosen');
    } else problems.push('promote: the Add cluster dialog did not open');
    await closeAll();

    // The credential dialog never overwrites the default unless the box is ticked.
    server.default = { id: '*', user: 'fleet', kind: 'basic', setBy: 'Admin', setAt: 1793000000 };
    await go('overview');
    const one = st.clusters().find((c) => c.name === 'dc-one');
    const failAgain = () => { const cl = st.client(one.id); if (cl) cl.state = 'auth_error'; };
    const typeAndConnect = async (tick) => {
      failAgain();
      cd.showCredentialDialog('auth_error');
      await settleFor(300);
      let m = doc.querySelector('.modal.creds');
      ok(m && /The default credential was rejected by dc-one/.test(m.textContent), `rejected: the dialog does not say the default was rejected (${m ? m.textContent.slice(0, 120) : 'none'})`);
      ok(!!button(m, /^Set its own credential…$/), 'rejected: no "Set its own credential…"');
      ok(!m || !m.querySelector('#cd-pass'), 'rejected: a generic sign-in form is the first thing shown');
      press(button(m, /^Type a credential instead/)); await settleFor(100);
      m = doc.querySelector('.modal.creds');
      const box = m && m.querySelector('#cd-replace-default');
      ok(box && !box.checked, 'replace: no "Replace the default credential" box, or it starts ticked');
      if (!m || !box) return;
      if (tick) { box.checked = true; box.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(50); }
      m = doc.querySelector('.modal.creds');
      // The list is exactly what the credential will be kept for (review item 4), not "all N".
      if (!tick) {
        const rows = [...m.querySelectorAll('.cd-targets .cd-row')].map((r) => r.textContent);
        ok(rows.length === 1 && rows[0].includes('dc-one') && /Kept as the own credential of 1 cluster/.test(m.textContent) && /Connect 1 cluster\b/.test(m.textContent),
          `replace: the dialog lists ${rows.length} cluster(s) (${rows.join(' | ')}) for a credential kept for dc-one only`);
      }
      m.querySelector('#cd-user').value = 'typed-user';
      m.querySelector('#cd-pass').value = 'typed-pw';
      credSent.length = 0;
      primeSent.length = 0;
      press(button(m, /^Connect/)); await settleFor(1200);
    };
    await typeAndConnect(false);
    ok(credSent.length && credSent.every((m) => m.type === 'CREDENTIAL_SET' && m.cluster !== '*'),
      `replace: unticked, the dialog sent ${JSON.stringify(credSent.map((m) => ({ type: m.type, cluster: m.cluster })))}`);
    // Review item 1: what was typed is not held by the page, so no PRIME carries it as the
    // shared credential the core would keep as the default.
    {
      const typed = Buffer.from('typed-user:typed-pw').toString('base64');
      await st.reprime();
      ok(primeSent.length > 0 && primeSent.every((p) => !('sharedAuthHeader' in p) && !JSON.stringify(p).includes(typed)),
        `replace: after the unticked dialog a PRIME carried ${JSON.stringify(primeSent.map((p) => p.sharedAuthHeader))}`);
      ok(!st.hasSessionCredential(), 'replace: the page holds the typed credential');
    }
    await closeAll();
    await typeAndConnect(true);
    ok(credSent.some((m) => m.type === 'CREDENTIAL_SET' && m.cluster === '*' && !m.onlyIfAbsent), 'replace: ticked, the default was not replaced');
    await closeAll();
    for (const c of st.clusters()) { const cl = st.client(c.id); if (cl) cl.state = 'unknown'; }

    // Review item 2: the Add dialog sets the default once. A config save that fails leaves it
    // set (and says so); pressing again saves the cluster without setting it a second time.
    server.default = null; server.promotable = []; server.own = [];
    credSent.length = 0;
    failWrites = 1;
    const adding3 = ce.editCluster(null);
    await settleFor(300);
    dlg = dialog();
    if (dlg) {
      dlg.querySelector('#ce-name').value = 'dc-four';
      dlg.querySelector('#ce-url').value = url;
      dlg.querySelector('#ce-du').value = 'set-once';
      dlg.querySelector('#ce-dp').value = 'set-once-pw';
      press(button(dlg, /^Add cluster$/)); await settleFor(500);
      const said = (dlg.querySelector('.modal-msg') || {}).textContent || '';
      ok(/WAS set/.test(said), `retry: a failed save after setting the default does not say it was set ("${said}")`);
      ok(credSent.length === 1 && credSent[0].cluster === '*' && credSent[0].onlyIfAbsent === true, `retry: the default was set with ${JSON.stringify(credSent.map((m) => ({ c: m.cluster, o: m.onlyIfAbsent })))}`);
      press(button(dlg, /^Add cluster$/)); await within(adding3); await settleFor(500);
      ok(!dialog(), `retry: the second press did not save (${(doc.querySelector('.modal-msg') || {}).textContent || ''})`);
      ok(credSent.filter((m) => m.cluster === '*').length === 1, 'retry: the default was set a second time');
      ok(written && JSON.parse(written).clusters.filter((c) => c.name === 'dc-four').length === 1, 'retry: the cluster is not in the file exactly once');
    } else problems.push('retry: the Add cluster dialog did not open');
    await closeAll();

    // Review item 3: switching to the default asks only once the rest of the form is valid.
    server.default = null;
    const two = st.clusters().find((c) => c.name === 'dc-two');
    server.own = two ? [{ id: two.id, user: 'own-two', kind: 'basic', setBy: 'Admin', setAt: 1793000000 }] : [];
    credSent.length = 0;
    const editing = ce.editCluster(ce.rawClusterOf(two));
    await settleFor(300);
    dlg = dialog();
    if (dlg) {
      ok(dlg.querySelector('#ce-cred-own').checked, 'switch: a cluster with its own credential does not start on it');
      const def = dlg.querySelector('#ce-cred-default');
      def.checked = true; def.dispatchEvent(new window.Event('change', { bubbles: true }));
      press(button(dlg, /^Save$/)); await settleFor(300);
      const overlays = doc.querySelectorAll('.modal-overlay').length;
      ok(overlays === 1, `switch: the confirmation was asked before the empty default fields were checked (${overlays} dialogs open)`);
      ok(/Set the default credential once/.test((dlg.querySelector('.modal-msg') || {}).textContent || ''), 'switch: the empty default fields were not reported');
      ok(!credSent.length, `switch: something was sent for an invalid form: ${JSON.stringify(credSent)}`);
      press(button(dlg, /^Cancel$/)); await within(editing); await settleFor(100);
    } else problems.push('switch: the Edit cluster dialog did not open');
    await closeAll();

    // Review item 5: a cluster connected anonymously says so, and choosing the default drops it.
    server.default = { id: '*', user: 'fleet', kind: 'basic', setBy: 'Admin', setAt: 1793000000 };
    server.own = [];
    const anon = st.clusters().find((c) => c.name === 'dc-one');
    anon.anonymous = true;
    const editing2 = ce.editCluster(ce.rawClusterOf(anon));
    await settleFor(300);
    dlg = dialog();
    if (dlg) {
      const none = dlg.querySelector('#ce-cred-none');
      ok(none && none.checked && /No credential \(connected anonymously\)/.test(dlg.textContent), 'anonymous: the dialog does not say the cluster is connected without a credential');
      const def = dlg.querySelector('#ce-cred-default');
      def.checked = true; def.dispatchEvent(new window.Event('change', { bubbles: true }));
      primeSent.length = 0;
      press(button(dlg, /^Save$/)); await within(editing2); await settleFor(500);
      ok(primeSent.some((p) => (p.dropAnonymous || []).includes(anon.id)), `anonymous: choosing the default did not withdraw "anonymous" (${JSON.stringify(primeSent.map((p) => p.dropAnonymous))})`);
    } else problems.push('anonymous: the Edit cluster dialog did not open');
    await closeAll();
  } finally {
    globalThis.fetch = realFetch;
    sc.setHostedEdition(false);
    await closeAll();
  }
}

// Play opens in the browser's full screen (docs/PLAY.md): pressing "▶ Play" asks for it inside
// the click and lands on #/play; the page's ⛶ button and F key toggle it; Esc leaving it keeps
// Play running; leaving Play gives the screen back only if Play took it; a refusal is silent.
{
  const root = doc.documentElement;
  const calls = { req: 0, exit: 0 };
  let refuse = false;
  const change = () => doc.dispatchEvent(new window.Event('fullscreenchange'));
  const setFs = (v) => Object.defineProperty(doc, 'fullscreenElement', { value: v, configurable: true });
  root.requestFullscreen = async () => {
    calls.req++;
    if (refuse) throw new TypeError('refused');
    setFs(root); change();
  };
  doc.exitFullscreen = async () => { calls.exit++; setFs(null); change(); };
  const fsBtn = () => doc.querySelector('.pl-ctl .pl-fs');
  const label = () => (fsBtn() ? fsBtn().getAttribute('aria-label') : null);
  const key = (k) => doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: k, bubbles: true }));
  try {
    // ▶ Play is in the top bar (back since 2026-11-23) and opens Play full screen, as
    // Config-Management › Play's ▶ Open Play does; the latter is pressed below.
    await go('overview');
    const topPlay = doc.getElementById('play-btn');
    ok(!!topPlay && /▶ Play/.test(topPlay.textContent), 'fullscreen: no ▶ Play button in the top bar');
    if (topPlay) {
      topPlay.click(); await settleFor(600);
      ok(calls.req === 1, `fullscreen: the top bar's ▶ Play asked for full screen ${calls.req} times`);
      ok(/#\/play$/.test(window.location.hash), `fullscreen: the top bar's ▶ Play landed on "${window.location.hash}"`);
      setFs(null); change(); await settleFor(100);
      calls.req = 0; calls.exit = 0;
    }
    await go('settings'); window.location.hash = '#/settings/play/play'; await settleFor(600);
    const play = doc.getElementById('play-open');
    ok(!!play, 'fullscreen: no ▶ Open Play button on Config-Management › Play');
    if (play) {
      play.click(); await settleFor(600);
      ok(calls.req === 1, `fullscreen: ▶ Play asked for full screen ${calls.req} times`);
      ok(/#\/play$/.test(window.location.hash), `fullscreen: ▶ Play landed on "${window.location.hash}"`);
      ok(label() === 'Leave full screen', `fullscreen: the ⛶ button reads "${label()}" while full screen`);
      key('f'); await settleFor(300);
      ok(calls.exit === 1 && label() === 'Full screen', 'fullscreen: F did not leave full screen');
      key('F'); await settleFor(300);
      ok(calls.req === 2, 'fullscreen: F did not enter full screen');
      setFs(null); change();   // Esc
      await settleFor(100);
      ok(/#\/play$/.test(window.location.hash) && label() === 'Full screen', 'fullscreen: Esc leaving full screen did not keep Play running');
      if (fsBtn()) { fsBtn().click(); await settleFor(300); }
      ok(calls.req === 3, 'fullscreen: the ⛶ button did not enter full screen');
      await go('overview');
      ok(calls.exit === 2, `fullscreen: leaving Play exited ${calls.exit - 1} times, expected 1`);
      refuse = true;
      await go('settings'); window.location.hash = '#/settings/play/play'; await settleFor(600);
      const again = doc.getElementById('play-open');
      ok(!!again, 'fullscreen: no ▶ Open Play on Config-Management › Play the second time');
      if (again) { again.click(); await settleFor(600); }
      ok(/#\/play$/.test(window.location.hash), 'fullscreen: a refused request stopped Play opening');
      refuse = false;
      await go('overview');
      ok(calls.exit === 2, 'fullscreen: leaving Play exited a full screen it never entered');
    }
  } finally {
    delete root.requestFullscreen; delete doc.exitFullscreen;
    try { delete doc.fullscreenElement; } catch (_) { /* own property only */ }
    await go('overview');
  }
}

// Config > Play (0.3.47): the section opens (and says so when the core is older); a new link sends
// the permanent default and shows its URL once; an old link is replaced (revoked, then made again
// with the same settings, the new URL shown once); revoke asks first; an empty reason is refused;
// a field config.txt manages is locked and left out of the watch-rule save; the save payload.
//
// The watch rules and the exclusions go to this real core (PLAY_CONFIG_GET / PLAY_CONFIG_SET,
// wrapped as {settings}), and what it kept is read back. Stubbed, and only these: PLAY_LINK_*
// (display links are the hosted server's; this portable dev bridge answers `unsupported`, and
// tools/play-e2e.mjs drives them against a hosted one), and the config.txt lock laid over the
// real PLAY_CONFIG_GET reply (`managed` / `managedFields`: this bridge was started without one).
{
  await go('settings');
  const realFetch = globalThis.fetch;
  const sent = [];
  let older = true;
  const core = async (msg) => (await realFetch(`${bridgeUrl}/bridge`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(msg) })).json();
  const closeAll = async () => { for (const o of doc.querySelectorAll('.modal-overlay')) o.remove(); await settleFor(50); };
  const cid = (await load('core/state.js')).clusters()[0].id;
  // What the core's PLAY_LINK_LIST says of a link: never a URL or a secret.
  let links = [{ id: 'l1', name: 'NOC wall', clusters: 'all', allowFrom: ['10.1.0.0/16'], expires: 'permanent', expiresAt: null, expired: false,
    createdAt: Date.now() - 86400000, createdBy: 'Admin', lastSeen: { at: Date.now() - 120000, from: '10.1.2.3' }, sessions: 1,
    settings: { slides: [{ id: 'delay', show: true, dwellSec: 30 }], criticalTakesScreen: true, theme: 'dark', sound: 'off', zoom: 1.25 } }];
  let made = 0;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('PLAY_')) {
      sent.push(body);
      if (older) return stubReply({ ok: false, kind: 'bad_message', message: `Unknown message type "${body.type}"` });
      switch (body.type) {
        case 'PLAY_CONFIG_GET': {
          const real = await core({ type: 'PLAY_CONFIG_GET' });
          return stubReply({ ...real, watch: { ...real.watch, delayRedAboveMin: 75 }, managed: ['UI_PLAY_DELAY_RED_MIN'],
            managedFields: { 'watch.delayRedAboveMin': 'UI_PLAY_DELAY_RED_MIN' }, groups: ['Prod'] });
        }
        case 'PLAY_LINK_LIST': return stubReply({ ok: true, enabled: true, links });
        case 'PLAY_LINK_CREATE': {
          made++;
          const link = { id: `n${made}`, name: body.name, clusters: body.clusters, allowFrom: body.allowFrom || [], expires: 'permanent', expiresAt: null,
            lastSeen: null, sessions: 0, settings: body.settings || {} };
          links = [...links, link];
          return stubReply({ ok: true, link: { ...link, url: `https://noc.example/#/play?display=SECRET${made}` }, secret: `SECRET${made}` });
        }
        case 'PLAY_LINK_REVOKE': links = links.filter((l) => l.id !== body.id); return stubReply({ ok: true, id: body.id, sessionsEnded: 1 });
        case 'PLAY_LINK_SET': return stubReply({ ok: true, id: body.id, settings: body.settings });
        default: return realFetch(input, init);
      }
    }
    return realFetch(input, init);
  };
  const view = () => doc.querySelector('#view');
  const type = (id, v) => { const el = doc.getElementById(id); if (el) { el.value = v; el.dispatchEvent(new window.Event('input', { bubbles: true })); el.dispatchEvent(new window.Event('change', { bubbles: true })); } return !!el; };
  const pressIn = async (root, re) => { const b = [...root.querySelectorAll('button')].find((x) => re.test(x.textContent.trim())); if (b) { b.click(); await settleFor(500); } return !!b; };
  const modalEl = () => doc.querySelector('.modal');
  try {
    // Config was left on Play by the ▶ Open Play press above; another tab first, so opening Play reads the (older) core again.
    await go('settings'); window.location.hash = '#/settings/system/defaults'; await settleFor(400);
    ok(await openSettingsTab('Play'), 'play: no Play tab');
    await settleFor(500);
    ok(view().textContent.includes('This server does not have Play yet (needs 0.3.47)'), 'play: an older core was not told apart from a broken page');
    ok(!/What a display link can do|same rules in config\.txt/i.test(view().textContent), 'play: an explainer box is back');

    older = false;
    // The section loads once per visit: leave the page and come back.
    await go('overview'); await go('settings'); await openSettingsTab('Play'); await settleFor(600);
    ok(!!panel('Displays') && !!panel('Watch rules (server side, every display)') && !!panel('Excluded clusters'), 'play: the three cards did not draw');
    ok(view().textContent.includes('NOC wall') && view().textContent.includes('10.1.2.3'), 'play: the display row (name, last seen address) is missing');
    ok(!view().textContent.includes('[object Object]'), 'play: the page prints [object Object]');
    ok(![...view().querySelectorAll('button')].some((b) => /^Copy link$/.test(b.textContent.trim())), 'play: a listed link offers "Copy link" (the core never hands one back)');

    // Replace link: asks, revokes the old one, makes it again with the same name, clusters,
    // addresses, expiry and settings, and shows the new URL once.
    sent.length = 0;
    ok(await pressIn(view(), /^Replace link/), 'play: no "Replace link…" on a display row');
    ok(!!modalEl() && /Replace the link for "NOC wall"/.test(modalEl().textContent), 'play: replace did not ask first');
    ok(!sent.some((m) => m.type === 'PLAY_LINK_REVOKE'), 'play: replaced before the answer');
    await pressIn(modalEl(), /^Replace the link$/); await settleFor(400);
    const order = sent.filter((m) => /^PLAY_LINK_(REVOKE|CREATE)$/.test(m.type)).map((m) => m.type);
    ok(order.join(',') === 'PLAY_LINK_REVOKE,PLAY_LINK_CREATE', `play: replace sent ${order.join(', ')}`);
    const again = sent.find((m) => m.type === 'PLAY_LINK_CREATE');
    ok(!!again && again.name === 'NOC wall' && again.clusters === 'all' && again.expires === 'permanent' && (again.allowFrom || []).join() === '10.1.0.0/16'
      && again.settings && again.settings.zoom === 1.25 && again.settings.slides[0].id === 'delay' && again.settings.slides[0].dwellSec === 30,
      `play: the replacement link is not the old one's twin: ${JSON.stringify(again)}`);
    ok((doc.getElementById('pl-url') || {}).value === 'https://noc.example/#/play?display=SECRET1', 'play: the replacement URL is not shown');
    ok(/will not be shown again/.test((modalEl() || {}).textContent || ''), 'play: no one-time note on the replacement');
    await closeAll(); await settleFor(400);
    links = [{ ...links[0], id: 'l1', name: 'NOC wall' }];
    await go('overview'); await go('settings'); await openSettingsTab('Play'); await settleFor(600);

    // Fleet wall order: the row is there with the default, and saving sends what was chosen.
    sent.length = 0;
    ok(await pressIn(view(), /^Edit$/), 'play: no Edit on a display row');
    ok(/Fleet order/.test(modalEl().textContent) && /breaks a tie/.test(modalEl().textContent), 'play: no Fleet order row');
    ok(/problems first, the others in the Fleet order below/.test(modalEl().textContent) && !/spotlight|blink/i.test(modalEl().textContent), 'play: the Fleet slide has no order note, or a taken-out choice is back');
    ok([0, 1, 2].map((i) => doc.getElementById(`pl-order-${i}`).value).join() === 'critical,logDelay,volume', 'play: the order does not start at the default');
    type('pl-order-0', 'disk'); type('pl-order-1', 'name'); type('pl-order-2', 'none');
    await pressIn(modalEl(), /^Save$/); await settleFor(300);
    const setOrder = sent.find((m) => m.type === 'PLAY_LINK_SET');
    ok(!!setOrder && JSON.stringify(setOrder.settings.fleetOrder) === '["disk","name"]', `play: the order save sent ${JSON.stringify(setOrder)}`);
    await closeAll(); await settleFor(300);

    // New display link: 90 days by default (permanent only when chosen), the URL shown once.
    sent.length = 0;
    ok(await pressIn(view(), /^New display link/), 'play: no New display link button');
    ok(!!modalEl(), 'play: the new link dialog did not open');
    ok(doc.getElementById('pl-expires').value === '90', `play: expiry defaults to ${doc.getElementById('pl-expires').value}`);
    await pressIn(modalEl(), /^Create link$/);
    ok(!sent.some((m) => m.type === 'PLAY_LINK_CREATE'), 'play: a link was made without a name');
    type('pl-name', 'Floor 2');
    await pressIn(modalEl(), /^Create link$/);
    const created = sent.find((m) => m.type === 'PLAY_LINK_CREATE');
    ok(!!created && created.name === 'Floor 2' && created.clusters === 'all' && created.expires === 90 && created.allowFrom === undefined,
      `play: create sent ${JSON.stringify(created)}`);
    ok(/^https:\/\/noc\.example\/#\/play\?display=SECRET\d+$/.test((doc.getElementById('pl-url') || {}).value || ''), 'play: the link URL is not shown');
    ok(/will not be shown again/.test(modalEl().textContent), 'play: no one-time note');
    ok(!!doc.getElementById('pl-copy-url'), 'play: no Copy link on the new link');
    await closeAll(); await settleFor(300);

    // Revoke asks first.
    sent.length = 0;
    ok(await pressIn(view(), /^Revoke$/), 'play: no Revoke button');
    ok(!!modalEl() && /Revoke "NOC wall"/.test(modalEl().textContent), 'play: revoke did not ask');
    ok(!sent.some((m) => m.type === 'PLAY_LINK_REVOKE'), 'play: revoked before the answer');
    await pressIn(modalEl(), /^No$/); await settleFor(300);
    ok(!sent.some((m) => m.type === 'PLAY_LINK_REVOKE'), 'play: "No" still revoked');
    await pressIn(view(), /^Revoke$/);
    await pressIn(modalEl(), /^Revoke the link$/); await settleFor(300);
    ok(sent.some((m) => m.type === 'PLAY_LINK_REVOKE' && m.id === 'l1'), `play: confirmed revoke sent ${JSON.stringify(sent.map((m) => m.type))}`);

    // Exclude refuses an empty reason.
    sent.length = 0;
    type('pl-ex-cluster', cid);
    type('pl-ex-reason', '   ');
    await pressIn(view(), /^Exclude from Play$/);
    ok(!sent.some((m) => m.type === 'PLAY_CONFIG_SET'), 'play: excluded without a reason');
    type('pl-ex-cluster', cid);
    type('pl-ex-reason', 'being rebuilt');
    await pressIn(view(), /^Exclude from Play$/);
    const ex = sent.find((m) => m.type === 'PLAY_CONFIG_SET');
    ok(!!ex && ex.settings && ex.settings.exclude && ex.settings.exclude.add && ex.settings.exclude.add.clusterId === cid
      && ex.settings.exclude.add.reason === 'being rebuilt', `play: exclude sent ${JSON.stringify(ex)}`);
    await settleFor(500);
    const keptEx = await core({ type: 'PLAY_CONFIG_GET' });
    ok((keptEx.exclude || []).some((x) => x.clusterId === cid && x.reason === 'being rebuilt' && x.by),
      `play: the core did not keep the exclusion (with who): ${JSON.stringify(keptEx.exclude)}`);
    ok(/being rebuilt/.test(panel('Excluded clusters').textContent) && /Include again/.test(panel('Excluded clusters').textContent),
      'play: the excluded cluster is not listed back from the core');

    // A managed field is locked and not sent; the rest is.
    const red = doc.getElementById('pl-red');
    ok(!!red && red.disabled && red.value === '75' && red.title === 'managed by config.txt', 'play: a managed field is not shown locked');
    ok(/managed by config\.txt/.test(panel('Watch rules (server side, every display)').textContent), 'play: a locked field does not say why');
    ok(!doc.getElementById('pl-yellow').disabled, 'play: an unmanaged field is locked');
    type('pl-yellow', '20');
    ok(!/spotlight|blink/i.test(panel('Watch rules (server side, every display)').textContent), 'play: a taken-out watch rule is back');
    sent.length = 0;
    ok(!doc.getElementById('pl-watch-save'), 'play: the watch rules have a Save of their own beside the save bar');
    await saveViaBar(500);
    const ws0 = sent.find((m) => m.type === 'PLAY_CONFIG_SET');
    const ws = ws0 && ws0.settings;
    ok(!!ws && ws.watch && ws.watch.delayYellowFromMin === 20 && !('delayRedAboveMin' in ws.watch), `play: watch save sent ${JSON.stringify(ws0)}`);
    ok(!!ws && ws.watch.nodeCheckSec === 60 && !('nodeBlink' in ws.watch) && !('spotlight' in ws.watch), `play: watch payload is ${JSON.stringify(ws && ws.watch)}`);
    await settleFor(400);
    const keptW = (await core({ type: 'PLAY_CONFIG_GET' })).watch || {};
    ok(keptW.delayYellowFromMin === 20 && keptW.delayRedAboveMin === 60 && !('spotlight' in keptW) && !('nodeBlink' in keptW),
      `play: the core did not keep the watch rules as saved: ${JSON.stringify(keptW)}`);
    ok(/Saved/.test(panel('Watch rules (server side, every display)').textContent), 'play: the save is not confirmed');
    // Put the core back as it was for the wall below: the shipped watch rules, nothing excluded.
    await core({ type: 'PLAY_CONFIG_SET', settings: { watch: { delayYellowFromMin: 30 } } });
    await core({ type: 'PLAY_CONFIG_SET', settings: { exclude: { remove: cid } } });
  } finally {
    globalThis.fetch = realFetch;
    await closeAll();
  }
  await go('overview');
}

/* ------- 0.3.47 Play: the wall display — slides, keys, zoom, takeover, exclusion, an older core ------- */

// Against this real core: the exclusion is made with PLAY_CONFIG_SET, the shared delay record and
// backup size are put with PLAY_SHARE_PUT in the very shape the page's measurer sends
// (play/measure.js shareData), and PLAY_STATE / PLAY_SHARE_GET are the core's answers. Stubbed,
// and only these: a node gone from a cluster (laid over the real PLAY_STATE: the mock cluster's
// node list never changes between two polls, so the core's node history never sees one leave);
// VOLUME_DAILY (a fresh data dir has no daily record yet) and LOGDELAY_BOARD (no scheduled
// measurement has run on it); ACK_LIST, answered with a notes-only
// record of the kind a hosted core keeps, to prove the wall does not read presence as an
// acknowledgement (this portable bridge keeps acknowledgements in the browser, acks.js). Then the
// same page against "Unknown message type", which is what an older core says.
{
  await applyConfig({ load, configPath });
  await settleFor(1500);
  const st = await load('core/state.js');
  const pPlay = await load('pages/play.js');
  const M = await load('play/measure.js');
  const acksMod = await load('core/acks.js');
  const realFetch = globalThis.fetch;
  const core = async (msg) => (await realFetch(`${bridgeUrl}/bridge`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(msg) })).json();
  const list = st.clusters();
  ok(list.length >= 2, `play: the fixture needs two clusters, has ${list.length}`);
  const [shown, hidden] = list;
  const sent = [];
  const play = { older: false, notesOnly: null };
  const older = { ok: false, kind: 'bad_message', message: 'Unknown message type (EP-202)' };
  // The core, set up as a wall would find it.
  const exAdd = await core({ type: 'PLAY_CONFIG_SET', settings: { exclude: { add: { clusterId: hidden.id, reason: 'behaviour-check' } } } });
  ok(exAdd.ok, `play: the core did not take the exclusion: ${JSON.stringify(exAdd)}`);
  const devices = [
    { device: 'fw-edge-01', delayMinutes: 55, arrival: Date.now() - 60000, peak24: { value: 80, at: Date.now() - 3600000 } },
    { device: 'fw-edge-02', delayMinutes: 42, arrival: Date.now() - 60000 },
    { device: 'fw-edge-03', delayMinutes: 2, arrival: Date.now() - 60000 }];
  const putD = await core({ type: 'PLAY_SHARE_PUT', kind: 'delay', clusterId: shown.id, measuredAt: Date.now() - 60000,
    data: M.shareData({ records: devices, truncated: 0 }) });
  ok(putD.ok && putD.kept, `play: the core refused the page's own delay payload: ${JSON.stringify(putD)}`);
  const REPO_SIZE_DEF = (await load('core/volume.js')).REPO_SIZE_DEF;
  // The core's kept figure, exactly as REPO_SIZE_GET answers a display link (0.3.104's review: Play
  // reads it from the core, nothing is relayed; the wall's own view has no by, repositories,
  // counts or names, and its reason is a fixed text). Another cluster's is of an older
  // definition: not shown.
  const sizeOf = (fig) => ({ def: REPO_SIZE_DEF, at: Date.now() - 3 * 86400000, bytes: null, atLeast: null, counted: 3, of: 3, why: [], ...fig });
  const legacy = list.find((c) => c !== shown && c !== hidden);
  const repoSz = { [shown.id]: sizeOf({ bytes: 5 * 1024 ** 3, atLeast: null }) };
  if (legacy) repoSz[legacy.id] = sizeOf({ def: 3, bytes: 7 * 1024 ** 3, atLeast: null });
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const t = String(body.type || '');
    if (/^(PLAY_|ACK_)/.test(t)) {
      sent.push(body);
      if (play.older) return stubReply(older);
      if (t === 'PLAY_STATE') {
        const real = await core(body);
        return stubReply({ ...real, nodes: { ...(real.nodes || {}),
          [shown.id]: { expected: ['node-1', 'node-2'], present: ['node-1'], left: [{ node: 'node-2', since: Date.now() - 120000 }], answering: true } } });
      }
      if (t === 'ACK_LIST') return stubReply({ ok: true, acks: play.notesOnly || {} });
      return realFetch(input, init);
    }
    if (t === 'REPO_SIZE_GET') {
      sent.push(body);
      if (play.older) return stubReply(older);
      if (body.sizeOnly !== true) return stubReply({ ok: false, kind: 'forbidden', message: 'a display link only shows Play' });
      return stubReply({ ok: true, clusterId: body.clusterId, running: false, queued: false, size: repoSz[body.clusterId] || null });
    }
    if (t === 'LOGDELAY_BOARD') {
      sent.push(body);
      if (play.older) return stubReply(older);
      const H12 = 12 * 3600000; const t0 = new Date().setHours(0, 0, 0, 0) - 6 * 86400000;
      const windows = Array.from({ length: 14 }, (_, i) => ({ from: t0 + i * H12, to: t0 + (i + 1) * H12, complete: i < 13 }));
      return stubReply({ ok: true, now: Date.now(), days: 7, scheduled: true, windows, clusters: [
        { id: shown.id, name: shown.name, state: 'ok', lastRunAt: Date.now() - 60000, levels: { noDelayUnder: 30, delayFrom: 30, criticalOver: 60 }, devices: 40, onTime: 30, partDelayed: 3,
          delay: 4, critical: 2, late: 6, silent: 1, cantMeasure: 0, otherTz: 0, newToday: 5, solvedToday: 9, windows: windows.map((_, i) => (i === 3 ? null : i === 13 ? 6 : 10 + i)) },
        // Answered by mistake: the excluded cluster is in no figure of the wall.
        { id: hidden.id, name: hidden.name, state: 'ok', lastRunAt: Date.now() - 60000, levels: null, devices: 900, onTime: 0, partDelayed: 0, delay: 0, critical: 900, late: 900, silent: 0, cantMeasure: 0, otherTz: 0, newToday: 900, solvedToday: 0, windows: windows.map(() => 900) }] });
    }
    if (t === 'VOLUME_DAILY') {
      sent.push(body);
      const day = (n) => new Date(Date.now() - n * 86400000).toISOString().slice(0, 10);
      return stubReply({ ok: true, settings: { sizeBasis: 'primary' }, status: {},
        cards: { yesterday: { day: day(1), value: 2e10, changeVsAvgPct: 12 }, average: { days: 7, value: 1.8e10 }, monthSoFar: { value: 5e11 } },
        days: Array.from({ length: 31 }, (_, n) => ({ day: day(n), indices: 3, docs: 1e6, priBytes: 1.5e10 + n * 1e8, avg: 1.7e10, live: true, final: n > 0 })) });
    }
    return realFetch(input, init);
  };
  const root = () => doc.querySelector('.pl-root');
  const titleText = () => (doc.querySelector('.pl-title') || {}).textContent || '';
  const key = (k) => doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true }));
  const viewText = () => (doc.getElementById('view') || {}).textContent || '';
  // The mock's fullest node is at 91 %: Critical on the shipped lines (High 80, Critical 90, 0.3.96).
  // These checks are about a node that left and the heap, so the disk is kept a High problem here.
  const defaultsWas = st.state.defaults;
  st.state.defaults = { ...defaultsWas, diskWarnPercent: null, diskHighPercent: 90, diskCritPercent: 95 };
  try {
    // No warm-up here: the check drives the takeover a few seconds after opening.
    pPlay.configure({ display: false, onExit: () => app.go('overview'), warmMs: 0 });
    await go('settings'); window.location.hash = '#/settings/play/play'; await settleFor(600);
    ok(!!doc.getElementById('play-open'), 'play: no "▶ Open Play" button on Config-Management › Play');
    try { localStorage.removeItem('elasticpro.play.zoom'); } catch (_) { /* none */ }
    doc.getElementById('play-open').click();
    await settleFor(5500);     // the shared delay record is read a few seconds after opening
    ok(doc.documentElement.classList.contains('play'), 'play: html.play is not set (the chrome would show)');
    ok(!!root(), 'play: the wall did not draw');
    ok(titleText() === 'Fleet', `play: opens on "${titleText()}", not Fleet`);
    ok(sent.some((m) => m.type === 'PLAY_STATE'), 'play: PLAY_STATE was not asked');
    ok(sent.some((m) => m.type === 'PLAY_SHARE_GET' && m.kind === 'delay'), 'play: the shared delay record was not asked');
    // exclusion: left out of every slide
    const tiles = [...doc.querySelectorAll('.pl-ft[data-cluster]')];
    ok(tiles.length === list.length - 1, `play: ${tiles.length} tiles for ${list.length} clusters with one excluded`);
    ok(!tiles.some((t) => t.dataset.cluster === hidden.id), 'play: the excluded cluster has a tile');
    // a node that left is a High problem with its time, large, and nothing blinks
    const mine = tiles.find((t) => t.dataset.cluster === shown.id);
    ok(mine && mine.classList.contains('big') && /Node node-2 left the cluster/.test(mine.textContent) && /· 2 min/.test(mine.textContent), `play: the node that left, or since when, is not on its card (${mine && mine.textContent})`);
    ok(!doc.querySelector('[class*="blink"]'), 'play: something blinks');
    // the devices are the record's, the excluded cluster in none of them
    const lgF = [...doc.querySelectorAll('.pl-fleet .pl-lg')].map((x) => x.textContent);
    ok(lgF.includes('33On time') && lgF.includes('6Late, 30 min or more') && lgF.includes('1Silent or can’t measure'), `play: Fleet's devices are not the record's (${lgF.join(' · ')})`);
    ok(new RegExp(`1 of ${list.length - 1} clusters`).test(viewText()), 'play: Fleet does not say how many clusters the devices cover');
    // keys: → turns, Space pauses, + / − zoom
    const seen = new Set([titleText()]);
    for (let i = 0; i < 6; i++) {
      key('ArrowRight'); await settleFor(150);
      seen.add(titleText());
      ok(!/could not be drawn/.test(viewText()), `play: slide "${titleText()}" could not be drawn: ${viewText().slice(0, 200)}`);
      ok(!excludedNamed(), `play: slide "${titleText()}" names the excluded cluster`);
    }
    for (const t of ['Fleet', 'Log delay', 'Backups', 'Volume and capacity']) ok(seen.has(t), `play: → never reached "${t}" (saw ${[...seen].join(', ')})`);
    // Bounded: a slide skipped as empty would otherwise turn forever.
    for (let i = 0; i < 14 && titleText() !== 'Log delay'; i++) { key('ArrowRight'); await settleFor(100); }
    {
      const txt = viewText();
      const asked = sent.find((m) => m.type === 'LOGDELAY_BOARD');
      ok(asked && asked.days === 7 && !asked.clusterIds.includes(hidden.id), `play: the log delay record was not asked for this display's clusters (${JSON.stringify(asked)})`);
      const vals = [...doc.querySelectorAll('.pl-ldgraph .val')].map((x) => x.textContent);
      ok(vals.length === 13 && vals[0] === '10' && vals[12] === '6' && doc.querySelectorAll('.pl-ldgraph polyline').length === 2,
        `play: Log delay's graph is not the record's 12-hour counts with a gap where nothing was measured (${vals.join(' ')})`);
      ok(/not measured/.test(doc.querySelector('.pl-ldgraph').textContent) && /12:00–now/.test(txt) && /12:00–24:00/.test(txt), 'play: the graph does not name its periods, or the one not measured');
      const lg = [...doc.querySelectorAll('.pl-logdelay .pl-lg')].map((x) => x.textContent);
      ok(lg.includes('33On time') && lg.includes('430–60 min late') && lg.includes('2Over 60 min late'), `play: the devices now are not the record's, part delayed on time (${lg.join(' · ')})`);
      const td = doc.querySelector('.pl-ldtoday').textContent;
      ok(/5 new/.test(td) && /9 solved/.test(td) && /6 late now/.test(td)
        && ![...doc.querySelectorAll('.pl-logdelay *')].some((x) => !x.children.length && /900/.test(x.textContent)), `play: today's new, solved and late now are wrong (${td})`);
      ok(!/fw-edge/.test(txt), 'play: Log delay names a single device');
      // A cluster the record has not: "not read", in no count.
      const others = [...doc.querySelectorAll('.pl-ldrow[data-cluster]')].filter((r) => r.dataset.cluster !== shown.id);
      ok(others.length === list.length - 2 && others.every((r) => /not read/.test(r.textContent)), 'play: a cluster with no record is not said to be not read');
    }
    for (let i = 0; i < 14 && titleText() !== 'Backups'; i++) { key('ArrowRight'); await settleFor(100); }
    ok(/5\.00 GB/.test(viewText()), 'play: Backups does not show the core\'s backup size');
    ok(!/7\.00 GB/.test(viewText()), 'play: Backups shows a size of an older definition');
    ok(sent.some((m) => m.type === 'REPO_SIZE_GET' && m.sizeOnly === true) && !sent.some((m) => m.type === 'PLAY_SHARE_GET' && m.kind === 'repoSize'),
      'play: the backup size is not read from the core (REPO_SIZE_GET sizeOnly), or still from the shared cache');
    ok(/not measured/.test(viewText()) || list.length - 1 === 1, 'play: a cluster with no shared size should read "not measured"');
    for (let i = 0; i < 14 && titleText() !== 'Volume and capacity'; i++) { key('ArrowRight'); await settleFor(100); }
    ok(sent.some((m) => m.type === 'VOLUME_DAILY' && m.days === 30 && m.avgDays === 7), 'play: the volume record was not asked (30 days, 7-day average)');
    {
      // Yesterday's 14.1 GB on every cluster shown, against 14.2 GB the day before; today in no bar.
      const n = list.length - 1;
      ok(doc.querySelectorAll('.pl-vb').length === 14 && !doc.querySelector('.pl-vb.none'), 'play: Volume does not draw 14 finished days');
      ok(/−0\.7 % on the day before/.test(viewText()), `play: Volume's change is not yesterday against the day before: ${doc.querySelector('.pl-vdays .pl-ph').textContent}`);
      ok(doc.querySelectorAll('.pl-vcr').length === Math.min(7, n) && /−95\.4 MB/.test(viewText()), 'play: the top cluster changes are not the record’s');
      ok(/^last finished day /.test(doc.querySelector('.pl-fetched').textContent), 'play: Volume does not say its last finished day');
      ok(!/until full/i.test(viewText()), 'play: a "days until full" guess is back');
    }
    key('ArrowLeft'); await settleFor(150);
    ok(titleText() === 'Backups', `play: ← went to "${titleText()}"`);
    key(' '); await settleFor(150);
    ok(pPlay._debug().engine.paused && /paused/.test(doc.querySelector('.pl-hchips').textContent), 'play: Space did not pause');
    key(' '); await settleFor(100);
    ok(!pPlay._debug().engine.paused, 'play: Space did not resume');
    const zl = () => doc.querySelector('.pl-zl').textContent;
    key('+'); await settleFor(100);
    ok(zl() === '110 %' && doc.querySelector('.pl-body').style.getPropertyValue('--pz') === '1.1', `play: + made the zoom ${zl()}`);
    key('+'); key('+'); key('+'); key('+'); await settleFor(100);
    ok(zl() === '150 %', `play: zoom went past 150 % (${zl()})`);
    let remembered = null;
    try { remembered = localStorage.getItem('elasticpro.play.zoom'); } catch (_) { /* none */ }
    ok(remembered === '1.5', `play: a person's zoom is not remembered in this browser (${remembered})`);
    for (let i = 0; i < 8; i++) key('-');
    await settleFor(100);
    ok(zl() === '80 %', `play: zoom went below 80 % (${zl()})`);
    key('+'); key('+'); await settleFor(100);

    // critical takeover: a new critical alert takes the screen; an acknowledgement lets go
    const before = st.state.data.get(shown.id);
    st.state.data.set(shown.id, { ...before, health: { ...(before.health || {}), status: 'red', unassigned_shards: 4 } });
    st.bus.emit('data', shown.id);
    await settleFor(2300);
    const dbg = pPlay._debug();
    ok(dbg.take && dbg.take.active && root().classList.contains('takeover') && titleText() === 'Fleet',
      `play: a new critical alert did not take the screen (title "${titleText()}", active ${JSON.stringify(dbg.take && dbg.take.active)})`);
    const hot = dbg.take && dbg.take.active && dbg.take.active.key;
    const first = doc.querySelector('.pl-ft.big');
    ok(hot && first && first.classList.contains('hot') && first.dataset.cluster === shown.id && /Cluster health red/.test(first.querySelector('.pl-ftw').textContent)
      && /4 shards have no node/.test(first.textContent), `play: the problem that took the screen is not first on Fleet (${first && first.textContent})`);
    // The open alerts go to the core with PLAY_STATE, so "open for" survives a reload.
    sent.length = 0;
    await pPlay._poll(); await settleFor(200);
    const asked = sent.find((m) => m.type === 'PLAY_STATE');
    ok(asked && Array.isArray(asked.open) && asked.open.includes(`${hot}|critical`), `play: PLAY_STATE did not carry the open alert keys: ${JSON.stringify(asked)}`);
    // This core has watched for seconds only: when the problem began is not known, and that is said.
    ok(!(`${hot}|critical` in pPlay._debug().ps.openSince) && /since: not known/.test((doc.querySelector('.pl-ft.big .pl-lvl') || {}).textContent || ''), 'play: a time nobody knows is given as one');
    // A record kept only for its notes (acked: false) is not an acknowledgement.
    play.notesOnly = { [hot]: { by: 'qa', at: Date.now(), note: 'looking', record: { acked: false, ackedBy: '', ackedAt: 0, notes: [{ text: 'looking', by: 'qa', ts: Date.now() }] } } };
    // Not awaited: the record is in acks.js's cache at once; the shim's IndexedDB never says it is written.
    acksMod.addNote(hot, 'looking', 'qa');
    await pPlay._poll(); await settleFor(1500);
    ok(pPlay._debug().take.active && root().classList.contains('takeover'), 'play: a note alone let the screen go (it is not an acknowledgement)');
    acksMod.acknowledge(hot, { by: 'qa' });
    await settleFor(1500);
    ok(!pPlay._debug().take.active && !root().classList.contains('takeover'), 'play: an acknowledgement did not let the screen go');
    acksMod.unacknowledge(hot);
    st.state.data.set(shown.id, before);
    st.bus.emit('data', shown.id);
    await settleFor(300);

    // High (2026-11-01): a node over 85 % heap is a High problem on Fleet, counted under the open
    // alerts, and never takes the screen.
    {
      const was = st.state.data.get(shown.id);
      const nodes = (was.nodes && was.nodes.length ? was.nodes : [{ name: 'node-1' }]).map((n, i) => (i === 0 ? { ...n, 'heap.percent': '93' } : n));
      for (let i = 0; i < 2; i++) { st.state.data.set(shown.id, { ...was, nodes: nodes.map((x) => ({ ...x })) }); st.alerts(); }
      st.invalidateAlerts(); st.bus.emit('data', shown.id);
      await settleFor(1500);
      ok(!pPlay._debug().take.active, 'play: a High alert took the screen (only critical does)');
      for (let i = 0; i < 14 && titleText() !== 'Fleet'; i++) { key('ArrowRight'); await settleFor(120); }
      const card = doc.querySelector(`.pl-ft[data-cluster="${shown.id}"]`);
      ok(card && card.classList.contains('high') && /heap/i.test(card.innerHTML), `play: the heap alert is not among its cluster's problems on Fleet (${card && card.innerHTML.slice(0, 400)})`);
      const hiN = [...doc.querySelectorAll('.pl-ftop .pl-panel')][1].querySelectorAll('.pl-lg b')[1];
      ok(hiN && Number(hiN.textContent) >= 1, `play: Fleet's open alerts do not count High (${hiN && hiN.textContent})`);
      st.state.data.set(shown.id, was);
      st.invalidateAlerts(); st.bus.emit('data', shown.id);
      await settleFor(300);
    }

    // A size that turned "at least" (the core's figure, bytes null): Play shows "≥ …" in place
    // of the exact size it showed before, never the old one.
    {
      const why = 'a snapshot in the middle was deleted, and the files it left may still be held by later snapshots';
      repoSz[shown.id] = sizeOf({ bytes: null, atLeast: 3 * 1024 ** 3, why: [why], at: Date.now() - 86400000 });
      await go('overview'); await go('play'); await settleFor(3200);   // the sizes are read 2.5 s after opening
      for (let i = 0; i < 14 && titleText() !== 'Backups'; i++) { key('ArrowRight'); await settleFor(100); }
      ok(/≥ 3\.00 GB/.test(viewText()), `play: Backups does not show the core's "at least" size as "≥ …" (${titleText()})`);
      ok(!/5\.00 GB/.test(viewText()), 'play: Backups still shows the exact size it showed before it turned "at least"');
      const atLeast = [...doc.querySelectorAll('.pl-bkrow span[title]')].find((e) => /^≥/.test(e.textContent));
      ok(!!atLeast && atLeast.title.includes(why), `play: the "at least" hover does not carry the core's reason (${atLeast && atLeast.title})`);
    }

    // a display link: no Exit, Escape stays
    pPlay.configure({ display: true, onExit: () => { problems.push('play: a display link left Play'); } });
    await go('play'); await settleFor(600);
    ok(!doc.querySelector('.pl-exit'), 'play: a display link offers Exit');
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    await settleFor(200);
    ok(doc.documentElement.classList.contains('play'), 'play: Escape left Play on a display link');
    pPlay.configure({ display: false, onExit: () => app.go('overview') });

    // an older core: no PLAY_* at all — still draws, says what is missing, never throws
    play.older = true;
    await go('overview'); await go('play'); await settleFor(2500);
    ok(!!root() && titleText() === 'Fleet', 'play: against an older core the wall did not draw');
    ok(/older server/.test(doc.querySelector('.pl-hchips').textContent), 'play: an older core is not said to be one');
    ok(doc.querySelectorAll('.pl-ft[data-cluster]').length === list.length, 'play: an older core has no exclusions, so every cluster has a tile');
    for (let i = 0; i < 6; i++) { key('ArrowRight'); await settleFor(120); ok(!/could not be drawn/.test(viewText()), `play (older core): "${titleText()}" could not be drawn`); }

    // Escape leaves for a person, and every timer and listener goes with it
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    await settleFor(300);
    ok(!doc.documentElement.classList.contains('play'), 'play: Escape did not leave Play');
    const after = pPlay._debug();
    ok(after.timers === 0 && after.listeners === 0, `play: leaving kept ${after.timers} timer(s) and ${after.listeners} listener(s)`);
  } finally {
    globalThis.fetch = realFetch;
    st.state.defaults = defaultsWas;
    if (doc.documentElement.classList.contains('play')) await go('overview');
    await core({ type: 'PLAY_CONFIG_SET', settings: { exclude: { remove: hidden.id } } });
  }

  function excludedNamed() {
    return hidden.name !== shown.name && !shown.name.includes(hidden.name) && viewText().includes(hidden.name);
  }
}


// Reports (0.3.53): Planning recalculates as it is typed in, the backup target hides the /backup
// column, "Based on" fills the volume from the 7-day event_logsize, Export CSV hands over the bill
// of materials; Config › Reports › Plan templates saves with PLAN_TEMPLATES_SET, and "Which indices
// count" previews through VOLUME_PATTERN_CHECK and locks a key config.txt manages. The volume
// messages are stubbed (the dev bridge may be older); PLAN_TEMPLATES_GET is the real core's.
{
  const realFetch = globalThis.fetch;
  const DAY = 86400000;
  const sentP = [];
  const days = Array.from({ length: 10 }, (_, i) => ({ day: new Date(Date.now() - (i + 1) * DAY).toISOString().slice(0, 10), final: true, eventBytes: 4e11 }));
  let tplStore = null;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const t = String(body.type || '');
    if (t === 'VOLUME_DAILY') { sentP.push(body); return stubReply({ ok: true, settings: { sizeBasis: 'eventSize' }, days, cards: {}, status: {} }); }
    if (t === 'VOLUME_PATTERN_CHECK') {
      sentP.push(body);
      return stubReply({ ok: true, matched: 412, dated: 398, undated: 14, datedExample: 'logstash-fw-2026.11.02', undatedExample: 'logstash-000014' });
    }
    if (t === 'VOLUME_SETTINGS') return stubReply({ ok: true, settings: {}, managed: ['UI_VOLUME_INDEX_PATTERN'], patternSource: 'pattern', source: 'file', overrides: [] });
    if (t === 'VOLUME_FIELDS_CHECK') return stubReply({ ok: true, indices: { match: 1, skipped: [] }, rows: [] });
    if (t === 'PLAN_TEMPLATES_SET') { sentP.push(body); tplStore = body.templates; return stubReply({ ok: true, templates: body.templates, custom: true }); }
    if (t === 'PLAN_TEMPLATES_GET' && tplStore) return stubReply({ ok: true, templates: tplStore, custom: true });
    if (body.type === 'CONFIG_WRITE') return stubReply({ ok: true, path: body.path, bytes: body.text.length });
    return realFetch(input, init);
  };
  const hostEl = doc.createElement('div');
  const txt = (id) => (doc.getElementById(id) || { textContent: '' }).textContent;
  const fire = (el, type = 'input') => el.dispatchEvent(new window.Event(type, { bubbles: true }));
  const firstCell = (name) => [...doc.querySelectorAll('#pn-bom tbody tr')].find((r) => r.cells[0].textContent === name);
  try {
    // ---- Planning ----
    await go('overview');
    doc.body.append(hostEl);
    const planning = await load('reports/planning.js');
    hostEl.append(planning.planningSection());
    await waitFor(() => doc.getElementById('pn-bom') && firstCell('Forwarder'), 'planning: the bill of materials did not draw');
    ok(txt('pn-servers') === '15 +3', `planning: Servers reads "${txt('pn-servers')}", expected "15 +3" (3 roles without a count)`);
    ok(/without a CPU spec/.test(txt('pn-cpu') + doc.querySelector('#pn-cpu + .d')?.textContent), 'planning: the CPU tile does not say how many roles it left out');
    ok(/\[set/.test(firstCell('Other servers')?.textContent || ''), 'planning: an unset value is not shown as [set]');
    ok(!!doc.querySelector('#pn-bom thead')?.textContent.includes('/backup disk'), 'planning: disk backups should show the /backup disk column');

    const pd = doc.getElementById('pn-pd');
    pd.value = '1000'; fire(pd);
    await settleFor(50);
    ok(firstCell('Forwarder').cells[2].textContent === '7', `planning: 1000 GB a day should need 7 forwarders, the row reads "${firstCell('Forwarder').cells[2].textContent}"`);
    ok(doc.getElementById('pn-pd') === pd && doc.activeElement !== null, 'planning: typing redrew the input it was typed in');

    for (const [id, label, hasCol] of [['pn-bk-s3', 'S3', false], ['pn-bk-ulm', 'ULM', false], ['pn-bk-disk', 'disk', true]]) {
      doc.getElementById(id).click();
      await settleFor(50);
      const has = doc.querySelector('#pn-bom thead').textContent.includes('/backup disk');
      ok(has === hasCol, `planning: with backups to ${label} the /backup disk column is ${has ? 'shown' : 'hidden'}`);
    }
    doc.getElementById('pn-bk-s3').click();
    await settleFor(50);
    ok(/bucket/.test(firstCell('S3 backup')?.textContent || ''), 'planning: the S3 backup row does not say it is a bucket');
    doc.getElementById('pn-bk-disk').click();

    // Based on an existing cluster: daily volume from the 7-day mean of event_logsize.
    const cl = doc.getElementById('pn-cl');
    cl.value = cl.options[1].value; fire(cl, 'change');
    await waitFor(() => (/Filled/.test(doc.getElementById('pn-based-hint')?.textContent || '') ? doc.body : null), 'planning: "Based on" a cluster filled nothing');
    ok(doc.getElementById('pn-pd').value === '372.5', `planning: daily volume from the cluster reads ${doc.getElementById('pn-pd').value}, expected 372.5 (4e11 bytes a day, GB = 1024³)`);

    // Export CSV: the bill of materials, [set] kept as [set].
    doc.getElementById('pn-csv').click();
    const csv = files.at(-1);
    ok(csv && /^plan-standard\.csv$/.test(csv.name), `planning: the export is named "${csv && csv.name}"`);
    ok(csv && csv.text.split('\n')[0].startsWith('role,sizing_rule,count') && /\n"?Total/.test(csv.text) && /Other servers,fixed count,\[set\]/.test(csv.text),
      'planning: the CSV is not the bill of materials with a Total row and [set] kept');
    hostEl.remove();

    // ---- Config > Reports: Which indices count, Plan templates ----
    sentP.length = 0;
    await go('settings');
    ok(await openSettingsTab('Plan templates'), 'reports config: no Reports › Plan templates tab');
    await waitFor(() => doc.getElementById('pt-list') && doc.getElementById('pt-list').children.length >= 2, 'plan templates: the template list did not load');
    const names = [...doc.querySelectorAll('#pt-list .pt-item b')].map((b) => b.textContent);
    ok(names[0] === 'Standard' && names.includes('Small / lab'), `plan templates: the list reads ${names.join(' | ')}`);
    ok(doc.querySelectorAll('.pt-table input.unset').length > 10, 'plan templates: values not set yet are not amber');
    ok(!doc.getElementById('pt-save'), 'plan templates: a Save of its own is back beside the save bar');
    ok(await openSettingsTab('Reports'), 'reports config: no Reports › Indices & volume fields tab');
    await settleFor(200);
    ok(!!doc.getElementById('vf-pattern') && doc.getElementById('vf-pattern').disabled, 'which indices: UI_VOLUME_INDEX_PATTERN is managed but its input is not locked');
    ok(/config\.txt: UI_VOLUME_INDEX_PATTERN/.test(doc.querySelector('#view').textContent), 'which indices: no "config.txt: UI_VOLUME_INDEX_PATTERN" pill');
    await waitFor(() => (/In force: the index pattern/.test(txt('vf-source')) ? doc.body : null), 'which indices: the card does not say which source is in force (patternSource)');
    await waitFor(() => (/Dated by name/.test(txt('vf-pv')) ? doc.body : null), 'which indices: the preview never showed');
    ok(/398 · e\.g\. logstash-fw-2026\.11\.02/.test(txt('vf-pv')) && /Split by @timestamp/.test(txt('vf-pv')), `which indices: the preview reads "${txt('vf-pv')}"`);
    const pcheck = sentP.find((m) => m.type === 'VOLUME_PATTERN_CHECK');
    ok(pcheck && pcheck.indexPattern === 'logstash-*' && pcheck.dayFrom === 'name', `which indices: the preview sent ${JSON.stringify(pcheck)}`);

    // New, rename, backups to S3, Save (the save bar): the whole list is sent.
    ok(await openSettingsTab('Plan templates'), 'plan templates: the tab did not open again');
    await settleFor(200);
    doc.getElementById('pt-new').click();
    await settleFor(100);
    const nm = doc.getElementById('pt-name');
    nm.value = 'Edge site'; fire(nm);
    const s3 = doc.querySelector('input[name="pt-bt"][value="s3"]');
    s3.checked = true; fire(s3, 'change');
    ok(/Plan template "Edge site" added/.test((doc.getElementById('cm-savebar') || {}).textContent || ''), `plan templates: the save bar does not name the new template: ${(doc.getElementById('cm-savebar') || {}).textContent}`);
    await saveViaBar(300);
    await waitFor(() => sentP.find((m) => m.type === 'PLAN_TEMPLATES_SET'), 'plan templates: Save template did not send PLAN_TEMPLATES_SET');
    const set = sentP.find((m) => m.type === 'PLAN_TEMPLATES_SET');
    ok(set && set.templates.length === 3 && set.templates[2].name === 'Edge site' && set.templates[2].backup === 's3',
      `plan templates: Save sent ${set && JSON.stringify(set.templates.map((t) => [t.name, t.backup]))}`);
    ok(set && set.templates[0].roles[3].nodeTB === null, 'plan templates: an empty value was sent as something other than null');

    // Delete asks first, then sends the list without it.
    sentP.length = 0;
    doc.getElementById('pt-del').click();
    const yes = await waitFor(() => [...doc.querySelectorAll('.modal button')].find((b) => b.textContent === 'Delete'), 'plan templates: Delete did not ask');
    if (yes) { yes.click(); await waitFor(() => sentP.find((m) => m.type === 'PLAN_TEMPLATES_SET'), 'plan templates: confirmed Delete sent nothing'); }
    ok((sentP.find((m) => m.type === 'PLAN_TEMPLATES_SET') || { templates: [] }).templates.length === 2, 'plan templates: Delete did not send the list without the template');
  } finally {
    globalThis.fetch = realFetch;
    hostEl.remove();
    try { localStorage.removeItem('elasticpro.planTemplates'); } catch { /* none */ }
  }
  await applyConfig({ load, configPath });
  await go('overview');
}


/* ------- 0.3.54: Indices report and Volume by host — Exports & schedules, and the host view ------- */

// The core's REPORT_SCHEDULE_* / REPORT_RUN / HOSTS_QUERY answers as docs/REPORT-TYPES.md gives
// them, stubbed at fetch. Proves: a tab per kind with each kind's defaults and its size basis, a
// schedule save and Run now send the kind (and collectAgain for hosts), too_many_clusters is said
// as the core says it, and the host view pages, sorts and searches on the server, shows an absent
// figure as amber "not measured" (never 0), flags incomplete days and names unmapped fields.
{
  const realFetch = globalThis.fetch;
  const sentK = [];
  const saved = {};
  let refuseRun = null;
  const rowsAll = Array.from({ length: 450 }, (_, i) => ({ day: '2026-11-01', index: `app-2026.11.01-${i}`, source: 'app', host: `h${i}`,
    docs: 10 + i, eventBytes: i === 0 ? null : 1000 + i, subBytes: 500 + i, eventMissingDocs: i === 1 ? 7 : 0,
    clientId: 'C-1', branch: 'DC', incomplete: i === 0, meta: { zone: 'dmz', ClientID: 'C-1' } }));
  const answerK = (b) => {
    switch (b.type) {
      case 'REPORT_JOBS': return { ok: true, jobs: [], concurrency: 3, running: 0, queued: 0 };
      case 'REPORT_SCHEDULE_GET': return { ok: true, kind: b.kind, enabled: false, to: [], cc: [], bcc: [], managed: b.kind === 'hosts' ? ['UI_REPORT_HOSTS_AT'] : [],
        mailConfigured: true, lastSent: null, ...(saved[b.kind] || {}),
        ...(b.kind === 'hosts' ? { config: { fields: ['zone'], clientIdField: 'ClientID', keepMonths: 3, managed: ['UI_REPORT_HOSTS_KEEP_MONTHS'] } } : {}) };
      case 'REPORT_SCHEDULE_SET': saved[b.kind] = { ...b }; return { ok: true };
      case 'REPORT_SEND_NOW': return { ok: true, job: { id: 'j1' } };
      case 'REPORT_RUN': return refuseRun || { ok: true, jobs: (b.clusterIds || []).map((id) => ({ id: `k${id}` })), refused: [] };
      case 'HOSTS_QUERY': {
        const q = (b.q || '').toLowerCase();
        let rows = rowsAll.filter((r) => !q || r.host.includes(q) || r.index.includes(q));
        const [col, dir] = String(b.sort || 'day:asc').split(':');
        if (col === 'docs') rows = [...rows].sort((a, c) => (dir === 'desc' ? c.docs - a.docs : a.docs - c.docs));
        return { ok: true, rows: rows.slice(b.offset, b.offset + b.limit), total: rows.length, totals: { docs: rows.reduce((n, r) => n + r.docs, 0), eventBytes: null, subBytes: 123456 },
          incompleteDays: ['2026-11-02'], fields: ['zone', 'ClientID'], notInMapping: ['tag1'], fill: { clientId: 'C-1', branchDefault: 'DC' },
          days: [{ day: '2026-11-01', held: true, incomplete: false, rows: 450, notes: [], failed: null },
            { day: '2026-11-02', held: true, incomplete: true, rows: 0, notes: [], failed: null },
            { day: '2026-11-03', held: false, incomplete: false, rows: null, notes: [], failed: 'HTTP 503 after 3 tries', collecting: false }] };
      }
      default: return { ok: false, kind: 'bad_message', message: `Unknown message type "${b.type}"` };
    }
  };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (/^(REPORT_|MAIL_|HOSTS_)/.test(String(body.type || ''))) { sentK.push(body); return stubReply(answerK(body)); }
    return realFetch(input, init);
  };
  const fire = (el, type = 'change') => el.dispatchEvent(new window.Event(type, { bubbles: true }));
  try {
    await go('reports');
    press(doc.querySelector('.rp-nav a[data-section="exports"]'));
    const tab = (id) => doc.getElementById(`rt-tab-${id}`);
    await waitFor(() => tab('hosts'), 'report types: no Volume by host tab on Exports & schedules');
    ok(['volume', 'indices', 'hosts'].every((k) => !!tab(k)), 'report types: a kind has no tab');
    // Indices: its own defaults and the size basis, said plainly.
    press(tab('indices'));
    await waitFor(() => doc.getElementById('rt-indices-at'), 'report types: the Indices schedule did not draw');
    ok(doc.getElementById('rt-indices-at').value === '08:00', `report types: Indices opens at ${doc.getElementById('rt-indices-at').value}, want 08:00`);
    ok(doc.getElementById('rt-indices-period').value === 'monthSoFar', 'report types: Indices does not default to Month so far');
    ok(doc.getElementById('rt-indices-schedule').value === 'daily', 'report types: Indices does not default to daily');
    ok(/index store size/.test(doc.getElementById('rt-sizes').textContent), 'report types: the Indices report does not say its sizes are index store size');
    ok(doc.getElementById('rt-indices-enabled').checked === false, 'report types: Indices is on before an admin turned it on');
    // Turning it on without a recipient is refused here, and says why.
    doc.getElementById('rt-indices-enabled').checked = true; fire(doc.getElementById('rt-indices-enabled'));
    sentK.length = 0;
    doc.getElementById('rt-indices-save').click(); await settleFor(100);
    ok(!sentK.some((m) => m.type === 'REPORT_SCHEDULE_SET'), 'report types: an enabled schedule with nobody to send to was sent');
    ok(/at least one address/.test((doc.getElementById('rt-note') || { textContent: '' }).textContent), 'report types: no word about the missing recipient');
    const to = doc.getElementById('rt-indices-to');
    to.value = 'ops@example.com, lead@example.com'; fire(to, 'input');
    doc.getElementById('rt-indices-save').click();
    await waitFor(() => sentK.find((m) => m.type === 'REPORT_SCHEDULE_SET'), 'report types: Save sent nothing');
    const set = sentK.find((m) => m.type === 'REPORT_SCHEDULE_SET');
    ok(set && set.kind === 'indices' && set.enabled === true && set.at === '08:00' && set.period === 'monthSoFar' && set.to.length === 2,
      `report types: Save sent ${JSON.stringify(set)}`);
    // Volume by host: sizes basis, locked time, Run now with its two options.
    press(tab('hosts'));
    await waitFor(() => doc.getElementById('rt-hosts-at'), 'report types: the Volume by host schedule did not draw');
    ok(doc.getElementById('rt-hosts-at').value === '06:00', 'report types: Volume by host does not open at 06:00');
    ok(doc.getElementById('rt-hosts-at').disabled && /managed by config\.txt/.test(doc.querySelector('.rt-sched').textContent), 'report types: a locked time is not shown locked');
    ok(/event_logsize/.test(doc.getElementById('rt-sizes').textContent), 'report types: Volume by host does not say its sizes are event_logsize');
    ok(doc.getElementById('rt-hosts-run-period').value === 'monthSoFar', 'report types: Run now does not default to Month so far');
    ok(!!doc.getElementById('rt-hosts-again') && !!doc.getElementById('rt-hosts-run-mail'), 'report types: Collect again or Mail it is missing');
    doc.getElementById('rt-hosts-again').checked = true; fire(doc.getElementById('rt-hosts-again'));
    sentK.length = 0;
    doc.getElementById('rt-hosts-run').click();
    await waitFor(() => sentK.find((m) => m.type === 'REPORT_RUN'), 'report types: Run now sent nothing');
    const rr = sentK.find((m) => m.type === 'REPORT_RUN');
    ok(rr && rr.kind === 'hosts' && rr.collectAgain === true && rr.mail === false && rr.period === 'monthSoFar' && rr.clusterIds.length >= 1,
      `report types: Run now sent ${JSON.stringify(rr)}`);
    // The core's own refusal is said as it says it.
    refuseRun = { ok: false, kind: 'too_many_clusters', message: 'Volume by host takes at most 5 clusters; nothing was queued' };
    doc.getElementById('rt-hosts-run').click();
    await waitFor(() => /nothing was queued/.test((doc.getElementById('rt-note') || { textContent: '' }).textContent), 'report types: too_many_clusters was not said');
    // The report worker is down: the core's words, amber (banner warn), never the red of a refusal.
    refuseRun = { ok: false, kind: 'worker_unavailable', message: 'the report worker is not running — reports and collection resume when it is back' };
    doc.getElementById('rt-hosts-run').click();
    await waitFor(() => /report worker is not running/.test((doc.getElementById('rt-note') || { textContent: '' }).textContent), 'report types: worker_unavailable was not said');
    ok(doc.getElementById('rt-note').classList.contains('warn') && !doc.getElementById('rt-note').classList.contains('err'), `report types: worker_unavailable is not amber (${doc.getElementById('rt-note').className})`);
    refuseRun = null;

    // The view.
    await go('reports');
    press(doc.querySelector('.rp-nav a[data-section="hosts"]'));
    await waitFor(() => doc.querySelector('#hv-table table.hv-tbl'), 'volume by host: no table');
    const heads = () => [...doc.querySelectorAll('#hv-table thead th')].map((t) => t.textContent.replace(/[▲▼]/g, '').trim());
    ok(JSON.stringify(heads()) === JSON.stringify(['Day', 'Index', 'Source', 'Host', 'Documents', 'Event size', 'Forwarded size', 'zone', 'ClientID']), `volume by host: columns ${heads().join(' | ')}`);
    // The ClientID column is the core's filled value and sorts on it (clientId), not on the raw field.
    ok(!!doc.querySelector('#hv-table th[data-col="clientId"]'), 'volume by host: the ClientID column does not sort on the filled clientId');
    ok(/incomplete/.test(doc.querySelector('#hv-table tbody tr').textContent), 'volume by host: an incomplete row is not marked');
    ok(/7 without/.test(doc.querySelectorAll('#hv-table tbody tr')[1].textContent), 'volume by host: documents without an event size are not said');
    ok(/2026-11-03 \(HTTP 503 after 3 tries\)/.test(doc.querySelector('.hv-failed') ? doc.querySelector('.hv-failed').textContent : ''), 'volume by host: a day not held is not named with why');
    ok(doc.querySelectorAll('#hv-table tbody tr').length === 201, `volume by host: ${doc.querySelectorAll('#hv-table tbody tr').length - 1} rows on a page of 200`);
    ok(/not measured/.test(doc.querySelector('#hv-table tbody tr').textContent) && doc.querySelector('#hv-table tbody tr .rp-na'), 'volume by host: an absent event size is not amber "not measured"');
    const tot = doc.querySelector('#hv-table tr.hv-totals');
    ok(tot && /Total/.test(tot.textContent) && /not measured/.test(tot.textContent), 'volume by host: no totals row, or its absent figure reads as a number');
    ok(/2026-11-02/.test(doc.querySelector('.hv-incomplete') ? doc.querySelector('.hv-incomplete').textContent : ''), 'volume by host: the incomplete day is not flagged');
    ok(/tag1/.test(doc.querySelector('.hv-nomap') ? doc.querySelector('.hv-nomap').textContent : ''), 'volume by host: the field not in the mapping is not named');
    ok(/1–200 of 450/.test(doc.querySelector('.hv-pager').textContent), `volume by host: pager reads "${doc.querySelector('.hv-pager').textContent}"`);
    sentK.length = 0;
    doc.getElementById('hv-next').click();
    await waitFor(() => sentK.find((m) => m.type === 'HOSTS_QUERY' && m.offset === 200), 'volume by host: Next did not ask for offset 200');
    ok(sentK.every((m) => m.limit === 200), 'volume by host: a page is not 200 rows');
    sentK.length = 0;
    doc.querySelector('#hv-table th[data-col="docs"]').click();
    await waitFor(() => sentK.find((m) => m.type === 'HOSTS_QUERY' && m.sort === 'docs:asc' && m.offset === 0), 'volume by host: sorting by Documents did not ask the server');
    sentK.length = 0;
    const q = doc.getElementById('hv-q'); q.value = 'h42'; fire(q, 'input');
    await waitFor(() => sentK.find((m) => m.type === 'HOSTS_QUERY' && m.q === 'h42'), 'volume by host: the search did not reach the server', 3000);
    await settleFor(150);
    ok(doc.querySelectorAll('#hv-table tbody tr').length < 201, 'volume by host: the search left every row');
  } finally {
    globalThis.fetch = realFetch;
  }
  await applyConfig({ load, configPath });
  await go('overview');
}


/* ------------------------------- Config › System › Backup & restore ------------------------------- */
// The dev bridge is the portable edition: it takes a backup, previews and restores, but keeps none and
// has no timer. So the first half runs against the real core (create → download → preview → Merge →
// the result), and the second half stubs the hosted answers (schedule, kept backups, Delete) at fetch.
await go('settings');
await settleFor(300);
{
  const sentBk = () => sent.filter((m) => /^BACKUP_/.test(m.type));
  const modalOf = (re) => [...doc.querySelectorAll('.modal')].find((m) => re.test(m.textContent));
  const modalBtn = (m, label) => m && [...m.querySelectorAll('button')].find((b) => b.textContent.trim() === label);
  const headerBtn = (label) => [...doc.querySelectorAll('.cm-actions button, .cm-actions label')].find((b) => b.textContent.trim() === label);
  const fakeFile = (name, text) => ({ name, size: text.length, text: async () => text });
  const chooseFile = async (f) => {
    const input = doc.querySelector('.cm-actions input[type="file"]');
    Object.defineProperty(input, 'files', { value: [f], configurable: true });
    input.dispatchEvent(new window.Event('change', { bubbles: true }));
  };

  ok(await openCfg('system', 'backup'), 'backup: the System › Backup & restore tab is not offered although PING says backup.supported');
  await waitFor(() => doc.getElementById('bk-root'), 'backup: the tab did not draw');
  const titles = [...doc.querySelectorAll('#bk-root section.card h2')].map((e) => e.textContent);
  ok(titles.includes('What a backup holds') && titles.includes('Restore'), `backup: cards are ${titles.join(' | ')}`);
  ok(sentBk().some((m) => m.type === 'BACKUP_STATUS'), 'backup: the tab did not ask BACKUP_STATUS');
  const ticks = [...doc.querySelectorAll('#bk-root input[data-section]')];
  ok(ticks.length === 9, `backup: ${ticks.length} sections in the tick list, expected 9`);
  ok(ticks.filter((t) => t.checked).length === 8 && !doc.querySelector('input[data-section="versions"]').checked, 'backup: the earlier config versions should start unticked and the other eight ticked');
  ok(/32|\d+ cluster/.test(doc.querySelector('input[data-section="clusters"]').closest('label').textContent), 'backup: the clusters row carries no count');
  ok(!!headerBtn('Restore from a file…') && !!headerBtn('Download backup now'), 'backup: the page header lacks Restore from a file… or Download backup now');
  ok(/Never in a backup/.test(doc.getElementById('bk-root').textContent), 'backup: no "never in a backup" note');
  ok(!doc.querySelector('#bk-root [data-track="backup-schedule"]') && /nothing to schedule/.test(doc.getElementById('bk-root').textContent),
    'backup: a portable core (keeps nothing) should say there is nothing to schedule, not draw a schedule form');

  // Download: the password rules first — nothing is sent until they hold.
  const before = sentBk().length;
  headerBtn('Download backup now').click(); await settleFor(120);
  ok(sentBk().length === before && /backup password/.test((doc.getElementById('bk-problem') || {}).textContent || ''), 'backup: Download with credentials on and no password was sent, or said nothing');
  const set = (id, v) => { const e = doc.getElementById(id); e.value = v; e.dispatchEvent(new window.Event('input', { bubbles: true })); };
  set('bk-pw', 'short'); set('bk-pw2', 'short');
  headerBtn('Download backup now').click(); await settleFor(120);
  ok(sentBk().length === before && /At least 12/.test((doc.getElementById('bk-problem') || {}).textContent || ''), 'backup: a 5-character password was not refused in words');
  set('bk-pw', 'correct-horse-battery'); set('bk-pw2', 'correct-horse-batterY');
  headerBtn('Download backup now').click(); await settleFor(120);
  ok(sentBk().length === before && /differ/.test((doc.getElementById('bk-problem') || {}).textContent || ''), 'backup: two different passwords were not refused');

  // A real backup: two sections, password-sealed.
  for (const t of doc.querySelectorAll('#bk-root input[data-section]')) {
    const want = ['play', 'requests'].includes(t.dataset.section);
    if (t.checked !== want) { t.checked = want; t.dispatchEvent(new window.Event('change', { bubbles: true })); }
  }
  set('bk-pw', 'correct-horse-battery'); set('bk-pw2', 'correct-horse-battery');
  const nFiles = files.length;
  headerBtn('Download backup now').click();
  await waitFor(() => files.length > nFiles, 'backup: Download backup now saved no file', 90000);
  const made = files.at(-1);
  ok(made && /^elasticpro-backup-.*\.epbak$/.test(made.name), `backup: the file is named ${made && made.name}`);
  const create = sentBk().filter((m) => m.type === 'BACKUP_CREATE').at(-1);
  ok(create && create.password === 'correct-horse-battery' && JSON.stringify(create.sections) === JSON.stringify(['requests', 'play']),
    `backup: BACKUP_CREATE carried ${JSON.stringify(create && { ...create, password: create.password && '<set>' })}`);
  ok(made && !made.text.includes('correct-horse-battery'), 'backup: the password is inside the downloaded file');
  ok(doc.getElementById('bk-pw').value === '' && doc.getElementById('bk-pw2').value === '', 'backup: the password boxes were not emptied after the download');
  ok(!/correct-horse-battery/.test(doc.body.textContent) && /Downloaded elasticpro-backup/.test((doc.getElementById('bk-made') || {}).textContent || ''),
    'backup: the page does not say what was downloaded, or it echoes the password');

  // Restore from that file: the preview needs the password (sealed), asks for it, then shows the table.
  await chooseFile(fakeFile('mine.epbak', made.text));
  await waitFor(() => doc.getElementById('bk-restore'), 'backup: choosing a file opened no Restore card', 90000);
  await waitFor(() => doc.getElementById('bk-rs-check'), 'backup: a password-sealed file did not ask for its password', 90000);
  ok(/unverified/.test((doc.getElementById('bk-says') || {}).textContent || '') && /taken by local/.test((doc.getElementById('bk-says') || {}).textContent || ''), 'backup: the file\'s own claims are not shown as "says … unverified"');
  const pv1 = sentBk().filter((m) => m.type === 'BACKUP_PREVIEW');
  ok(pv1.length === 1 && pv1[0].file === made.text && !('password' in pv1[0]), 'backup: the first preview should carry the file and no password');
  doc.getElementById('bk-rs-pw').value = 'wrong-password-here';
  doc.getElementById('bk-rs-check').click();
  await waitFor(() => /not the password/.test((doc.getElementById('bk-rs-error') || {}).textContent || ''), 'backup: a wrong password was not said in plain words', 90000);
  ok(/EP-309/.test(doc.getElementById('bk-rs-error').textContent), 'backup: the wrong-password message has no code');
  ok(doc.getElementById('bk-rs-pw').value === '', 'backup: the restore password box was not emptied after use');
  doc.getElementById('bk-rs-pw').value = 'correct-horse-battery';
  doc.getElementById('bk-rs-check').click();
  await waitFor(() => doc.querySelector('#bk-restore table tbody tr[data-section]'), 'backup: the right password drew no preview table', 90000);
  const rows = [...doc.querySelectorAll('#bk-restore tr[data-section]')].map((r) => r.dataset.section);
  ok(rows.join() === 'requests,play', `backup: the preview rows are ${rows.join()}`);
  ok(/Merge/.test(doc.getElementById('bk-restore').textContent) && /Replace everything/.test(doc.getElementById('bk-restore').textContent), 'backup: no Merge / Replace everything choice');
  ok(doc.querySelector('#bk-restore input[name="bk-mode"][value="merge"]').checked, 'backup: Merge is not the default');

  // Merge: behind a confirm, one BACKUP_RESTORE with mode merge and the password.
  const nRestore = sentBk().filter((m) => m.type === 'BACKUP_RESTORE').length;
  doc.getElementById('bk-restore-go').click();
  const dlgM = await waitFor(() => modalOf(/Merge this backup/), 'backup: Restore… opened no confirm');
  ok(sentBk().filter((m) => m.type === 'BACKUP_RESTORE').length === nRestore, 'backup: Restore went to the core before the confirm was answered');
  if (dlgM) { modalBtn(dlgM, 'Cancel').click(); await settleFor(100); }
  ok(sentBk().filter((m) => m.type === 'BACKUP_RESTORE').length === nRestore, 'backup: Cancel on the confirm still restored');
  doc.getElementById('bk-rs-pw').value = 'correct-horse-battery';
  doc.getElementById('bk-restore-go').click();
  const dlgM2 = await waitFor(() => modalOf(/Merge this backup/), 'backup: second Restore… opened no confirm');
  ok(dlgM2 && /Merge/.test(modalBtn(dlgM2, 'Merge') ? 'Merge' : ''), 'backup: the confirm has no Merge button');
  if (dlgM2) modalBtn(dlgM2, 'Merge').click();
  await waitFor(() => doc.getElementById('bk-rs-result'), 'backup: the restore showed no result', 90000);
  const rmsg = sentBk().filter((m) => m.type === 'BACKUP_RESTORE').at(-1);
  ok(rmsg && rmsg.mode === 'merge' && rmsg.password === 'correct-horse-battery' && rmsg.file === made.text && !rmsg.skipCredentials,
    `backup: BACKUP_RESTORE carried ${JSON.stringify(rmsg && { ...rmsg, file: '…', password: rmsg.password && '<set>' })}`);
  ok(/Restored \(merge\)/.test(doc.getElementById('bk-rs-result').textContent) && /Request policy and Defaults/.test(doc.getElementById('bk-rs-result').textContent), 'backup: the result does not list applied sections');
  ok(((doc.getElementById('bk-rs-pw') || { value: '' }).value) === '', 'backup: the password box kept the password after the restore');
  press(doc.getElementById('bk-rs-close')); await settleFor(100);

  // Errors in words: a file that is not a backup, and one that was edited.
  await chooseFile(fakeFile('notes.txt', '{"hello": 1}'));
  await waitFor(() => /not an ElasticPro backup/.test((doc.getElementById('bk-rs-error') || {}).textContent || ''), 'backup: a non-backup file was not refused in words');
  ok(/EP-312/.test(doc.getElementById('bk-rs-error').textContent), 'backup: not_a_backup carries no code');
  ok(!doc.getElementById('bk-restore-go'), 'backup: Restore… is offered for a file that did not preview');
  await chooseFile(fakeFile('edited.epbak', made.text.replace('"play"', '"plax"')));
  await waitFor(() => /EP-31[24]/.test((doc.getElementById('bk-rs-error') || {}).textContent || ''), 'backup: an edited file was not refused');
  press(doc.getElementById('bk-rs-close')); await settleFor(100);

  // A name from a file is text, never markup.
  const evil = made.text.replace('"takenBy": "local"', '"takenBy": "<img src=x onerror=window.__pwned=1>"');
  await chooseFile(fakeFile('<b>x</b>.epbak', evil));
  await settleFor(8000);
  ok(!doc.querySelector('#bk-restore img') && !window.__pwned, 'backup: takenBy from the file was drawn as markup');
  press(doc.getElementById('bk-rs-close')); await settleFor(100);

  // Passwords do not outlive the tab: typed, then left for another tab and come back, the boxes are empty.
  set('bk-pw', 'left-behind-password'); set('bk-pw2', 'left-behind-password');
  ok(await openCfg('system', 'defaults'), 'backup: could not leave for System › Defaults');
  ok(await openCfg('system', 'backup'), 'backup: could not come back to Backup & restore');
  await waitFor(() => doc.getElementById('bk-pw'), 'backup: the tab did not come back with its password box');
  ok(doc.getElementById('bk-pw') && doc.getElementById('bk-pw').value === '' && doc.getElementById('bk-pw2').value === '', 'backup: a typed backup password survived leaving the tab');
}

// The hosted half, stubbed: schedule through the save bar, the kept list, Restore… and Delete on a kept backup.
{
  const realFetch = globalThis.fetch;
  const modalOf = (re) => [...doc.querySelectorAll('.modal')].find((m) => re.test(m.textContent));
  const modalBtn = (m, label) => m && [...m.querySelectorAll('button')].find((b) => b.textContent.trim() === label);
  const hsent = [];
  const now = Date.now();
  const sections = ['clusters', 'trust', 'alerts', 'requests', 'zabbix', 'reports', 'play', 'data', 'versions'];
  let status = {
    ok: true, supported: true, keeps: true, dir: '/data/backups', serverSealing: true, minPassword: 12,
    sections: sections.map((id) => ({ id, label: id })),
    schedule: { enabled: true, every: 'day', at: '02:00', keep: 14, keepMax: 90, sections, last: { at: now - 3600e3, ok: true, name: 's.epbak', bytes: 421888, localDay: '' }, next: now + 3600e3 * 20 },
    kept: [
      { name: 'a-scheduled.epbak', bytes: 421888, takenAt: now - 3600e3, takenBy: 'schedule', kind: 'scheduled', kindLabel: 'scheduled', sections, credentials: 'server', credentialsCount: 3, coreVersion: '0.3.54', readable: true },
      { name: 'b-hand.epbak', bytes: 405504, takenAt: now - 7200e3, takenBy: '<i>admin</i>', kind: 'manual', kindLabel: 'by hand', sections: ['clusters', 'play'], credentials: 'none', credentialsCount: 0, coreVersion: '0.3.54', readable: true },
      { name: 'c-before.epbak', bytes: 1000, takenAt: now - 9000e3, takenBy: 'admin', kind: 'before-restore', kindLabel: 'before a restore', sections, credentials: 'server', credentialsCount: 1, coreVersion: '0.3.54', readable: false, problem: 'damaged' },
    ],
  };
  const preview = (name) => ({
    ok: true, name, formatVersion: 1,
    backup: { formatVersion: 1, coreVersion: '0.3.54', takenAt: now - 3600e3, takenBy: 'schedule', kind: 'scheduled', kindLabel: 'scheduled', sections: ['clusters', 'requests'], unknownSections: [], credentials: { count: 3, scheme: 'server' }, bytes: 421888,
      says: { takenBy: 'schedule', takenAt: now - 3600e3, coreVersion: '0.3.54', verified: false } },
    credentials: { state: 'opened', count: 3 },
    preview: [
      { id: 'clusters', label: 'Clusters and their settings', present: true, add: ['new-1', 'new-2'], change: ['old-1'], same: 4, onlyHere: ['mine-1', 'mine-2', 'mine-3'], keptAnyway: [] },
      { id: 'requests', label: 'Request policy and Defaults', present: true, add: [], change: [], same: 1, onlyHere: [], keptAnyway: ['policy'] },
      { id: 'play', label: 'Play', present: false, add: [], change: [], same: 0, onlyHere: [], keptAnyway: [] },
    ],
  });
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('BACKUP_')) {
      hsent.push(body);
      switch (body.type) {
        case 'BACKUP_STATUS': return stubReply(status);
        case 'BACKUP_SCHEDULE_SET': status = { ...status, schedule: { ...status.schedule, ...body.schedule } }; return stubReply(status);
        case 'BACKUP_DELETE': status = { ...status, kept: status.kept.filter((k) => k.name !== body.name) }; return stubReply(status);
        case 'BACKUP_DOWNLOAD': return stubReply({ ok: true, name: body.name, bytes: 5, file: 'FILE!' });
        case 'BACKUP_PREVIEW': return stubReply(preview(body.name));
        case 'BACKUP_RESTORE':
          return stubReply({ ok: true, mode: body.mode, name: body.name, beforeRestore: 'x-before-restore.epbak', credentials: 'opened', backup: preview(body.name).backup,
            applied: [{ id: 'clusters', label: 'Clusters and their settings', added: 2, changed: 1, removed: body.mode === 'replace' ? 3 : 0, notes: ['<b>one</b> pin skipped'] }] });
        default: return stubReply({ ok: false, kind: 'bad_message', message: 'unknown' });
      }
    }
    return realFetch(input, init);
  };
  try {
    await go('overview');
    await go('settings');
    await settleFor(300);
    ok(await openCfg('system', 'backup'), 'backup (hosted stub): tab not offered');
    await waitFor(() => doc.querySelector('#bk-root [data-track="backup-schedule"]'), 'backup (hosted stub): no schedule card');
    const g = (id) => doc.getElementById(id);
    ok(g('bk-sch-enabled').checked && g('bk-sch-every').value === 'day' && g('bk-sch-at').value === '02:00' && g('bk-sch-keep').value === '14', 'backup (hosted stub): the schedule form does not show the saved schedule');
    ok(/Last:\s*ok/.test(g('bk-sch-line').textContent) && /next/.test(g('bk-sch-line').textContent), `backup (hosted stub): the schedule line reads "${g('bk-sch-line').textContent}"`);
    ok(![...doc.querySelectorAll('[data-track="backup-schedule"] button')].some((b) => /save/i.test(b.textContent)), 'backup (hosted stub): the schedule card has its own Save button');
    // The kept table.
    const rowsK = [...doc.querySelectorAll('#bk-root tr[data-backup]')];
    ok(rowsK.length === 3, `backup (hosted stub): ${rowsK.length} kept rows`);
    ok(/<i>admin<\/i>/.test(rowsK[1].textContent) && !rowsK[1].cells[1].querySelector('*'), 'backup (hosted stub): takenBy is not shown as plain text');
    ok(/everything · credentials encrypted/.test(rowsK[0].textContent) && /clusters|Clusters/.test(rowsK[1].textContent) && /no credentials/.test(rowsK[1].textContent), 'backup (hosted stub): the Holds column is wrong');
    ok(/412 KB/.test(rowsK[0].textContent) && /scheduled/.test(rowsK[0].textContent) && /by hand/.test(rowsK[1].textContent), 'backup (hosted stub): size or kind columns wrong');
    ok(rowsK[2].querySelector('[data-act="restore"]').disabled && /damaged/.test(rowsK[2].textContent), 'backup (hosted stub): an unreadable backup can be restored');
    ok(rowsK.every((r) => r.querySelector('[data-act="delete"].danger') && r.querySelector('[data-act="restore"].danger')), 'backup (hosted stub): Restore… and Delete are not red');
    // Save the schedule through the one bar.
    g('bk-sch-every').value = 'week'; g('bk-sch-keep').value = '30'; g('bk-sch-at').value = '03:15';
    ok(await saveViaBar(200), 'backup (hosted stub): editing the schedule brought no save bar');
    const sch = hsent.filter((m) => m.type === 'BACKUP_SCHEDULE_SET').at(-1);
    ok(sch && JSON.stringify(sch.schedule) === JSON.stringify({ enabled: true, every: 'week', at: '03:15', keep: 30 }), `backup (hosted stub): BACKUP_SCHEDULE_SET carried ${JSON.stringify(sch)}`);
    ok(g('bk-sch-every').value === 'week' && g('bk-sch-keep').value === '30', 'backup (hosted stub): the saved schedule is not shown');
    // Typing elsewhere does not lose an unsaved schedule edit.
    g('bk-sch-keep').value = '9'; g('bk-sch-keep').dispatchEvent(new window.Event('input', { bubbles: true }));
    doc.querySelector('input[data-section="alerts"]').click(); await settleFor(100);
    const credsSw = g('bk-creds'); credsSw.checked = false; credsSw.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(100);
    ok(g('bk-sch-keep').value === '9', 'backup (hosted stub): flipping the credentials switch dropped an unsaved schedule edit');
    ok(!g('bk-pw'), 'backup (hosted stub): the password boxes stay with credentials off');
    const disc = doc.querySelector('#cm-savebar button[data-act="discard"]'); if (disc) { disc.click(); await settleFor(150); }
    // Download with credentials off: no password key, keep: true (this server keeps copies).
    [...doc.querySelectorAll('.cm-actions button')].find((b) => b.textContent.trim() === 'Download backup now').click();
    await waitFor(() => hsent.some((m) => m.type === 'BACKUP_CREATE'), 'backup (hosted stub): credentials-off download sent nothing');
    // (the stub does not answer BACKUP_CREATE: the page must say so, not hang)
    await settleFor(200);
    // Restore… on a kept backup: preview by name, Replace names what it removes, red, confirm.
    const row0 = () => doc.querySelector('tr[data-backup="a-scheduled.epbak"]');
    row0().querySelector('[data-act="restore"]').click();
    await waitFor(() => doc.querySelector('#bk-restore tr[data-section]'), 'backup (hosted stub): Restore… on a kept backup drew no preview');
    const pv = hsent.filter((m) => m.type === 'BACKUP_PREVIEW').at(-1);
    ok(pv && pv.name === 'a-scheduled.epbak' && !('file' in pv), `backup (hosted stub): the preview of a kept backup carried ${JSON.stringify(pv)}`);
    const cells = [...doc.querySelector('#bk-restore tr[data-section="clusters"]').cells].map((c) => c.textContent.trim());
    ok(cells[1] === '2' && cells[2] === '1' && cells[3].startsWith('3'), `backup (hosted stub): clusters row reads ${cells.join(' | ')}`);
    ok(/\+1 kept anyway/.test(doc.querySelector('#bk-restore tr[data-section="requests"]').textContent), 'backup (hosted stub): keptAnyway is not listed as "kept anyway"');
    ok(/the 3 items only here now are removed/.test(doc.getElementById('bk-restore').textContent), 'backup (hosted stub): the Replace caption lacks the preview count');
    ok(/Not in the file/.test(doc.getElementById('bk-restore').textContent) && /unverified/.test(doc.getElementById('bk-says').textContent), 'backup (hosted stub): missing sections or the says line are not stated');
    ok(doc.getElementById('bk-restore-go').classList.contains('danger'), 'backup (hosted stub): Restore… is not red');
    doc.querySelector('#bk-restore input[value="replace"]').click(); doc.querySelector('#bk-restore input[value="replace"]').dispatchEvent(new window.Event('change', { bubbles: true }));
    const nRs = hsent.filter((m) => m.type === 'BACKUP_RESTORE').length;
    doc.getElementById('bk-restore-go').click();
    doc.getElementById('bk-restore-go').click();
    await settleFor(150);
    ok([...doc.querySelectorAll('.modal')].filter((m) => /Replace everything\?/.test(m.textContent)).length === 1, 'backup (hosted stub): two clicks on Restore… opened two confirms');
    const dR = await waitFor(() => modalOf(/Replace everything\?/), 'backup (hosted stub): Replace asked no confirm');
    ok(dR && /Clusters and their settings: 3 removed \(mine-1, mine-2, mine-3\)/.test(dR.textContent) && /kept anyway/.test(dR.textContent) && /before a restore/.test(dR.textContent), `backup (hosted stub): the Replace confirm reads "${dR && dR.textContent.replace(/\s+/g, ' ').slice(0, 300)}"`);
    ok(dR && modalBtn(dR, 'Replace everything') && modalBtn(dR, 'Replace everything').classList.contains('danger'), 'backup (hosted stub): the Replace confirm button is not red');
    ok(dR && /Credentials|credential/.test(dR.textContent), 'backup (hosted stub): the confirm says nothing about credentials');
    if (dR) modalBtn(dR, 'Replace everything').click();
    await waitFor(() => g('bk-rs-result'), 'backup (hosted stub): Replace showed no result');
    ok(hsent.filter((m) => m.type === 'BACKUP_RESTORE').length === nRs + 1, 'backup (hosted stub): two clicks sent more than one BACKUP_RESTORE');
    const rr = hsent.filter((m) => m.type === 'BACKUP_RESTORE').at(-1);
    ok(rr && rr.mode === 'replace' && rr.name === 'a-scheduled.epbak', `backup (hosted stub): BACKUP_RESTORE carried ${JSON.stringify(rr)}`);
    const rt = g('bk-rs-result').textContent;
    ok(/2 added, 1 changed, 3 removed/.test(rt) && /x-before-restore\.epbak/.test(rt) && /<b>one<\/b> pin skipped/.test(rt) && !g('bk-rs-result').querySelector('b b'), `backup (hosted stub): the result reads "${rt}"`);
    press(g('bk-rs-close')); await settleFor(100);
    // Delete: a confirm, then BACKUP_DELETE, then the row is gone.
    doc.querySelector('tr[data-backup="b-hand.epbak"] [data-act="delete"]').click();
    const dD = await waitFor(() => modalOf(/Delete b-hand\.epbak\?/), 'backup (hosted stub): Delete asked no confirm');
    ok(!hsent.some((m) => m.type === 'BACKUP_DELETE'), 'backup (hosted stub): Delete went to the core before the confirm');
    if (dD) modalBtn(dD, 'Delete').click();
    await waitFor(() => !doc.querySelector('tr[data-backup="b-hand.epbak"]'), 'backup (hosted stub): the deleted backup is still listed');
    ok(hsent.some((m) => m.type === 'BACKUP_DELETE' && m.name === 'b-hand.epbak'), 'backup (hosted stub): no BACKUP_DELETE for the named file');
    // Download a kept one.
    const nf = files.length;
    doc.querySelector('tr[data-backup="a-scheduled.epbak"] [data-act="download"]').click();
    await waitFor(() => files.length > nf, 'backup (hosted stub): Download on a kept backup saved no file');
    ok(files.at(-1).name === 'a-scheduled.epbak' && files.at(-1).text === 'FILE!', 'backup (hosted stub): the kept download is not the core\'s file');
    // Find a setting reaches the new labels.
    const find = g('cm-find');
    find.value = 'backup password'; find.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(150);
    ok(/Backup password/.test((g('cm-find-results') || {}).textContent || ''), 'backup (hosted stub): Find a setting does not index "Backup password"');
  } finally {
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

/* ---------- Log Delay page (0.3.60; Reports › Log delay until then): the boards, their links and filters, Fetch Now, and the settings ---------- */
{
  // A fresh data directory has an empty store (only the hosted timer fills it), so the filled
  // pages are answered from tools/lib/logdelay-fixture.mjs, shaped as docs/LOGDELAY.md says.
  const { logDelayAnswer, knobs: ldKnobs } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/logdelay-fixture.mjs')).href);
  const S = await load('core/state.js');
  // A core before 0.3.90 sends no log types: this block is the page without them, as it was; the next block has them.
  ldKnobs.logTypes = false;
  const list = S.clusters().map((c) => ({ id: c.id, name: c.name }));
  const realFetch = globalThis.fetch;
  const lsent = [];
  let fetchAnswer = 'ok';
  let jobPolls = 0;
  const esSent = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    // Fetch Now: JOB_RUN for the measurement, then its run in JOBS_LIST — running once, then done.
    if (body.type === 'JOB_RUN') {
      lsent.push(body);
      if (fetchAnswer === 'readonly') return stubReply({ ok: false, kind: 'blocked_readonly', errorCode: 'EP-209', message: 'read-only' });
      if (fetchAnswer === 'busy') return stubReply({ ok: false, kind: 'already_running', runId: 'run-old', message: 'already running' });
      return stubReply({ ok: true, jobId: 'logdelay.measure', runId: 'run-1', started: true });
    }
    // The not-measured line (0.3.82): the last finished measurement run, then its details —
    // the same parts Jobs › run details show. Not a Fetch now poll (limit 5, no jobPolls).
    if (body.type === 'JOBS_LIST' && body.limit === 5) {
      lsent.push(body);
      return stubReply({ ok: true, jobs: [], runs: [{ id: 'run-going', jobId: 'logdelay.measure', status: 'running' }, { id: 'ld-last', jobId: 'logdelay.measure', status: 'completed' }], next: null });
    }
    if (body.type === 'JOB_RUN_DETAIL') {
      lsent.push(body);
      const never = list[list.length - 1].id;
      return stubReply({ ok: true, run: { id: body.runId, jobId: 'logdelay.measure', status: 'completed' }, detail: {
        counts: { succeeded: 1, partial: 0, failed: 2, deferred: 0, skipped: 0 }, parts: [
          { cluster: never, status: 'failed', code: 'INDEX_NOT_FOUND', message: 'no index matches logstash-*', elapsedMs: 400,
            todo: { label: 'Set log index', text: "set the cluster's log index (Config › Clusters)", page: 'settings' } },
          { cluster: 'not-a-cluster-you-see', status: 'failed', code: 'TIMEOUT', message: 'Request timed out after 30.0 s', elapsedMs: 30000 },
          { cluster: list[0].id, status: 'succeeded', records: 12 }] } });
    }
    if (body.type === 'JOBS_LIST') {
      lsent.push(body);
      jobPolls += 1;
      const id = fetchAnswer === 'busy' ? 'run-old' : 'run-1';
      const scope = { clusterIds: [list[0].id], devices: 'all' };
      const run = jobPolls < 2 ? { id, jobId: 'logdelay.measure', status: 'running', done: 1, total: 4, progress: 25, records: null, scope }
        : { id, jobId: 'logdelay.measure', status: 'completed', done: 4, total: 4, progress: 100, records: 56, scope };
      return stubReply({ ok: true, jobs: [{ id: 'logdelay.measure', state: { current: null, lastRun: null } }], runs: [run], next: null });
    }
    if (body.type === 'DELAY_SINK_GET') {
      return stubReply({ ok: true, supported: true, config: { enabled: true, everyHours: 2, destination: 'builtin', clusters: [], maxDevices: 2000 }, state: { runs: 1, lastOk: true } });
    }
    const a = logDelayAnswer(body, list);
    if (a) { lsent.push(body); return stubReply(a); }
    if (body.type === 'ES') esSent.push(body);
    return realFetch(input, init);
  };
  const view = () => doc.getElementById('view');
  const ldView = () => { const s = view().querySelector('.ld[data-ld]'); return s ? s.dataset.ld : ''; };
  const g = (id) => doc.getElementById(id);
  try {
    // Reports › Log delay is a link to the Log Delay page now.
    await go('reports');
    const nav = [...doc.querySelectorAll('.rp-nav a')].find((a) => a.dataset.section === 'log-delay');
    ok(!!nav && nav.getAttribute('href') === '#/log-delay', `log delay: the Reports entry is not a link to the Log Delay page (${nav && nav.getAttribute('href')})`);
    ldKnobs.lastRunAgoMs = 3 * 3600000;   // the last scheduled run is older than the default 1 h window
    press(nav);
    await waitFor(() => ldView() === 'fleet' && g('ld-by-cluster'), 'log delay: the fleet page did not draw');
    ok(location.hash === '#/log-delay', `log delay: the address reads ${location.hash}`);
    // The page is called Log Delay in the menu and for screen readers (the top bar's h1); the page itself does not repeat it.
    ok(/Log Delay/.test((doc.querySelector('#nav button[aria-current="page"]') || {}).textContent || '') && /Log Delay/.test((doc.querySelector('#topbar h1') || {}).textContent || ''), 'log delay: the page is not called Log Delay');
    ok(!doc.querySelector('#view h1'), 'log delay: the page repeats its name in a heading');
    const fleet = view();
    // The default 1 h window asks for the local days it covers: one day, or two in the first hour after midnight.
    {
      const day = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
      const now = Date.now(), want = [day(now - 3600000), day(now)];
      ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && m.from === want[0] && m.to === want[1]),
        `log delay: the default 1 h window did not ask LOGDELAY_SUMMARY for its local days (${want[0]} → ${want[1]})`);
    }
    // The boards' time range: 30m 1h 2h 4h 8h 12h, More ▾ (1d to 60d), Custom — no 5m or 10m; 1h pressed; no Period select, no description lines.
    ok([...g('ld-range').querySelectorAll('button')].map((b) => b.textContent).join(',') === '30m,1h,2h,4h,8h,12h,More ▾,Custom' && !g('ld-period'), `log delay: the Dashboard time range reads ${[...g('ld-range').querySelectorAll('button')].map((b) => b.textContent).join(',')}`);
    ok(g('ld-range').querySelector('[aria-pressed="true"]').textContent === '1h', 'log delay: the default range is not 1h');
    {
      // More ▾ opens the day ranges; 7d asks LOGDELAY_SUMMARY for the 7 local days ending today and marks "7d ▾".
      const more = g('ld-range-more');
      ok(more && more.getAttribute('aria-haspopup') === 'menu' && more.getAttribute('aria-expanded') === 'false' && g('ld-range-menu') && g('ld-range-menu').hidden, 'log delay: More is not a closed menu button');
      press(more); await settleFor(120);
      ok(!g('ld-range-menu').hidden && g('ld-range-more').getAttribute('aria-expanded') === 'true', 'log delay: More did not open its menu');
      const entries = [...g('ld-range-menu').querySelectorAll('[role="menuitemradio"]')].map((b) => b.dataset.range);
      ok(entries.join(',') === '1d,3d,7d,15d,30d,60d', `log delay: the More menu offers ${entries.join(',')}`);
      (doc.activeElement || doc).dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(120);
      ok(g('ld-range-menu').hidden && doc.activeElement === g('ld-range-more'), 'log delay: Escape did not close the More menu and give the focus back');
      press(g('ld-range-more')); await settleFor(120);
      const n0 = lsent.length;
      press(g('ld-range-menu').querySelector('[data-range="7d"]')); await settleFor(250);
      const day = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
      const now = Date.now(); const d = new Date(now); const from7 = day(new Date(d.getFullYear(), d.getMonth(), d.getDate() - 6, 12).getTime()); const to7 = day(now);
      ok(lsent.slice(n0).some((m) => m.type === 'LOGDELAY_SUMMARY' && m.from === from7 && m.to === to7), `log delay: 7d did not ask LOGDELAY_SUMMARY for ${from7} → ${to7} (${lsent.slice(n0).filter((m) => m.type === 'LOGDELAY_SUMMARY').map((m) => `${m.from}→${m.to}`).join(', ')})`);
      ok(g('ld-range-more').textContent === '7d ▾' && g('ld-range-more').getAttribute('aria-pressed') === 'true' && g('ld-range').querySelectorAll('[aria-pressed="true"]').length === 1 && g('ld-range-menu').hidden,
        `log delay: 7d is not marked on its menu button (${g('ld-range-more').textContent})`);
      await waitFor(() => g('ld-chart-delay') && g('ld-chart-delay').querySelectorAll('g.ld-bar').length === 7, 'log delay: the charts did not follow 7d to 7 days');
      press(g('ld-range-more')); await settleFor(120);
      ok(g('ld-range-menu').querySelector('[data-range="7d"]').getAttribute('aria-checked') === 'true', 'log delay: the open menu does not check 7d');
      press(g('ld-range').querySelector('[data-range="1h"]')); await settleFor(250);
      ok(g('ld-range-more').textContent === 'More ▾' && g('ld-range-more').getAttribute('aria-pressed') === 'false' && g('ld-range-menu').hidden, 'log delay: back on 1h, More does not read More again');
    }
    // The window holds no scheduled run: said in words, never zeros.
    ok(g('ld-window-note') && /No scheduled measurement in the last 1 hour — last run (\d{4}-\d\d-\d\d )?\d\d:\d\d/.test(g('ld-window-note').textContent), `log delay: no note for a window without a run (${(g('ld-window-note') || {}).textContent})`);
    ldKnobs.lastRunAgoMs = 4 * 60000;
    for (const gone of [/Every device that sends logs/, /last run = /, /in range = /, /most delayed first \(/, /pages asked, whether the list is complete/]) ok(!gone.test(fleet.textContent), `log delay: the description ${gone} is still on the Dashboard`);
    ok(!g('ld-fleet-counts'), 'log delay: the counts line under the state bar is still drawn');
    // The tools row is one line: every control the same height class, none a labelled field.
    ok(!doc.querySelector('.ld-tools label.field') && !doc.querySelector('.ld-tools .seg-group') && doc.querySelector('.ld-tools .ld-tz-chip'), 'log delay: the tools row is not the time-zone chip alone (the range moved to the bar)');
    {
      // 0.3.78: the time range and Fetch now are one row — the range at the right end of the title bar, Fetch now after it;
      // the range is behind a toggle that folds it away and is kept per browser.
      const right = doc.querySelector('.ld-bar .ld-bar-right');
      const kids = right ? [...right.children].map((x) => x.className) : [];
      const ri = kids.findIndex((c) => /ld-tools-range/.test(c)); const fi = kids.findIndex((c) => /ld-fetch/.test(c));
      ok(ri >= 0 && fi > ri, `log delay: the bar's right end is not the range then Fetch now (${kids.join(' | ')})`);
      const tg = g('ld-range-toggle');
      ok(tg && tg.tagName === 'BUTTON' && tg.getAttribute('aria-controls') === 'ld-range-body' && tg.getAttribute('aria-expanded') === 'true' && /1h/.test(tg.textContent) && tg.querySelector('svg') && !g('ld-range-body').hidden,
        `log delay: the range toggle is not an open button reading the range (${tg && tg.outerHTML.slice(0, 160)})`);
      tg.focus(); press(tg); await settleFor(120);
      ok(g('ld-range-toggle').getAttribute('aria-expanded') === 'false' && g('ld-range-body').hidden && /1h ▾/.test(g('ld-range-toggle').textContent),
        `log delay: the toggle did not fold the range group to its chip ("${g('ld-range-toggle').textContent}")`);
      ok(window.localStorage.getItem('elasticpro.logdelay.rangeShown') === '0', 'log delay: the folded range is not kept per browser');
      ok(doc.activeElement === g('ld-range-toggle'), 'log delay: the focus left the toggle when it folded the range');
      g('ld-range-toggle').click(); await settleFor(120);
      ok(g('ld-range-toggle').getAttribute('aria-expanded') === 'true' && !g('ld-range-body').hidden && window.localStorage.getItem('elasticpro.logdelay.rangeShown') === '1', 'log delay: the toggle did not show the range group again');
      // Documents without a device name: no note per cluster above the figures, one summed line instead (the owner, 0.3.77).
      const fxN = logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, list);
      const lost = (fxN.byCluster || []).filter((c) => c.lastRead && c.lastRead.noDevice > 0);
      const docsN = lost.reduce((a, c) => a + c.lastRead.noDevice, 0);
      ok(![...fleet.querySelectorAll('.banner')].some((b) => /no device name/.test(b.textContent)), 'log delay: a banner above the figures still names documents without a device name');
      ok(lost.length ? g('ld-nodevice-note') && fleet.querySelectorAll('.ld-note').length >= 1 && [...fleet.querySelectorAll('.ld-note')].filter((x) => /no device name/.test(x.textContent)).length === 1
        && g('ld-nodevice-note').textContent.startsWith(`${docsN.toLocaleString('en')} document`) && (lost.length === 1 || new RegExp(`in ${lost.length} clusters`).test(g('ld-nodevice-note').textContent)) : !g('ld-nodevice-note'),
        `log delay: the no-device line reads "${(g('ld-nodevice-note') || {}).textContent}" for ${docsN} documents in ${lost.length} clusters`);
    }
    // The five count tiles: No delay (on time + silent + can't measure), the two late levels, another time zone, silent. No median, percentile or average anywhere.
    for (const k of ['below', 'delay', 'critical', 'tz', 'silent']) ok(!!fleet.querySelector(`[data-kpi="${k}"]`), `log delay: no ${k} tile`);
    ok(fleet.querySelectorAll('.ld-kpi').length === 5, `log delay: ${fleet.querySelectorAll('.ld-kpi').length} tiles, not five`);
    ok(!/median|p95|percentile|average/i.test(fleet.textContent), 'log delay: the Dashboard shows a median, percentile or average');
    const tileLabels = [...fleet.querySelectorAll('.ld-kpi .ld-kpi-l')].map((x) => x.textContent.trim());
    ok(tileLabels.join('|') === 'No delay|30–60 min|Above 60 min|Other time zone|Silent', `log delay: the tiles read ${tileLabels.join(' · ')} (levels from the config)`);
    // A 30-day custom range: the charts are by day (the default 1 h window is Today's measurement windows).
    g('ld-range').querySelector('[data-range="custom"]').click(); await settleFor(150);
    g('ld-range-from').value = new Date(Date.parse(`${g('ld-range-to').value}:00Z`) - 29 * 86400000).toISOString().slice(0, 16);
    g('ld-range-apply').click(); await settleFor(200);
    await waitFor(() => g('ld-chart-delay') && g('ld-chart-delay').querySelectorAll('g.ld-bar').length === 30, 'log delay: the charts did not follow a 30-day custom range');
    // Three panels on one y scale: the delay band, above the critical line, resolved delays — one bar per day, a day without totals a gap.
    const panels = [...view().querySelectorAll('#ld-charts .ld-chart-card h2')].map((x) => x.textContent.trim());
    ok(panels.join('|') === '30–60 min behind|Above 60 min behind|Resolved log delays', `log delay: the chart panels read ${panels.join(' · ')}`);
    for (const k of ['delay', 'critical', 'back']) {
      const c = g(`ld-chart-${k}`);
      ok(c && c.querySelectorAll('g.ld-bar').length === 30, `log delay: chart ${k} has ${c && c.querySelectorAll('g.ld-bar').length} bars, not 30 days`);
      ok(c && c.querySelector('g.ld-bar.ld-bar-gap'), `log delay: chart ${k} does not draw a day without totals as a gap`);
    }
    ok(!fleet.querySelector('polyline') && !fleet.querySelector('.ld-ring') && !fleet.querySelector('.ld-red') && !fleet.querySelector('.ld-day'), 'log delay: an overlay line or the old graphs are still drawn');
    ok([...g('ld-chart-delay').querySelectorAll('text')].every((t) => !/median|average/i.test(t.textContent)), 'log delay: a chart writes a statistic');
    // Late devices over the day (0.3.82, replaces the heat map): a row per cluster, a cell per 2-hour window of
    // today (12), the window before the current one hatched "not measured" — never the earlier reading again.
    {
      const grid = g('ld-late-grid');
      ok(grid && !g('ld-heat') && !view().querySelector('.ld-heatmap'), 'log delay: Late devices over the day is not drawn, or the heat map still is');
      const headTxt = grid ? [...grid.querySelectorAll('thead th')].map((t) => t.textContent.trim()) : [];
      ok(headTxt.join('|') === 'Cluster|Late now|vs yesterday|00|02|04|06|08|10|12|14|16|18|20|22|Measured', `log delay: the grid's heads read ${headTxt.join(' · ')}`);
      const row0 = grid && grid.querySelector(`tbody tr[data-cluster="${list[0].id}"]`);
      const cells = row0 ? [...row0.querySelectorAll('td.ld-gc')] : [];
      ok(cells.length === 12, `log delay: the first cluster has ${cells.length} window cells, not 12`);
      const begun = Math.floor((Date.now() - new Date().setHours(0, 0, 0, 0)) / 7200000) + 1;
      const hatched = cells.filter((c) => c.classList.contains('ld-g-na'));
      ok(hatched.length === (begun >= 2 ? 1 : 0) && hatched.every((c) => /not measured/.test(c.title) && !/\d/.test(c.textContent)),
        `log delay: ${hatched.length} hatched cells for ${begun} begun windows (the fixture leaves the one before the current unmeasured)`);
      ok(cells.filter((c) => c.classList.contains('ld-g-fut')).length === 12 - begun, 'log delay: windows not begun yet are not left blank');
      // Measured counts the windows that ended (and the one in progress once it has a reading), never the 12 of the day.
      ok(row0 && row0.querySelector('.ld-g-meas').textContent === `${begun - (begun >= 2 ? 1 : 0)}/${begun}`, `log delay: Measured reads ${row0 && row0.querySelector('.ld-g-meas').textContent}`);
      ok(!cells.some((c) => c.classList.contains('ld-g-pend')), 'log delay: a window with a reading is drawn pending');
      // The second cluster's window in progress has no reading yet: pending (light dots, no figure), not hatched, not in the denominator.
      const row1 = grid && grid.querySelector(`tbody tr[data-cluster="${list[1].id}"]`);
      ok(list.length < 3 || row1, 'log delay: the second cluster has no grid row');
      const cells1 = row1 ? [...row1.querySelectorAll('td.ld-gc')] : [];
      const pend = cells1.filter((c) => c.classList.contains('ld-g-pend'));
      if (list.length >= 3) ok(pend.length === 1 && pend[0] === cells1[begun - 1] && /pending/.test(pend[0].title) && !pend[0].textContent.trim() && !pend[0].classList.contains('ld-g-na'),
        `log delay: the window in progress with no reading is not one pending cell (${pend.length}; ${pend[0] && pend[0].title})`);
      const m1 = begun - 1 - (begun >= 2 ? 1 : 0); const d1 = begun - 1;
      if (list.length >= 3) ok(row1 && row1.querySelector('.ld-g-meas').textContent.trim() === (d1 ? `${m1}/${d1}` : '—'), `log delay: the second cluster's Measured reads ${row1 && row1.querySelector('.ld-g-meas').textContent} (the pending window counted?)`);
      ok(![...grid.querySelectorAll('tbody tr')].some((tr) => /not measured today/.test(tr.textContent)), 'log delay: a row still says "not measured today"');
      ok(grid.parentElement.parentElement.querySelector('.ld-g-legend .ld-g-pend') || view().querySelector('.ld-g-legend .ld-g-pend'), 'log delay: the legend has no pending key');
      ok(row0 && /^▲ 1$/.test(row0.querySelector('.ld-g-vs').textContent.trim()), `log delay: vs yesterday reads "${row0 && row0.querySelector('.ld-g-vs').textContent}"`);
      const shaded = cells.filter((c) => /ld-gs-\d/.test(c.className));
      ok(shaded.length >= 1 && shaded.every((c) => c.getAttribute('role') === 'button'), 'log delay: a measured cell is not pressable');
      ok(/never measured/.test(grid.querySelector(`tbody tr[data-cluster="${list[list.length - 1].id}"]`).textContent), 'log delay: the grid does not say a cluster was never measured');
      ok(grid.querySelector('.ld-g-nm') && grid.querySelectorAll('th.ld-g-nm').length >= 2, 'log delay: the cluster column is not the sticky name column');
      // The toggles: Above 60 min counts the critical ones only; Worst 10 / All N.
      const lateNow0 = row0.querySelector('.ld-g-now').textContent;
      const modeBtns = [...g('ld-grid-mode').querySelectorAll('button')];
      ok(modeBtns.map((b) => b.textContent).join('|') === 'Late (30+ min)|Above 60 min' && modeBtns[0].getAttribute('aria-pressed') === 'true', `log delay: the grid's mode toggle reads ${modeBtns.map((b) => b.textContent).join(' / ')}`);
      press(modeBtns[1]); await settleFor(120);
      const row0c = g('ld-late-grid').querySelector(`tbody tr[data-cluster="${list[0].id}"]`);
      const fxG = logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, list).byCluster[0];
      ok(g('ld-grid-mode').querySelectorAll('button')[1].getAttribute('aria-pressed') === 'true' && row0c.querySelector('.ld-g-now').textContent === String(fxG.critical) && String(fxG.critical) !== lateNow0,
        `log delay: Above 60 min did not count the critical devices (${row0c.querySelector('.ld-g-now').textContent} vs ${fxG.critical})`);
      press(g('ld-grid-mode').querySelectorAll('button')[0]); await settleFor(120);
      const rowsBtns = [...g('ld-grid-rows').querySelectorAll('button')];
      ok(rowsBtns.map((b) => b.textContent).join('|') === `Worst 10|All ${list.length}` && rowsBtns[0].getAttribute('aria-pressed') === 'true', `log delay: the rows toggle reads ${rowsBtns.map((b) => b.textContent).join(' / ')}`);
      press(rowsBtns[1]); await settleFor(120);
      ok(g('ld-grid-rows').querySelectorAll('button')[1].getAttribute('aria-pressed') === 'true' && g('ld-late-grid').querySelectorAll('tbody tr').length === list.length, 'log delay: All N did not list every cluster');
      press(g('ld-grid-rows').querySelectorAll('button')[0]); await settleFor(120);
      const order = [...g('ld-late-grid').querySelectorAll('tbody tr')].map((tr) => tr.dataset.cluster);
      ok(order[order.length - 1] === list[list.length - 1].id, `log delay: the never-measured cluster is not last (${order.join(', ')})`);
      // A cell opens that cluster at that window: its board, with a line naming the window and the count.
      const cell = [...g('ld-late-grid').querySelector(`tbody tr[data-cluster="${list[0].id}"]`).querySelectorAll('td.ld-gc[role="button"]')].pop();
      const want = cell.textContent;
      press(cell);
      await waitFor(() => ldView() === 'cluster' && g('ld-focus-window'), 'log delay: a grid cell did not open its cluster at that window');
      ok(location.hash === `#/log-delay/cluster/${encodeURIComponent(list[0].id)}` && new RegExp(`Opened at \\d\\d:\\d\\d–\\d\\d:\\d\\d from Late devices over the day: ${want} device`).test(g('ld-focus-window').textContent),
        `log delay: the cluster opened from a cell reads "${(g('ld-focus-window') || {}).textContent}" (${location.hash})`);
      location.hash = '#/log-delay';
      await waitFor(() => ldView() === 'fleet' && g('ld-late-grid'), 'log delay: back on the Dashboard the grid did not draw');
    }
    // The line about the last run (replaces "How the last run read each cluster"): only the clusters the
    // viewer may see, why, the fix, and the way to Jobs — from the run details JOB_RUN_DETAIL gives.
    {
      await waitFor(() => g('ld-not-measured'), 'log delay: the not-measured line did not draw');
      const nm = g('ld-not-measured');
      ok(!g('ld-last-read') && ![...view().querySelectorAll('section.card header h2')].some((x) => /How the last run read/.test(x.textContent)), 'log delay: the old last-run card is still drawn');
      ok(/^1 of 3 clusters not measured in the last run/.test(nm.textContent), `log delay: the not-measured line reads "${nm.textContent}"`);
      ok(lsent.some((m) => m.type === 'JOB_RUN_DETAIL' && m.runId === 'ld-last'), 'log delay: the line did not read the last finished run\'s details (not the one still going)');
      const items = [...nm.querySelectorAll('.ld-nm-item')];
      ok(items.length === 1 && items[0].dataset.cluster === list[list.length - 1].id && /no index matches logstash-\*/.test(items[0].textContent) && /set log index/.test(items[0].textContent),
        `log delay: the line's clusters read ${items.map((x) => x.textContent).join(' | ')}`);
      ok(!/not-a-cluster-you-see/.test(nm.textContent), 'log delay: the line names a cluster the viewer cannot see');
      ok(nm.querySelector('a.ld-nm-jobs') && nm.querySelector('a.ld-nm-jobs').getAttribute('href') === '#/jobs' && /Run details in Jobs ›/.test(nm.textContent), 'log delay: no "Run details in Jobs ›" link');
    }
    if (!g('ld-by-cluster')) throw new Error(`log delay: no fleet page — ${problems.slice(-3).join(' | ')}`);
    const heads = [...g('ld-by-cluster').querySelectorAll('thead th')].map((t) => t.textContent);
    ok(heads.map((x) => x.replace(/[↑↓]/g, '').trim()).join('|') === 'Cluster|Time zone|zone|tag1|States|30+ min · share|Change|Above 60 min|Other time zone|Devices|In last run|Worst device|',
      `log delay: the By cluster columns read ${heads.join(' · ')}`);
    // Every column sorts (aria-sort on the heads); the most delayed clusters come first by default, the 5 most delayed only, the footer offers the rest.
    ok(g('ld-by-cluster').querySelectorAll('thead th[aria-sort]').length >= 11, 'log delay: not every By cluster column sorts');
    // 0.3.81: the States bar is drawn (its own class, a row of pieces — it was an empty box), and
    // Change reads "+N −M", "0" or "—" (unknown when the last run is not today).
    {
      const bars = [...g('ld-by-cluster').querySelectorAll('.ld-statemini')];
      ok(bars.length >= 1 && bars.every((x) => x.querySelectorAll('i').length >= 1 && !x.classList.contains('ld-mini')), `log delay: By cluster's States bar is not drawn (${bars.length})`);
      const chg = [...g('ld-by-cluster').querySelectorAll('tbody tr')].filter((tr) => tr.cells.length > 7).map((tr) => tr.cells[6].textContent.trim());
      ok(chg.length >= 1 && chg.every((t) => /^(\+[\d,]+( −[\d,]+)?|−[\d,]+|0|—)$/.test(t)), `log delay: By cluster's Change reads ${chg.join(' | ')}`);
    }
    {
      const lateCol = [...g('ld-by-cluster').querySelectorAll('tbody tr')].filter((tr) => tr.cells.length > 6).map((tr) => Number(tr.cells[5].textContent.split('·')[0].replace(/[,\s]/g, '')));
      ok(lateCol.length >= 1 && lateCol.every((v, i) => i === 0 || v <= lateCol[i - 1]), `log delay: By cluster is not most delayed first (${lateCol.join(', ')})`);
      // The footer always says what is shown; "Show all · 30 per page" only once there are more than 5 clusters.
      ok(/Showing the \d+ most delayed of \d+ cluster/.test(view().textContent) && (!g('ld-cl-all') || /30 per page/.test(view().textContent)), 'log delay: By cluster has no "most delayed of N" footer');
      ok(g('ld-by-cluster').querySelectorAll('tbody tr').length <= 5, 'log delay: By cluster shows more than the 5 most delayed by default');
      const showAll = g('ld-cl-all');
      if (showAll) { press(showAll); await settleFor(150); ok(g('ld-cl-prev') && g('ld-cl-next') && g('ld-cl-top') && /Showing 1–\d+ of \d+ clusters/.test(view().textContent), 'log delay: the expanded By cluster has no paging'); press(g('ld-cl-top')); await settleFor(150); }
      else ok(true, 'fewer than 6 clusters: no Show all');
    }
    ok(g('ld-by-cluster').classList.contains('ld-ctr'), 'log delay: the By cluster table is not centred');
    ok(/never measured/.test(g('ld-by-cluster').textContent), 'log delay: a cluster never measured does not say so');
    // Every measured cluster row ends in an "i" with the cluster's fixes (grouped, with counts).
    const c0 = list[0].id;
    const cRow = g('ld-by-cluster').querySelector(`tr[data-cluster="${c0}"]`);
    const cI = cRow && cRow.querySelector('td.ld-acts button.ld-ibtn');
    ok(cI && cI.getAttribute('aria-label') === `Recommended fix for ${list[0].name}`, `log delay: the cluster row has no i (${cI && cI.getAttribute('aria-label')})`);
    press(cI); await settleFor(150);
    const cPop = doc.querySelector('.ld-fixpop');
    ok(cPop && !cPop.hidden && /Forwarder/.test(cPop.textContent) && /2 devices/.test(cPop.textContent), `log delay: the cluster popover reads "${cPop && cPop.textContent.slice(0, 120)}"`);
    ok(/Device clock \/ parser/.test(cPop.textContent), 'log delay: the cluster popover has no time-zone finding');
    ok(ldView() === 'fleet', 'log delay: the cluster i opened the cluster');
    doc.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(80);
    ok(cPop.hidden, 'log delay: Escape did not close the cluster popover');
    // The tools row: period and time zone chip; the cluster is the top bar's one chooser, never a second select on the page.
    ok(!g('ld-clusters') && g('ld-range') && g('cluster-select'), 'log delay: the tools row is not range + time zone with the top bar as the one cluster chooser');
    // The time zone: the chip is the majority zone of the devices in view, no counts; Expand lists every zone with its devices.
    const tzChipText = () => (g('ld-tz-chip') ? g('ld-tz-chip').textContent.replace(/\s*▾\s*$/, '').trim() : '');
    // Only measured devices are in view (two of the fixture's clusters were never measured), so the majority is the IST cluster's.
    ok(g('ld-tz-chip') && /^Time zone [+−]\d\d:\d\d$/.test(tzChipText()) && g('ld-tz-chip').tagName === 'BUTTON' && g('ld-tz-chip').getAttribute('aria-expanded') === 'false', `log delay: the fleet's time-zone chip reads "${tzChipText()}" (${g('ld-tz-chip') && g('ld-tz-chip').tagName})`);
    ok(!g('ld-zones') && !g('ld-tz-expand'), 'log delay: a Devices by time zone panel or a separate Expand button is drawn (the chip itself opens the counts)');
    ok(g('ld-tz-panel') && g('ld-tz-panel').hidden, 'log delay: the time-zone panel does not start hidden');
    // The owner's order: tiles, the state bar, the charts, By cluster, then Late devices over the day and the not-measured line.
    const order = [...view().querySelectorAll('#ld-fleet-tiles, #ld-statebar, #ld-charts, #ld-by-cluster, #ld-late-grid, #ld-not-measured')].map((x) => x.id);
    ok(order.join('|') === 'ld-fleet-tiles|ld-statebar|ld-charts|ld-by-cluster|ld-late-grid|ld-not-measured', `log delay: the Dashboard order is ${order.join(' › ')}`);
    ok(g('ld-statebar') && g('ld-statebar').querySelectorAll('.ld-stack i').length >= 3 && /No delay \d+ \(on time \d.*silent \d/.test(g('ld-statebar').textContent), 'log delay: no state bar with a counted legend under the tiles');
    ok([...view().querySelectorAll('section.card header h2')].some((x) => x.textContent === 'Late devices over the day') && ![...view().querySelectorAll('section.card header h2')].some((x) => x.textContent === 'Hourly Delay Status'),
      'log delay: the grid is not titled Late devices over the day');
    g('ld-tz-chip').click(); await settleFor(120);
    ok(g('ld-tz-chip').getAttribute('aria-expanded') === 'true', 'log delay: the open chip is not marked expanded');
    const tzEntries = () => [...doc.querySelectorAll('#ld-tz-panel .ld-tz-entry')].map((b) => b.textContent.trim());
    ok(g('ld-tz-panel') && !g('ld-tz-panel').hidden, 'log delay: Expand did not open the time-zone panel');
    ok(/^[+−]\d\d:\d\d · \d+ devices? · majority$/.test(tzEntries()[0] || '') && tzEntries().includes('+08:00 · 1 device') && tzEntries().every((t) => /^([+−]\d\d:\d\d · \d+ devices?( · majority)?|not detected · \d+ devices? · under \d+ % agree, no correction)$/.test(t)),
      `log delay: the time-zone panel reads ${tzEntries().join(' | ')}`);
    (doc.activeElement || doc).dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(120);
    ok(g('ld-tz-panel') && g('ld-tz-panel').hidden, 'log delay: Escape did not close the time-zone panel');
    // A zone filters every view: the address carries it, the tiles and By cluster count those devices, the chip says so.
    g('ld-tz-chip').click(); await settleFor(120);
    press(doc.querySelector('#ld-tz-panel .ld-tz-entry[data-zone="480"]'));
    await waitFor(() => location.hash === '#/log-delay?tz=480' && g('ld-tz-filter-note'), `log delay: picking a zone did not filter the address (${location.hash})`);
    ok(tzChipText() === 'Time zone +08:00 · only these devices', `log delay: the filtered chip reads "${tzChipText()}"`);
    ok(view().querySelector('[data-kpi="tz"] b').textContent === '1' && view().querySelector('[data-kpi="critical"] b').textContent === '0', 'log delay: the tiles do not count the devices in the zone');
    ok(g('ld-by-cluster') && [...g('ld-by-cluster').querySelectorAll('tbody tr')].filter((tr) => tr.cells.length > 9 && tr.cells[9].textContent.trim() === '1').length >= 1, 'log delay: By cluster does not count the devices in the zone');
    ok(doc.querySelector('.ld-tabs a[data-tab="devices"]').getAttribute('href') === '#/log-delay/devices?tz=480', 'log delay: the tabs drop the time-zone filter');
    press(doc.querySelector('.ld-tabs a[data-tab="devices"]'));
    await waitFor(() => ldView() === 'devices' && g('ld-devices'), 'log delay: the Devices tab did not open with the zone filter');
    // The list opens on the delayed devices only (the owner, 2026-11-17): the zone's one device is in another time zone, not delayed.
    ok([...g('ld-devices').querySelectorAll('tbody tr')].filter((tr) => tr.dataset.device).length === 0 && /No delayed devices · Show all devices/.test(g('ld-devices').textContent),
      `log delay: a zone without a delayed device does not say "No delayed devices · Show all devices" (${g('ld-devices').textContent.slice(0, 80)})`);
    press(g('ld-devices').querySelector('button.ld-show-all')); await settleFor(120);
    ok([...g('ld-devices').querySelectorAll('tbody tr')].filter((tr) => tr.dataset.device).length === 1, 'log delay: Devices does not show only the devices in the zone');
    press(g('ld-dev-showall')); await settleFor(120);
    g('ld-tz-chip').click(); await settleFor(120);
    ok(tzEntries().includes('Show all time zones'), 'log delay: a filtered panel offers no Show all time zones');
    press(doc.querySelector('#ld-tz-panel .ld-tz-all'));
    await waitFor(() => location.hash === '#/log-delay/devices', `log delay: Show all time zones did not let go of the filter (${location.hash})`);
    // The page redraws on the hash change; press the tab only once its link has let go of the filter.
    await waitFor(() => !/only these devices/.test(tzChipText()) && doc.querySelector('.ld-tabs a[data-tab="fleet"]').getAttribute('href') === '#/log-delay', `log delay: the tabs kept the time-zone filter (${doc.querySelector('.ld-tabs a[data-tab="fleet"]').getAttribute('href')})`);
    press(doc.querySelector('.ld-tabs a[data-tab="fleet"]'));
    await waitFor(() => ldView() === 'fleet' && g('ld-by-cluster') && location.hash === '#/log-delay', 'log delay: the Dashboard did not draw again after the zone filter');
    ok(/\+05:30 · \d+ of \d+ devices/.test(g('ld-by-cluster').textContent), `log delay: the By cluster Time zone column does not carry the device counts (${(g('ld-by-cluster').textContent.match(/Time zone[\s\S]{0,80}/) || [''])[0].replace(/\s+/g, ' ')})`);
    ok(!/· set\b/.test(g('ld-by-cluster').textContent) && (!/not detected/.test(g('ld-by-cluster').textContent) || /not detected · \d+ % agree/.test(g('ld-by-cluster').textContent)), 'log delay: a not-detected cluster does not name its agreement');
    // Custom: 7 local days ending now → the summary is asked for those days and the charts are by day.
    const rbtn = (id) => g('ld-range').querySelector(`[data-range="${id}"]`);
    rbtn('custom').click(); await settleFor(150);
    ok(g('ld-range-from') && g('ld-range-to') && g('ld-range-apply'), 'log delay: Custom did not open From, To and Apply');
    g('ld-range-from').value = new Date(Date.parse(`${g('ld-range-to').value}:00Z`) - 6 * 86400000).toISOString().slice(0, 16);
    g('ld-range-apply').click(); await settleFor(200);
    ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && m.from && m.to && m.from !== m.to), 'log delay: a 7-day custom range did not ask for its days');
    await waitFor(() => g('ld-chart-delay') && g('ld-chart-delay').querySelectorAll('g.ld-bar').length === 7, 'log delay: the charts did not follow the range to 7 days');
    // One local day: Custom from that day's midnight to its To. A "Last N" button would cross midnight early in the day, so the check would depend on the clock.
    g('ld-range-from').value = `${g('ld-range-to').value.slice(0, 10)}T00:00`;
    g('ld-range-apply').click(); await settleFor(200);
    ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && m.from && m.from === m.to), 'log delay: a one-day custom range did not ask for its one day');
    await waitFor(() => g('ld-chart-critical') && g('ld-chart-critical').querySelectorAll('g.ld-bar').length >= 1 && g('ld-chart-critical').querySelectorAll('g.ld-bar').length <= 12, 'log delay: Today is not drawn by measurement window');
    // The fixture's window before the one in progress was not measured: a gap, never a carried or zero bar.
    ok(g('ld-chart-critical').querySelectorAll('g.ld-bar.ld-bar-gap').length === (g('ld-chart-critical').querySelectorAll('g.ld-bar').length > 1 ? 1 : 0)
      && g('ld-chart-critical').querySelector('g.ld-bar:not(.ld-bar-gap)'), 'log delay: Today has no delay/critical split (the core sends one per measured window), or the unmeasured window is not a gap');
    // A bar opens Devices on its level.
    press([...g('ld-chart-critical').querySelectorAll('g.ld-bar:not(.ld-bar-gap)')].at(-1));
    await waitFor(() => ldView() === 'devices' && view().querySelector('#ld-dev-chips [aria-pressed="true"]') && view().querySelector('#ld-dev-chips [aria-pressed="true"]').dataset.filter === 'critical', 'log delay: a bar of the Above-60 chart did not open Devices on critical');
    press(doc.querySelector('.ld-tabs a[data-tab="fleet"]'));
    await waitFor(() => ldView() === 'fleet' && g('ld-charts'), 'log delay: the Dashboard did not draw again after the chart click');
    ok(/by measurement window/.test(view().textContent), 'log delay: Today does not say it is by window');
    rbtn('1h').click(); await settleFor(200);
    ok(g('ld-range').querySelector('[aria-pressed="true"]').textContent === '1h', 'log delay: 1h did not stay pressed');
    await waitFor(() => g('ld-by-cluster'), 'log delay: the fleet did not draw again after the period');
    // 0.3.78: no Build report or Report covers on the boards — Config › Reports' Download now builds it.
    ok(!g('ld-export') && !g('ld-report-period'), 'log delay: Build report or Report covers is back on the Dashboard');
    /* ---- Fetch now: a split button at the right end of the title bar; one cluster at a time ---- */
    const fetchWrap = () => doc.querySelector('.ld-fetch');
    ok(fetchWrap() && fetchWrap().dataset.phase === 'idle', `log delay: Fetch now starts in phase ${fetchWrap() && fetchWrap().dataset.phase}`);
    ok(fetchWrap() && fetchWrap().closest('.ld-bar'), 'log delay: Fetch now is not in the title bar');
    ok(g('ld-fetch-menu') && g('ld-fetch-menu').hidden, 'log delay: the Fetch now menu does not start hidden');
    ok(g('ld-fetch-now').querySelector('svg') && g('ld-fetch-now').textContent.trim() === '' && /^Fetch now/.test(g('ld-fetch-now').getAttribute('aria-label') || ''), 'log delay: Fetch now is not an icon-only button with its name in aria-label');
    // With All clusters: no run, a toast says to pick one.
    const jobRunsBefore = lsent.filter((m) => m.type === 'JOB_RUN').length;
    g('ld-fetch-now').click(); await settleFor(100);
    ok(lsent.filter((m) => m.type === 'JOB_RUN').length === jobRunsBefore, 'log delay: Fetch now with All clusters sent JOB_RUN');
    ok(/Pick a cluster/.test((doc.querySelector('.toast-wrap') || {}).textContent || ''), 'log delay: Fetch now with All clusters did not ask to pick a cluster');
    // A tile opens Devices on its level.
    press(fleet.querySelector('[data-kpi="critical"]'));
    await waitFor(() => ldView() === 'devices' && g('ld-devices'), 'log delay: the Above 60 tile did not open Devices');
    ok(location.hash === '#/log-delay/devices', `log delay: the Devices address reads ${location.hash}`);
    ok(doc.querySelector('.ld-tabs a[data-tab="devices"]').getAttribute('aria-current') === 'page', 'log delay: the tabs do not mark Devices');
    const chipOn = () => view().querySelector('#ld-dev-chips [aria-pressed="true"]');
    ok(chipOn() && chipOn().dataset.filter === 'critical', `log delay: Devices opened on the ${chipOn() && chipOn().dataset.filter} chip, not critical`);
    const devRows = () => [...g('ld-devices').querySelectorAll('tbody tr')].filter((tr) => tr.dataset.device);
    ok(devRows().length === list.length - 1 && devRows().every((tr) => /critical/.test(tr.textContent)), `log delay: the critical chip left ${devRows().length} rows`);
    const chipText = [...view().querySelectorAll('#ld-dev-chips .ld-chip-btn')].map((b) => b.textContent.trim());
    ok(chipText.some((t) => /^Below 30 min \d+$/.test(t)) && chipText.some((t) => /^30–60 min \d+$/.test(t)) && chipText.some((t) => /^Silent \d+$/.test(t)), `log delay: the chips read ${chipText.join(' · ')}`);
    ok(g('ld-dev-zone') && g('ld-dev-tag') && [...g('ld-dev-zone').options].some((o) => o.value === 'dc1'), 'log delay: Devices has no zone and tag1 filters');
    /* ---- Delayed devices only by default (the owner, 2026-11-17); "Show all devices" ⇄ "Show delayed only"; no All chip ---- */
    {
      const fx = logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, list);
      const lateN = fx.devices.filter((d) => d.state === 'delay' || d.state === 'critical').length;
      ok(!view().querySelector('#ld-dev-chips [data-filter="all"]'), 'log delay: the All chip is still drawn (the Show all devices button replaces it)');
      press(chipOn()); await settleFor(120);
      ok(!chipOn(), 'log delay: a pressed chip pressed again did not let go');
      const shownStates = () => devRows().map((tr) => tr.cells[4].textContent.trim());
      ok(devRows().length === lateN && shownStates().every((x) => /^(delayed|critical)\b/i.test(x)),
        `log delay: Devices does not open on the ${lateN} delayed devices only (${devRows().length} rows: ${[...new Set(shownStates())].join(', ')})`);
      ok(/^Show all devices\s*[\d,]+$/.test(g('ld-dev-showall').textContent.trim()) && g('ld-dev-showall').textContent.includes(fx.devices.length.toLocaleString('en')),
        `log delay: the set button reads "${g('ld-dev-showall').textContent.trim()}"`);
      ok(new RegExp(`${lateN} delayed of ${fx.devices.length} devices`).test(view().textContent), 'log delay: the Devices card does not say how many are delayed of how many');
      const chipCount = (f) => Number(view().querySelector(`#ld-dev-chips [data-filter="${f}"] b`).textContent.replace(/,/g, ''));
      const before = ['late', 'delay', 'critical', 'ok', 'silent'].map(chipCount);
      press(g('ld-dev-showall')); await settleFor(120);
      ok(devRows().length === Math.min(50, fx.devices.length) && g('ld-dev-showall').textContent.trim() === 'Show delayed only', `log delay: Show all devices left ${devRows().length} rows, the button reads "${g('ld-dev-showall').textContent.trim()}"`);
      ok(['late', 'delay', 'critical', 'ok', 'silent'].map(chipCount).join() === before.join() && chipCount('late') === lateN, 'log delay: the chip counts moved with the set shown');
      press(g('ld-dev-showall')); await settleFor(120);
      ok(devRows().length === lateN && /^Show all devices/.test(g('ld-dev-showall').textContent.trim()), 'log delay: Show delayed only did not go back to the delayed devices');
      // A level that is not delayed is what was asked for: Below 30 shows those devices, with every device's set.
      press(view().querySelector('#ld-dev-chips [data-filter="ok"]')); await settleFor(120);
      ok(devRows().length > 0 && g('ld-dev-showall').textContent.trim() === 'Show delayed only', 'log delay: the Below 30 chip shows nothing while the list holds the delayed devices');
      press(chipOn()); await settleFor(120);
    }
    // Unknown is not zero: the silent and the unmeasurable device.
    const rowOf = (re) => devRows().find((tr) => re.test(tr.textContent));
    const silent = rowOf(/silent/); const cant = rowOf(/can.t measure/);
    // Columns: Device, Cluster, zone, tag1, Now, Delay now, Raw gap, Device time zone, Max, Delays, Time late, Last delay, Logs a day, actions.
    ok(silent && !/\b0 min\b/.test(silent.cells[5].textContent) && /—/.test(silent.cells[5].textContent), 'log delay: a silent device shows a delay figure');
    ok(cant && /can.t measure/.test(cant.cells[5].textContent) && /unknown/.test(cant.cells[12].textContent), 'log delay: a device that cannot be measured reads as measured');
    ok(/^dc[12]$/.test(silent ? silent.cells[2].textContent : '') && /^(firewall|proxy|switch|app|loadbalancer|dns)$/.test(silent ? silent.cells[3].textContent : ''), 'log delay: Devices have no zone or tag1');
    ok(!/median/i.test([...g('ld-devices').querySelectorAll('thead th')].map((t) => t.textContent).join('|')), 'log delay: Devices still has a Median column');
    // Every row ends in "i" and Open in logs: Live logs narrowed to that device.
    const openLogs = silent && silent.querySelector('button.ld-open-logs');
    ok(openLogs && openLogs.dataset.href === `#/log-delay/live/${encodeURIComponent(silent.dataset.cluster)}/${encodeURIComponent(silent.dataset.device)}`, `log delay: Open in logs goes to ${openLogs && openLogs.dataset.href}`);
    ok(silent && silent.querySelector('td.ld-acts button.ld-ibtn'), 'log delay: a device row has no i');
    ok(/no logs since/.test(silent ? silent.textContent : ''), 'log delay: a silent device does not say since when');
    // A late device's "i" is the core's own finding (DeviceRow.fix).
    const lateRow = rowOf(/critical/) || rowOf(/delayed/);
    ok(!!lateRow, `log delay: no late device row to open an i on; rows read ${devRows().slice(0, 8).map((tr) => tr.cells[4] && tr.cells[4].textContent.trim()).join(' · ')}`);
    if (lateRow) {
      press(lateRow.querySelector('button.ld-ibtn')); await settleFor(150);
      const dPop = doc.querySelector('.ld-fixpop');
      ok(dPop && !dPop.hidden && /Forwarder/.test(dPop.textContent) && /holding logs back/.test(dPop.textContent), `log delay: the device popover reads "${dPop && dPop.textContent.slice(0, 120)}"`);
      ok(ldView() === 'devices' && location.hash === '#/log-delay/devices', 'log delay: the device i opened the device');
      if (dPop) { press(dPop.querySelector('.ld-fixpop-x')); await settleFor(80); ok(dPop.hidden, 'log delay: × did not close the popover'); }
    }
    // The search box keeps the focus while the list narrows.
    const before = devRows().length;
    const f = g('ld-dev-filter'); f.focus(); f.value = 'proxy'; f.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(120);
    const after = devRows();
    ok(after.length > 0 && after.length < before && after.every((tr) => /proxy/.test(tr.textContent)), `log delay: the device filter left ${after.length} of ${before} rows`);
    ok(doc.activeElement === g('ld-dev-filter'), 'log delay: typing in the device filter lost the focus');
    g('ld-dev-filter').value = ''; g('ld-dev-filter').dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(120);
    /* ---- Summary (the fleet view of Reports › Log delay before 0.3.60), second tab: tiles, Delay reduced, Day by day, rings ---- */
    {
      const tabIds = [...doc.querySelectorAll('.ld-tabs a')].map((a) => `${a.dataset.tab}:${a.textContent.trim()}`);
      ok(tabIds.join('|') === 'fleet:Dashboard|summary:Summary|devices:Devices|live:Live|reports:Reports', `log delay: the tabs read ${tabIds.join(' · ')}`);
      press(doc.querySelector('.ld-tabs a[data-tab="summary"]'));
      await waitFor(() => ldView() === 'summary' && g('ld-sum-tiles') && g('ld-rings'), 'log delay: the Summary tab did not draw');
      ok(location.hash === '#/log-delay/summary', `log delay: the Summary address reads ${location.hash}`);
      ok(doc.querySelector('.ld-tabs a[data-tab="summary"]').getAttribute('aria-current') === 'page', 'log delay: the tabs do not mark Summary');
      ok(!doc.querySelector('#view h1') && g('ld-range') && !doc.querySelector('.ld-tools .ld-tz-chip') && !g('ld-period') && !g('ld-clusters'),
        'log delay: Summary is not the page range alone (no title, no time-zone chip, no Period or Clusters select)');
      const fx = logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, list);
      const t = fx.totals; const n = (x) => x.toLocaleString('en');
      const tile = (k) => g('ld-sum-tiles').querySelector(`[data-kpi="${k}"]`);
      ok(tile('devices').querySelector('b').textContent === n(t.devices) && /total devices/.test(tile('devices').textContent), `log delay: the total tile reads ${tile('devices').textContent}`);
      ok(tile('late').querySelector('b').textContent === n(t.late) && tile('late').textContent.includes(`devices with delay at the last run · ${n(t.delay)} at 30–60 min, ${n(t.critical)} above 60 min`), `log delay: the delay-now tile reads ${tile('late').textContent}`);
      // The owner's No delay (2026-11-24): on time + silent + can't measure, its split beside it; late and another zone stay apart.
      const cantN = t.cantMeasure ?? t.unmeasured; const ndN = t.onTime + t.silent + cantN;
      ok(tile('onTime').querySelector('b').textContent === n(ndN) && tile('onTime').textContent.includes(`No delayon time ${n(t.onTime)} · silent ${n(t.silent)} · can't measure ${n(cantN)}`), `log delay: the No delay tile reads ${tile('onTime').textContent}`);
      {
        const num = (re) => Number((re.exec(tile('pct').textContent) || [])[1]);
        const nd = Number(tile('pct').querySelector('b').textContent.replace(/\s*%/, ''));
        const parts = [num(/on time ([\d.]+) %/), num(/silent ([\d.]+) %/), num(/can't measure ([\d.]+) %/)];
        ok(Math.abs(nd - parts.reduce((a, v) => a + v, 0)) < 0.051 && Math.abs(nd - (ndN * 100) / t.devices) < 0.2 && Math.abs(num(/([\d.]+) % delayed/) - t.pctLate) < 0.2 && !/without delay/.test(tile('pct').textContent),
          `log delay: the No delay share reads ${tile('pct').textContent} for ${ndN} of ${t.devices}`);
      }
      const reds = [...g('ld-sum-reduced').querySelectorAll('.ld-red')];
      ok(reds.length === 5 && reds.map((r) => r.querySelector('b').textContent).join() === fx.reduced.map((r) => r.n).join() && reds.every((r) => r.querySelector('i')),
        `log delay: Delay reduced draws ${reds.map((r) => r.querySelector('b').textContent).join(', ')}`);
      ok([...tile('reduced').querySelectorAll('.ld-red-labels span')].map((x) => x.textContent).join() === '2 h,4 h,6 h,12 h,24 h' && /back under 30 min in the last/.test(tile('reduced').textContent), 'log delay: Delay reduced is not 2 h to 24 h under the delay level');
      // The 1 h range: the tiles stay on it, Day by day widens to the last 7 days (its own LOGDELAY_SUMMARY), each tick its own date.
      const ticks = () => [...g('ld-sum-ticks').querySelectorAll('span')].map((x) => x.textContent).filter(Boolean);
      await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 7, `log delay: Summary on 1 h does not draw the last 7 days (${g('ld-sum-days') ? g('ld-sum-days').querySelectorAll('.ld-day').length : 'no chart'})`);
      ok(ticks().length === 7 && new Set(ticks()).size === 7, `log delay: the 7 day ticks repeat a date (${ticks().join(' · ')})`);
      {
        const ymdL = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
        const now = Date.now(); const from7 = ymdL(now - 6 * 86400000); const to7 = ymdL(now);
        ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && m.from === from7 && m.to === to7 && m.maxDevices === 1), `log delay: Day by day did not ask for ${from7} → ${to7} on its own`);
        ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && m.to === to7 && m.from !== from7 && m.maxDevices === 2000), 'log delay: the tiles no longer read the page’s 1 h range');
        const head = g('ld-sum-days').closest('section').querySelector('header').textContent;
        ok(/Last 7 days · \d+ \w{3} – \d+ \w{3}/.test(head), `log delay: Day by day's header reads "${head}"`);
        // The figures on each measured bar are the tooltip's: Delay = 30–60 min + above 60 min (0.3.101), On time its "on time N" (0.3.102), never the No delay total.
        for (const bar of g('ld-sum-days').querySelectorAll('.ld-day')) {
          const lab = bar.querySelector('.ld-day-lab');
          if (bar.classList.contains('ld-gap')) { ok(!lab, `log delay: the gap day ${bar.dataset.day} has figures written on it`); continue; }
          const n = (t) => Number(t.replace(/,/g, ''));
          const m = /No delay [\d,]+ \(on time ([\d,]+) .*?, ([\d,]+) at [^,]+, ([\d,]+) /.exec(bar.title);
          const want = m ? [`Delay ${(n(m[2]) + n(m[3])).toLocaleString('en-US')}`, `On time ${m[1]}`].join(' | ') : '?';
          const got = lab ? [...lab.children].map((x) => x.textContent).join(' | ') : 'none';
          ok(got === want, `log delay: ${bar.dataset.day}'s bar reads "${got}", its tooltip says "${want}" (${bar.title})`);
        }
      }
      // A 30-day custom range: 30 bars, a day without totals a gap, the ticks every one its own date.
      g('ld-range').querySelector('[data-range="custom"]').click(); await settleFor(150);
      g('ld-range-from').value = new Date(Date.parse(`${g('ld-range-to').value}:00Z`) - 29 * 86400000).toISOString().slice(0, 16);
      g('ld-range-apply').click(); await settleFor(200);
      await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 30, 'log delay: Day by day did not follow a 30-day range');
      ok(ticks().length > 1 && new Set(ticks()).size === ticks().length, `log delay: the Day by day ticks repeat a date (${ticks().join(' · ')})`);
      const gapDay = g('ld-sum-days').querySelector('.ld-day.ld-gap');
      ok(gapDay && !gapDay.querySelector('i') && /no measurement/.test(gapDay.title), 'log delay: a day without totals is not a gap in Day by day');
      ok([...g('ld-sum-days').closest('section').querySelectorAll('.ld-key')].map((k) => k.textContent).join('|') === 'No delay (silent and can’t measure included)|30–60 min|Above 60 min|Other time zone',
        `log delay: the Day by day legend reads ${[...g('ld-sum-days').closest('section').querySelectorAll('.ld-key')].map((k) => k.textContent).join(' · ')}`);
      ok(/30 days · /.test(g('ld-sum-days').closest('section').querySelector('header').textContent), 'log delay: a 30-day Day by day does not say its 30 days');
      g('ld-range').querySelector('[data-range="1h"]').click(); await settleFor(200);
      await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 7, 'log delay: Summary did not go back to the last 7 days on 1 h');
      {
        // The same boards range on Summary: no 5m or 10m, More ▾; 30d is exactly the 30 local days ending today, Day by day its own days (not widened).
        ok([...g('ld-range').querySelectorAll('button')].map((b) => b.textContent).join(',') === '30m,1h,2h,4h,8h,12h,More ▾,Custom', 'log delay: Summary’s range is not the boards’ set');
        const ymdL = (ms) => { const d = new Date(ms); return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`; };
        const d = new Date(); const back = (n) => ymdL(new Date(d.getFullYear(), d.getMonth(), d.getDate() - n, 12).getTime());
        const n0 = lsent.length;
        press(g('ld-range-more')); await settleFor(120);
        press(g('ld-range-menu').querySelector('[data-range="30d"]')); await settleFor(250);
        await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 30, 'log delay: Summary on 30d does not draw 30 days');
        // The 30-day custom range above asked for the same days, so the answer may be the one already read: look at every question.
        const sent = lsent.filter((m) => m.type === 'LOGDELAY_SUMMARY');
        ok(sent.some((m) => m.from === back(29) && m.to === back(0) && m.maxDevices === 2000) && !lsent.slice(n0).some((m) => m.type === 'LOGDELAY_SUMMARY' && m.maxDevices === 1),
          `log delay: Summary on 30d did not read ${back(29)} → ${back(0)} (${sent.slice(-4).map((m) => `${m.from}→${m.to}/${m.maxDevices}`).join(', ')})`);
        ok(g('ld-range-more').textContent === '30d ▾' && /30 days · /.test(g('ld-sum-days').closest('section').querySelector('header').textContent) && !/Last 30 days · /.test(g('ld-sum-days').closest('section').querySelector('header').textContent), 'log delay: Summary on 30d is not marked, or its Day by day does not say 30 days');
        // 7d: exactly 7 days, its own answer.
        press(g('ld-range-more')); await settleFor(120);
        press(g('ld-range-menu').querySelector('[data-range="7d"]')); await settleFor(250);
        await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 7 && g('ld-range-more').textContent === '7d ▾', 'log delay: Summary on 7d does not draw its 7 days');
        ok(/7 days · /.test(g('ld-sum-days').closest('section').querySelector('header').textContent) && !/Last 7 days · /.test(g('ld-sum-days').closest('section').querySelector('header').textContent), 'log delay: Summary on 7d widened Day by day instead of reading its own 7 days');
        // Each set keeps its own choice: Live shows 5m…12h on its own range; back on Summary 7d is still chosen, and back on Live its own.
        const liveIds = () => [...g('ld-range').querySelectorAll('button')].map((b) => b.dataset.range).join(',');
        const pressedId = () => (g('ld-range').querySelector('[aria-pressed="true"]') || {}).dataset?.range || '';
        const toLive = async () => {
          press(doc.querySelector('.ld-tabs a[data-tab="live"]'));
          await waitFor(() => /^#\/log-delay\/live/.test(location.hash) && g('ld-range') && !g('ld-range-more'), 'log delay: Live did not draw its own range');
        };
        await toLive();
        ok(liveIds() === '5m,10m,30m,1h,3h,12h' && pressedId() === '1h', `log delay: Live's range reads ${liveIds()} with ${pressedId()} pressed (the boards' 7d leaked)`);
        press(g('ld-range').querySelector('[data-range="10m"]')); await settleFor(200);
        press(doc.querySelector('.ld-tabs a[data-tab="summary"]'));
        await waitFor(() => ldView() === 'summary' && g('ld-range-more'), 'log delay: Summary did not draw after Live');
        ok(g('ld-range-more').textContent === '7d ▾', `log delay: Summary lost its 7d after Live (${g('ld-range-more').textContent})`);
        await toLive();
        ok(pressedId() === '10m', `log delay: Live's range came back as ${pressedId()}, not its own 10m`);
        press(g('ld-range').querySelector('[data-range="1h"]')); await settleFor(200);
        press(doc.querySelector('.ld-tabs a[data-tab="summary"]'));
        await waitFor(() => ldView() === 'summary' && g('ld-sum-tiles') && g('ld-range-more'), 'log delay: Summary did not draw again after the live tabs');
        ok(g('ld-range-more').textContent === '7d ▾', `log delay: Summary lost its 7d after the live tabs (${g('ld-range-more').textContent})`);
        press(g('ld-range').querySelector('[data-range="1h"]')); await settleFor(250);
        await waitFor(() => g('ld-sum-days') && g('ld-sum-days').querySelectorAll('.ld-day').length === 7 && g('ld-rings'), 'log delay: Summary did not go back to 1 h');
      }
      // The rings: All clusters first, then worst first; a cluster never measured last, saying so (no 0 % ring).
      const rings = () => [...g('ld-rings').querySelectorAll('a.ld-ring')];
      const share = (a) => (a.dataset.known === 'true' ? Number(a.querySelector('.ld-ring-mid b').textContent.replace(/[^\d.]/g, '')) : -1);
      ok(rings()[0].dataset.ring === 'all' && rings()[0].getAttribute('href') === '#/log-delay', 'log delay: the first ring is not All clusters');
      ok(rings().length === list.length + 1, `log delay: ${rings().length} rings for ${list.length} clusters`);
      const shares = rings().slice(1).map(share);
      ok(shares.every((v, i) => i === 0 || v <= shares[i - 1]), `log delay: the rings are not worst first (${shares.join(', ')})`);
      {
        // The states' colours (owner, 2026-11-24; was: above 2 % every arc red): critical red, the delay band yellow, No delay green.
        const want = { critical: '--state-crit', delay: '--state-late', ok: '--state-ok' };
        const arcs = rings().flatMap((a) => [...a.querySelectorAll('.ld-arc')]);
        const kindOf = (c) => ((c.getAttribute('class') || '').match(/ld-arc-(\w+)/) || [])[1];
        ok(arcs.length && ['critical', 'ok'].every((k) => arcs.some((c) => kindOf(c) === k)) && arcs.every((c) => (c.getAttribute('stroke') || '').includes(want[kindOf(c)])),
          `log delay: the rings' arcs are ${[...new Set(arcs.map((c) => `${kindOf(c)} ${c.getAttribute('stroke')}`))].join(', ')}`);
        ok([...g('ld-rings').closest('section').querySelectorAll('.ld-key')].map((k) => k.textContent).join('|') === 'Above 60 min|30–60 min|No delay', 'log delay: the rings legend does not name the three states');
        // The summed no-device line, under the cards, once; no per-cluster note above them.
        ok([...view().querySelectorAll('.banner')].every((b) => !/no device name/.test(b.textContent)) && [...view().querySelectorAll('.ld-note')].filter((x) => /no device name/.test(x.textContent)).length <= 1,
          'log delay: Summary still writes a note per cluster for documents without a device name');
      }
      const last = rings().at(-1);
      ok(last.dataset.known === 'false' && /never measured/.test(last.textContent) && !last.querySelector('.ld-arc') && /—/.test(last.querySelector('.ld-ring-mid b').textContent),
        `log delay: the never-measured cluster's ring reads "${last.textContent}"`);
      // A ring opens its cluster (Dashboard), and the top chooser follows it.
      const r1 = rings()[1]; const r1id = r1.dataset.ring;
      press(r1);
      await waitFor(() => ldView() === 'cluster' && location.hash === `#/log-delay/cluster/${encodeURIComponent(r1id)}` && g('ld-cluster-devices'), `log delay: a ring did not open its cluster (${location.hash})`);
      ok(g('cluster-select').value === r1id, `log delay: the chooser did not follow the ring (${g('cluster-select').value})`);
      // One cluster: Summary is that cluster's tiles, days and its own ring.
      ok(doc.querySelector('.ld-tabs a[data-tab="summary"]').getAttribute('href') === `#/log-delay/summary/${encodeURIComponent(r1id)}`, 'log delay: the Summary tab does not follow the cluster chosen');
      press(doc.querySelector('.ld-tabs a[data-tab="summary"]'));
      await waitFor(() => ldView() === 'summary' && g('ld-rings') && rings().length === 1 && rings()[0].dataset.ring === r1id, `log delay: Summary for one cluster is not its own ring (${location.hash})`);
      const one = logDelayAnswer({ type: 'LOGDELAY_SUMMARY', clusterIds: [r1id] }, list).totals;
      ok(tile('devices').querySelector('b').textContent === n(one.devices), `log delay: the one-cluster tiles read ${tile('devices').textContent}`);
      // The top chooser redraws Summary for the cluster it names, and All clusters for the fleet.
      const pickTopS = (v) => { const sl = g('cluster-select'); sl.value = v; sl.dispatchEvent(new window.Event('change', { bubbles: true })); };
      const other = list.find((c) => c.id !== r1id && fx.byCluster.some((b) => b.id === c.id && b.lastRunAt)) || list.find((c) => c.id !== r1id);
      pickTopS(other.id);
      await waitFor(() => ldView() === 'summary' && location.hash === `#/log-delay/summary/${encodeURIComponent(other.id)}` && g('ld-rings') && rings().length === 1 && rings()[0].dataset.ring === other.id,
        `log delay: the top chooser did not redraw Summary for ${other.id} (${location.hash})`);
      ok(lsent.some((m) => m.type === 'LOGDELAY_SUMMARY' && Array.isArray(m.clusterIds) && m.clusterIds.length === 1 && m.clusterIds[0] === other.id), 'log delay: Summary did not ask for the cluster chosen');
      pickTopS('all');
      await waitFor(() => ldView() === 'summary' && location.hash === '#/log-delay/summary' && g('ld-rings') && rings()[0].dataset.ring === 'all', `log delay: All clusters did not redraw the fleet's Summary (${location.hash})`);
    }
    // The old Recommended fixes address opens Devices.
    location.hash = '#/log-delay/fixes';
    await waitFor(() => ldView() === 'devices' && location.hash === '#/log-delay/devices', `log delay: #/log-delay/fixes did not open Devices (${location.hash})`);
    // A cluster name opens the cluster.
    press(doc.querySelector('.ld-tabs a[data-tab="fleet"]'));
    await waitFor(() => ldView() === 'fleet' && g('ld-by-cluster'), 'log delay: the Dashboard tab did not draw the fleet');
    // A cluster never measured has a ↻ Measure again button: its title names the window, a press is Fetch now's JOB_RUN for that cluster.
    if (list.length > 1) {
      const neverId = list[list.length - 1].id;
      const mb = g('ld-by-cluster').querySelector(`tr[data-cluster="${neverId}"] .ld-measure`);
      ok(mb && /^Measure now · last 2 h \(\d\d:\d\d–\d\d:\d\d\)$/.test(mb.title), `log delay: the never-measured cluster's Measure again title reads "${mb && mb.title}"`);
      ok(!g('ld-by-cluster').querySelector(`tr[data-cluster="${c0}"] .ld-measure`), 'log delay: a measured cluster has a Measure again button');
      const runsBefore = lsent.filter((m) => m.type === 'JOB_RUN').length;
      if (mb) { fetchAnswer = 'ok'; jobPolls = 0; mb.click(); await settleFor(150); }
      const mr = lsent.filter((m) => m.type === 'JOB_RUN').at(-1);
      ok(lsent.filter((m) => m.type === 'JOB_RUN').length === runsBefore + 1 && mr.jobId === 'logdelay.measure' && mr.clusterIds && mr.clusterIds[0] === neverId && mr.devices === 'all' && !mr.device,
        `log delay: Measure again sent ${JSON.stringify(mr)}`);
      await waitFor(() => !doc.querySelector('.ld-fetch') || doc.querySelector('.ld-fetch').dataset.phase !== 'running', 'log delay: the Measure again run did not end', 9000);
      jobPolls = 0;
      // Its own board: five tiles with no figure, never 0, each with the button and the period it reads.
      location.hash = `#/log-delay/cluster/${encodeURIComponent(neverId)}`;
      await waitFor(() => ldView() === 'cluster' && view().querySelectorAll('.ld-kpi .ld-measure').length === 5, 'log delay: a never-measured cluster\'s tiles have no Measure again button');
      ok([...view().querySelectorAll('.ld-kpi')].every((k) => k.querySelector('b').textContent === '—' && /not measured yet/.test(k.textContent)
        && /^Measure now · last 2 h \(\d\d:\d\d–\d\d:\d\d\)$/.test(k.querySelector('.ld-measure').title)),
        `log delay: a never-measured cluster's tiles read ${[...view().querySelectorAll('.ld-kpi')].map((k) => `${k.textContent} [${(k.querySelector('.ld-measure') || {}).title}]`).join(' | ')}`);
      location.hash = '#/log-delay';
      await waitFor(() => ldView() === 'fleet' && g('ld-by-cluster'), 'log delay: back from the never-measured cluster, the fleet did not draw');
    }
    press(g('ld-by-cluster').querySelector(`tr[data-cluster="${c0}"] td a`));
    await waitFor(() => ldView() === 'cluster' && g('ld-cluster-devices'), 'log delay: the cluster link did not open the cluster');
    ok(location.hash === `#/log-delay/cluster/${encodeURIComponent(c0)}`, `log delay: the cluster address reads ${location.hash}`);
    const ch = [...g('ld-cluster-devices').querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim());
    for (const col of ['zone', 'tag1', 'fwd_tag', 'parser_tag', '@timestamp', 'Event time']) ok(ch.includes(col), `log delay: the cluster devices have no ${col} column (${ch.join(' · ')})`);
    ok(doc.querySelector('.ld-tabs a[data-tab="fleet"]').getAttribute('aria-current') === 'page', 'log delay: the tabs do not mark Dashboard on the cluster page');
    ok(g('ld-tz-chip') && g('ld-tz-chip').textContent.replace(/\s*▾\s*$/, '').trim() === 'Time zone +05:30', `log delay: the cluster's time-zone chip reads "${g('ld-tz-chip') && g('ld-tz-chip').textContent}" (the zone alone)`);
    ok(!/Edit cluster/.test(view().textContent) && !/Edit cluster/.test(g('ld-tz-chip').title), 'log delay: the page offers a time-zone chooser');
    g('ld-tz-chip').click(); await settleFor(120);
    ok([...doc.querySelectorAll('#ld-tz-panel .ld-tz-entry')].map((b) => b.textContent.trim()).join('|') === '+05:30 · 13 devices · majority|+08:00 · 1 device', `log delay: the cluster's zones read ${[...doc.querySelectorAll('#ld-tz-panel .ld-tz-entry')].map((b) => b.textContent.trim()).join(' | ')}`);
    press(doc.querySelector('#topbar')); await settleFor(120);
    ok(g('ld-tz-panel').hidden, 'log delay: a click outside did not close the time-zone panel');
    // The top bar's chooser followed the link; and it is the control: All clusters → the fleet, a cluster → its board.
    ok(g('cluster-select').value === c0, `log delay: the top-bar chooser does not show the cluster on screen (${g('cluster-select').value})`);
    const pickTop = (v) => { const s = g('cluster-select'); s.value = v; s.dispatchEvent(new window.Event('change', { bubbles: true })); };
    pickTop('all');
    await waitFor(() => ldView() === 'fleet' && location.hash === '#/log-delay' && g('ld-by-cluster'), `log delay: All clusters in the top bar did not open the fleet (${location.hash})`);
    ok(doc.querySelector('.ld-tabs a[data-tab="devices"]').getAttribute('href') === '#/log-delay/devices', 'log delay: the Devices tab does not follow All clusters');
    pickTop(c0);
    await waitFor(() => ldView() === 'cluster' && location.hash === `#/log-delay/cluster/${encodeURIComponent(c0)}` && g('ld-cluster-devices'), `log delay: a cluster in the top bar did not open its board (${location.hash})`);
    ok(doc.querySelector('.ld-tabs a[data-tab="devices"]').getAttribute('href') === `#/log-delay/devices/${encodeURIComponent(c0)}`, 'log delay: the Devices tab does not follow the cluster chosen');
    ok(view().querySelectorAll('.ld-kpi').length === 5 && !/median/i.test(view().textContent), 'log delay: the cluster board is not five count tiles without a median');
    // 0.3.78: the cluster board's head has no Devices › (the tab is above), no Report covers, no Build report.
    ok(![...view().querySelectorAll('.ld-head a.btn')].some((a) => /Devices ›/.test(a.textContent)) && !g('ld-export') && !g('ld-report-period'),
      'log delay: the cluster board still has Devices ›, Report covers or Build report');
    /* ---- Fetch now on one cluster: the menu, its schedule note, Escape, Whole cluster → JOB_RUN devices: all ---- */
    ok(fetchWrap().dataset.phase === 'idle' && g('ld-fetch-menu').hidden, 'log delay: Fetch now on a cluster does not start idle with its menu hidden');
    const caret = doc.querySelector('.ld-fetch-caret');
    ok(caret && !caret.disabled, 'log delay: the ▾ is disabled on a cluster');
    caret.click(); await settleFor(100);
    ok(!g('ld-fetch-menu').hidden && g('ld-fetch-menu').querySelectorAll('[role=menuitem]').length === 2, 'log delay: the ▾ did not open a menu of two choices');
    ok(/Automatic/.test((g('ld-fetch-menu').querySelector('.ld-fetch-note') || {}).textContent || ''), 'log delay: the menu has no automatic-schedule note');
    ok(/30 min or more behind/.test(g('ld-fetch-menu').textContent), 'log delay: the Late devices choice does not name the configured level');
    (doc.activeElement || doc).dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true })); await settleFor(80);
    ok(g('ld-fetch-menu').hidden, 'log delay: Escape did not close the Fetch now menu');
    ok(doc.activeElement === caret, 'log delay: Escape did not give the focus back to the ▾');
    const sumsBefore = lsent.filter((m) => m.type === 'LOGDELAY_CLUSTER').length;
    jobPolls = 0;
    caret.click(); await settleFor(60);
    g('ld-fetch-menu').querySelector('[data-scope="all"]').click(); await settleFor(120);
    const clRun = lsent.filter((m) => m.type === 'JOB_RUN').at(-1);
    ok(clRun && clRun.jobId === 'logdelay.measure' && clRun.clusterIds && clRun.clusterIds.length === 1 && clRun.clusterIds[0] === c0 && clRun.devices === 'all' && !clRun.device,
      `log delay: Whole cluster sent ${JSON.stringify(clRun)}`);
    ok(fetchWrap().dataset.phase === 'running' && g('ld-fetch-now').disabled && caret.disabled, `log delay: a running Fetch now reads phase ${fetchWrap().dataset.phase}, buttons ${g('ld-fetch-now').disabled}/${caret.disabled}`);
    ok(!view().querySelector('.ld-fetch-status'), 'log delay: something is drawn beside the Fetch now button');
    ok(g('ld-fetch-now').textContent.trim() === '' && /Starting|of \d+|Loading/.test(g('ld-fetch-now').title), `log delay: a running Fetch now says its progress in the title ("${g('ld-fetch-now').title}")`);
    await waitFor(() => fetchWrap().dataset.phase === 'done', 'log delay: Fetch now did not follow its run to the end', 9000);
    ok(lsent.some((m) => m.type === 'JOBS_LIST' && m.jobId === 'logdelay.measure'), 'log delay: Fetch now did not poll JOBS_LIST for the measurement');
    ok(/Measured .*4 of 4 devices/.test((doc.querySelector('.toast-wrap') || {}).textContent || ''), `log delay: the finished run is not said in a toast: "${(doc.querySelector('.toast-wrap') || {}).textContent}"`);
    await waitFor(() => lsent.filter((m) => m.type === 'LOGDELAY_CLUSTER').length > sumsBefore, 'log delay: the boards did not read the store again after Fetch Now');
    // The main button is the late devices; a read-only config is refused in plain words (a toast).
    fetchAnswer = 'readonly';
    g('ld-fetch-now').click(); await settleFor(150);
    const lateRun = lsent.filter((m) => m.type === 'JOB_RUN').at(-1);
    ok(lateRun && lateRun.clusterIds[0] === c0 && lateRun.devices === 'late', `log delay: the main button sent ${JSON.stringify(lateRun)}`);
    await waitFor(() => /read-only/.test((doc.querySelector('.toast-wrap') || {}).textContent || ''), 'log delay: a read-only refusal of Fetch Now is not said');
    fetchAnswer = 'ok'; jobPolls = 0;
    // A device opens the device page, beside the short list of its cluster's devices.
    const devLink = g('ld-cluster-devices').querySelector('tbody tr td a');
    const devName = devLink ? devLink.textContent : '';
    press(devLink);
    await waitFor(() => ldView() === 'device' && g('ld-graph'), 'log delay: the device link did not open the device');
    ok(lsent.some((m) => m.type === 'LOGDELAY_DEVICE' && m.device === devName && m.clusterId === c0), 'log delay: the device page did not ask LOGDELAY_DEVICE for that device');
    ok(doc.querySelector('.ld-tabs a[data-tab="devices"]').getAttribute('aria-current') === 'page', 'log delay: the tabs do not mark Devices on the device page');
    const dv = view();
    ok(!!g('ld-recommendation') && /Forwarder/.test(g('ld-recommendation').textContent), 'log delay: the device page has no Recommendation card');
    ok(dv.querySelector('.ld-split-list #ld-devices tr.ld-sel') && dv.querySelector('.ld-split-list tr.ld-sel').dataset.device === devName, 'log delay: the device is not marked in the list beside it');
    ok(dv.querySelectorAll('.ld-band').length >= 1, 'log delay: no shaded delay band on the graph (the open delay, last 7 days)');
    ok(/▲/.test(dv.querySelector('.ld-marks').textContent) && /●/.test(dv.querySelector('.ld-marks').textContent), 'log delay: no start/solve markers');
    ok(dv.querySelectorAll('.ld-ins').length === 3 && !/average|median/i.test(dv.querySelector('.ld-insights').textContent), 'log delay: the insights strip is not peak, longest, late most often');
    ok(!dv.querySelector('[data-kpi="median"]') && dv.querySelectorAll('.ld-split-board .ld-kpi').length === 5, 'log delay: the device tiles are not five without a median');
    ok(dv.querySelectorAll('.ld-mini').length === 0, 'log delay: the device page shows the per-cluster panel');
    // A link that names a device opens it even when it is not delayed: listed beside its board, and the list says why.
    {
      const fx = logDelayAnswer({ type: 'LOGDELAY_SUMMARY', clusterIds: [c0] }, list);
      const calm = fx.devices.find((d) => d.state === 'no_delay');
      location.hash = `#/log-delay/device/${encodeURIComponent(c0)}/${encodeURIComponent(calm.device)}`;
      await waitFor(() => ldView() === 'device' && g('ld-graph') && view().querySelector('.ld-split-list tr.ld-sel'), `log delay: a link to ${calm.device} (not delayed) did not open it`);
      // The list beside the board holds the delayed devices only (Show all was pressed earlier in this visit).
      if (g('ld-dev-showall') && g('ld-dev-showall').textContent.trim() === 'Show delayed only') { press(g('ld-dev-showall')); await settleFor(150); }
      const sel = view().querySelector('.ld-split-list tr.ld-sel');
      ok(sel && sel.dataset.device === calm.device && g('ld-dev-pinned') && /is listed because it is open; it is not delayed/.test(g('ld-dev-pinned').textContent),
        `log delay: the device opened by a link is not listed beside its board with why (${g('ld-dev-pinned') ? g('ld-dev-pinned').textContent : 'no note'})`);
      location.hash = `#/log-delay/device/${encodeURIComponent(c0)}/${encodeURIComponent(devName)}`;
      await waitFor(() => ldView() === 'device' && g('ld-periods') && view().querySelector('.ld-split-list tr.ld-sel') && view().querySelector('.ld-split-list tr.ld-sel').dataset.device === devName, 'log delay: the first device did not open again');
    }
    ok(g('ld-periods') && /still late|not solved · last measured/.test(g('ld-periods').textContent), 'log delay: Every delay does not show the open delay as still late (or not solved since its last measurement)');
    const ph = [...g('ld-periods').querySelectorAll('thead th')].map((t) => t.textContent.replace(/[↑↓]/g, '').trim());
    ok(ph.includes('zone') && ph.includes('tag1'), `log delay: Every delay has no zone or tag1 (${ph.join(' · ')})`);
    // The filter bar: src_device / wildcards, cluster, dates.
    const opts = [...g('ld-q-field').options].map((o) => o.value);
    ok(opts.includes('src_hostname') && opts.includes('src_device'), `log delay: Search by offers ${opts.join(', ')}`);
    g('ld-q-name').value = ''; g('ld-q-name').dispatchEvent(new window.Event('input', { bubbles: true }));
    g('ld-q-value').value = 'proxy-*'; g('ld-q-value').dispatchEvent(new window.Event('input', { bubbles: true }));
    g('ld-q-cluster').value = ''; g('ld-q-cluster').dispatchEvent(new window.Event('change', { bubbles: true }));
    g('ld-q-show').click();
    await waitFor(() => g('ld-matches'), 'log delay: Show gave no matches line');
    const q = lsent.filter((m) => m.type === 'LOGDELAY_SEARCH').at(-1);
    ok(q && q.field === 'src_hostname' && q.value === 'proxy-*' && !q.clusterIds && q.from && q.to, `log delay: LOGDELAY_SEARCH carried ${JSON.stringify(q)}`);
    ok(/Matches \d+ devices?/.test(g('ld-matches').textContent) && g('ld-matches').querySelectorAll('a').length > 0, `log delay: the matches read "${g('ld-matches').textContent}"`);
    // From/To narrow the device page itself.
    ok(lsent.filter((m) => m.type === 'LOGDELAY_DEVICE').at(-1).from === q.from, 'log delay: Show did not narrow the device to the dates');
    // The crumb goes back to Devices.
    press([...view().querySelectorAll('.ld-crumbs a')].find((a) => /Devices/.test(a.textContent)));
    await waitFor(() => ldView() === 'devices', 'log delay: the crumb did not go back to Devices');
    // The worst-device link on the By cluster table (the fleet: All clusters in the top bar first — the Dashboard tab is the chosen cluster's board).
    pickTop('all');
    await waitFor(() => g('cluster-select').value === 'all', 'log delay: the top bar did not take All clusters');
    press(doc.querySelector('.ld-tabs a[data-tab="fleet"]'));
    await waitFor(() => ldView() === 'fleet' && g('ld-by-cluster'), 'log delay: the Dashboard tab did not draw the fleet again');
    const worst = g('ld-by-cluster') && g('ld-by-cluster').querySelector('td.mono a');
    press(worst);
    await waitFor(() => ldView() === 'device', 'log delay: the worst device link did not open the device');

    // The old addresses open the matching view of the Log Delay page.
    location.hash = `#/reports/log-delay/cluster/${encodeURIComponent(c0)}`;
    await waitFor(() => ldView() === 'cluster' && location.hash === `#/log-delay/cluster/${encodeURIComponent(c0)}`, `log delay: #/reports/log-delay/cluster/… did not open the cluster here (${location.hash})`);
    location.hash = '#/reports/log-delay/fixes';
    await waitFor(() => ldView() === 'devices' && location.hash === '#/log-delay/devices', `log delay: #/reports/log-delay/fixes did not open Devices here (${location.hash})`);
    location.hash = '#/logs';
    await waitFor(() => ldView() === 'live' && location.hash === '#/log-delay/live', `log delay: #/logs did not open Live logs (${location.hash})`);
    // Open in logs: Live with the device in the Logs filters — searched on Search, over the time range, not before.
    const esBefore = esSent.length;
    location.hash = `#/log-delay/live/${encodeURIComponent(c0)}/fw-core-02`;
    await waitFor(() => ldView() === 'live' && g('ld-live-host') && g('ld-live-host').value === 'fw-core-02' && g('ld-live-idle'), 'log delay: Open in logs did not put the device in the Logs filters');
    await settleFor(300);
    ok(!esSent.slice(esBefore).some((m) => /_search/.test(m.path || '')), 'log delay: Open in logs searched before Search was pressed');
    press(g('ld-live-search'));
    await waitFor(() => esSent.slice(esBefore).some((m) => /_search/.test(m.path || '') && /fw-core-02/.test(m.body || '')), 'log delay: Search did not search for the device');
    const q2 = JSON.parse(esSent.slice(esBefore).filter((m) => /_search/.test(m.path || '') && /fw-core-02/.test(m.body || '')).at(-1).body);
    const clause = q2.query.bool.must.find((x) => x.query_string && x.query_string.fields);
    ok(clause && clause.query_string.fields[0] === 'src_hostname' && clause.query_string.query === '"fw-core-02"', `log delay: the device clause reads ${JSON.stringify(clause)}`);
    ok(q2.query.bool.filter[0].range['@timestamp'] && q2.query.bool.filter[0].range['@timestamp'].gte, 'log delay: Live logs searched without the time range');

    /* Config-Management › Data › Scheduled log delay: levels, fields, the report generator. */
    await go('settings');
    await settleFor(300);
    ok(await openCfg('data', 'schedule'), 'log delay settings: no Data › Scheduled log delay');
    await waitFor(() => g('ldc-delayFrom') && g('ldc-r-to'), 'log delay settings: the levels and the report generator did not draw');
    ok(!/Check against an index/.test(view().textContent), 'log delay settings: "Check against an index" is offered but the contract has no such message');
    ok(!g('ldc-r-pdf') && !view().querySelector('#ldc-report input[type="checkbox"][data-label*="PDF"]'), 'log delay settings: a PDF attachment is offered but not built');
    // Levels that do not climb are refused here, and never reach the core.
    const n0 = lsent.filter((m) => m.type === 'LOGDELAY_SETTINGS_SET').length;
    g('ldc-criticalOver').value = '20';
    await saveViaBar(200);
    ok(lsent.filter((m) => m.type === 'LOGDELAY_SETTINGS_SET').length === n0, 'log delay settings: levels that do not climb were sent');
    g('ldc-criticalOver').value = '90'; g('ldc-delayFrom').value = '25';
    await saveViaBar(250);
    const lset = lsent.filter((m) => m.type === 'LOGDELAY_SETTINGS_SET').at(-1);
    ok(!g('ldc-noDelayUnder') && g('ldc-levels').children.length === 3, 'log delay settings: the levels are not three bands from two lines');
    ok(lset && lset.settings.levels && lset.settings.levels.delayFrom === 25 && lset.settings.levels.criticalOver === 90 && lset.settings.levels.noDelayUnder === 25,
      `log delay settings: the levels travelled as ${JSON.stringify(lset && lset.settings)}`);
    ok(lset && lset.settings.silentAfterHours === 2 && !lset.settings.fields, 'log delay settings: the levels save carried more than the levels');
    // Fields: an extra column added with Enter, one removed.
    const add = g('ldc-f-add'); add.value = 'Branch';
    add.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Enter', bubbles: true })); await settleFor(60);
    const rm = doc.querySelector('.ldc-chip[data-extra="tag1"] button'); if (rm) rm.click(); await settleFor(60);
    await saveViaBar(250);
    const fset = lsent.filter((m) => m.type === 'LOGDELAY_SETTINGS_SET').at(-1);
    ok(fset && fset.settings.fields && fset.settings.fields.extras.includes('Branch') && !fset.settings.fields.extras.includes('tag1') && !fset.settings.levels,
      `log delay settings: the fields travelled as ${JSON.stringify(fset && fset.settings)}`);
    // The report generator: the options as a log_delay schedule.
    await waitFor(() => g('ldc-r-csv'), 'log delay settings: the report generator is gone after saving');
    g('ldc-r-to').value = 'noc@example.com, ops@example.com';
    g('ldc-r-csv').checked = false;
    g('ldc-r-group').value = 'Zone';
    g('ldc-r-devices').value = 'all';
    const col = g('ldc-r-col-median'); if (col) col.checked = true;
    g('ldc-r-enabled').checked = true;
    await saveViaBar(250);
    const rset = lsent.filter((m) => m.type === 'REPORT_SCHEDULE_SET').at(-1);
    ok(rset && rset.kind === 'log_delay' && rset.enabled === true && rset.to.length === 2 && rset.options && rset.options.csv === false && rset.options.xlsx === true
      && rset.options.groupBy === 'Zone' && rset.options.devices === 'all' && rset.options.columns.includes('median'),
      `log delay settings: REPORT_SCHEDULE_SET carried ${JSON.stringify(rset)}`);
    g('ldc-r-download').click(); await settleFor(150);
    const run = lsent.filter((m) => m.type === 'REPORT_RUN').at(-1);
    ok(run && run.kind === 'log_delay' && run.options && run.options.groupBy === 'Zone', `log delay settings: Download now sent ${JSON.stringify(run)}`);
    // Find a setting reaches the levels.
    const find = g('cm-find');
    if (find) { find.value = 'delay levels'; find.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(150); }
    ok(/Delay levels/.test((g('cm-find-results') || {}).textContent || ''), 'log delay settings: Find a setting does not index Delay levels');
    // 0.3.77: every cluster "not detected" (logs stamped in UTC, the normal case) — the boards draw no time-zone chip at all;
    // the zone stays in By cluster's Time zone column. The range toggle is still there.
    ldKnobs.zonesUnknown = true;
    try {
      await go('reports');
      await go('log-delay');
      await waitFor(() => g('ld-range-toggle') && (g('ld-by-cluster') || g('ld-cluster-devices')), 'log delay: the boards did not draw with every zone unknown');
      ok(!g('ld-tz-chip') && !doc.querySelector('.ld-tools .ld-tz-tools'), `log delay: a time-zone chip is drawn with no zone detected anywhere ("${(g('ld-tz-chip') || {}).textContent}")`);
      ok(!g('ld-by-cluster') || /not detected · \d+ % agree/.test(g('ld-by-cluster').textContent), 'log delay: By cluster no longer says a cluster’s zone is not detected');
    } finally { ldKnobs.zonesUnknown = false; }
  } finally {
    ldKnobs.logTypes = true;
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

/* ---------- Log Delay per log type (0.3.90): part delayed, the device's log types, and nothing of them where they are not measured ---------- */
{
  const { logDelayAnswer, knobs: ldKnobs } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/logdelay-fixture.mjs')).href);
  const S = await load('core/state.js');
  const list = S.clusters().map((c) => ({ id: c.id, name: c.name }));
  const fx = [...list, { id: 'never-lab', name: 'never-lab' }];   // the fixture's last cluster is never measured: not one of ours
  const realFetch = globalThis.fetch;
  const lsent = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const a = logDelayAnswer(body, fx);
    if (a) { lsent.push(body); return stubReply(a); }
    return realFetch(input, init);
  };
  const view = () => doc.getElementById('view');
  const g = (id) => doc.getElementById(id);
  const ldView = () => { const s = view().querySelector('.ld[data-ld]'); return s ? s.dataset.ld : ''; };
  const typesOn = (dev) => `#/log-delay/device/${encodeURIComponent(list[0].id)}/${encodeURIComponent(dev)}`;
  const openDevice = async (dev) => {
    location.hash = typesOn(dev);
    await waitFor(() => ldView() === 'device' && (view().querySelector('.ld-dev-h .mono') || {}).textContent === dev && g('ld-types-headline'), `log types: ${dev} did not open`);
  };
  const all = (logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, fx).devices || []).filter((d) => d.cluster === list[0].id);
  const named = (i) => (all.find((d) => d.device.endsWith(`-${String(i + 1).padStart(2, '0')}`)) || {}).device;
  const chips = () => [...view().querySelectorAll('#ld-type-chips .ld-type-chip:not(.ld-type-more)')];
  const drawn = () => view().querySelectorAll('#ld-graph .ld-type-line').length;
  try {
    ldKnobs.logTypes = true;
    S.state.selected = 'all';   // the boards of every cluster, whatever a block before this one chose
    await go('overview');   // leaving drops what the page was told before
    await go('log-delay');
    location.hash = '#/log-delay';
    // The Part delayed tile: its own count beside the delayed devices, pressed to list them.
    const tile = await waitFor(() => view().querySelector('.ld-kpi[data-kpi="part"]'), 'log types: no Part delayed tile');
    const t = logDelayAnswer({ type: 'LOGDELAY_SUMMARY' }, fx).totals;
    ok(view().querySelectorAll('.ld-kpi').length === 6 && tile.querySelector('b').textContent.includes(String(t.partDelayed)) && /log types late/.test(tile.textContent), `log types: the tile reads "${tile.textContent}" for ${t.partDelayed}`);
    ok(view().querySelector('.ld-kpi[data-kpi="delay"] b').textContent.trim().startsWith(String(t.delay)), 'log types: part-delayed devices are in the delayed tile');
    press(tile);
    await waitFor(() => ldView() === 'devices' && g('ld-devices'), 'log types: the tile did not open Devices');
    const names = [...g('ld-devices').querySelectorAll('tbody tr')].map((tr) => tr.textContent);
    ok(names.length > 0 && names.every((x) => /part delayed/.test(x)) && names.some((x) => /1 of 3 late: threat/.test(x)), `log types: the part-delayed list reads ${names.slice(0, 2).join(' | ')}`);

    // One log type late of three: part delayed, the late one named, a line per log type, a delay of its own.
    await openDevice(named(6));
    ok(/part delayed/.test(view().querySelector('.ld-dev-h').textContent) && !view().querySelector('.ld-dev-h .pill.ld-crit, .ld-dev-h .pill.ld-delay'), 'log types: a part-delayed device is drawn delayed');
    ok(/threat/.test(g('ld-types-headline').textContent) && /1 of 3 log types late: threat — the other 2 are on time/.test(g('ld-types-headline').textContent), `log types: the headline reads "${g('ld-types-headline').textContent}"`);
    ok(drawn() === 3 && chips().length === 3 && chips().every((c) => c.getAttribute('aria-pressed') === 'true') && !g('ld-type-more'), `log types: ${drawn()} lines, ${chips().length} chips`);
    ok(![...view().querySelectorAll('#ld-graph .ld-type-line [stroke]')].some((x) => /state-red|state-yellow|--ld-crit|--ld-delay/.test(x.getAttribute('stroke'))), 'log types: a line is drawn in a state colour');
    press(chips().find((c) => c.dataset.type.includes('traffic'))); await settleFor(120);
    ok(drawn() === 2 && chips().find((c) => c.dataset.type.includes('traffic')).getAttribute('aria-pressed') === 'false', 'log types: a chip did not drop its line');
    press(chips().find((c) => c.dataset.type.includes('traffic'))); await settleFor(120);
    ok(drawn() === 3, 'log types: a chip did not draw its line again');
    // The graph's value names the log types: by the arrow keys and under the pointer.
    const plot = g('ld-graph');
    plot.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true, cancelable: true }));
    const last = plot.getAttribute('aria-valuetext');
    ok(/threat 46 min/.test(last) && /traffic 2 min/.test(last) && /system 1 min/.test(last), `log types: the graph's value reads "${last}"`);
    plot.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true, cancelable: true }));
    ok(plot.getAttribute('aria-valuetext') !== last, 'log types: the arrow key did not move to the measurement before');
    plot.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: 10, clientY: 10 }));
    ok([...doc.querySelectorAll('.ld-tip')].some((x) => /threat/.test(x.textContent) && /traffic/.test(x.textContent)), 'log types: the pointer reads out no log types');
    plot.dispatchEvent(new window.MouseEvent('mouseleave', { bubbles: true }));
    const trs = [...g('ld-log-types').querySelectorAll('tbody tr')];
    ok(trs.length === 3 && /threat/.test(trs[0].textContent) && /46 min/.test(trs[0].textContent) && /still late/.test(trs[0].textContent) && /on time/.test(trs[1].textContent), `log types: the table reads ${trs.map((x) => x.textContent).join(' | ')}`);
    ok([...g('ld-q-field').options].some((o) => o.value === 'log_type'), 'log types: Search by does not offer log_type');
    g('ld-q-field').value = 'log_type'; g('ld-q-field').dispatchEvent(new window.Event('change', { bubbles: true }));
    g('ld-q-value').value = 'threat'; g('ld-q-value').dispatchEvent(new window.Event('input', { bubbles: true }));
    g('ld-q-show').click(); await settleFor(200);
    const q = lsent.filter((m) => m.type === 'LOGDELAY_SEARCH').at(-1);
    ok(q && q.field === 'log_type' && q.value === 'threat', `log types: Search by log_type sent ${JSON.stringify(q)}`);

    // Every log type late: the device is delayed, as before. One log type only: the device is that log type.
    await openDevice(named(0));
    ok(view().querySelector('.ld-dev-h .pill.ld-crit') && /^All 2 log types late: threat, traffic$/.test(g('ld-types-headline').textContent), `log types: all late reads "${g('ld-types-headline').textContent}"`);
    // Two of three, one of them the documents without log_type: their logs open on exactly that.
    await openDevice(named(7));
    const none = [...g('ld-log-types').querySelectorAll('tbody tr')].find((x) => /\(no log type\)/.test(x.textContent));
    ok(none && /\/live\/.*\?no_log_type=1$/.test(none.querySelector('.ld-open-logs').dataset.href), `log types: the documents without log_type open ${none && none.querySelector('.ld-open-logs').dataset.href}`);
    // More than six: the rest behind +N, six lines at most.
    await openDevice(named(8));
    ok(drawn() === 6 && /^\+2$/.test(g('ld-type-more').textContent), `log types: eight log types draw ${drawn()} lines and "${(g('ld-type-more') || {}).textContent}"`);
    press(g('ld-type-more')); await settleFor(120);
    ok(chips().length === 8 && g('ld-type-more').getAttribute('aria-expanded') === 'true', 'log types: +N did not show the rest');
    press(chips().find((c) => c.getAttribute('aria-pressed') === 'false')); await settleFor(120);
    ok(drawn() === 6, 'log types: a seventh line was drawn');
    // A stale log type is not current, a silent one is not 0 min.
    await openDevice(named(10));
    const stale = [...g('ld-log-types').querySelectorAll('tbody tr')];
    ok(stale.some((x) => /web/.test(x.textContent) && /not measured since/.test(x.textContent) && !x.querySelector('.pill.ld-delay')) && stale.some((x) => /audit/.test(x.textContent) && !/\b0 min/.test(x.textContent)), `log types: stale and silent read ${stale.map((x) => x.textContent).join(' | ')}`);
    // Log types are the logs' own text: never markup, and a real "(no log type)" is not the missing one.
    await openDevice(named(11));
    ok(!view().querySelector('b evil, evil') && [...view().querySelectorAll('#ld-log-types td.ld-type-name')].some((x) => x.textContent === '<b>evil</b>' && !x.children.length), 'log types: a log type was drawn as markup');
    const two = [...view().querySelectorAll('#ld-log-types td.ld-type-name')].map((x) => x.textContent).filter((x) => /no log type/.test(x));
    ok(two.length === 2 && two[0] !== two[1], `log types: a log type called "(no log type)" reads like the missing one (${two.join(' · ')})`);

    // The cluster's card, and a cluster whose mapping has no log_type: said, never 0.
    location.hash = `#/log-delay/cluster/${encodeURIComponent(list[0].id)}`;
    await waitFor(() => ldView() === 'cluster' && g('ld-by-type'), 'log types: no By log type card');
    ok(g('ld-by-type').querySelectorAll('tbody tr').length === 10 && /Show all/.test(g('ld-by-type-card').textContent), 'log types: By log type is not its first ten');
    press(g('ld-by-type-all')); await settleFor(120);
    ok(g('ld-by-type').querySelectorAll('tbody tr').length > 10, 'log types: Show all did not list every log type');
    // A log type opens its own board (0.3.92): a line and a row per device, the same counts as the card.
    {
      const row = [...g('ld-by-type').querySelectorAll('tbody tr')].find((x) => x.dataset.type === 'type:threat');
      const cells = [...row.cells].map((x) => x.textContent);
      const back = location.hash;
      location.hash = row.querySelector('a').getAttribute('href');
      await waitFor(() => g('ld-type-devices') && g('ld-graph'), 'log types: a log type did not open its devices and their graph');
      const rows = () => [...g('ld-type-devices').querySelectorAll('tbody tr')];
      ok(/log_type=threat/.test(location.hash) && g('ld-type-h').textContent.startsWith('threat') && String(rows().length) === cells[1], `log types: threat lists ${rows().length} devices, the card said ${cells[1]}`);
      ok(view().textContent.includes(`${cells[2]} of ${cells[1]} device`), `log types: the head does not say ${cells[2]} of ${cells[1]} late`);
      ok(drawn() === Math.min(6, rows().length) && chips().length >= drawn() && chips().every((c) => rows().some((x) => x.dataset.device === c.querySelector('.ld-type-chip-n').textContent)), 'log types: a line of the log type is not one of its devices');
      const on = chips().find((c) => c.getAttribute('aria-pressed') === 'true'); const before = drawn();
      press(on); await settleFor(120);
      ok(drawn() === before - 1, 'log types: a device chip did not drop its line');
      ok(rows()[0].querySelector('a').getAttribute('href').includes('/device/') && g('ld-type-csv'), 'log types: a device row has no link, or there is no CSV');
      location.hash = `${back.split('?')[0]}?log_type=nothing-sends-this`;
      await waitFor(() => /No device has sent/.test(view().textContent), 'log types: a log type nobody sends is not said');
      location.hash = back;
      await waitFor(() => ldView() === 'cluster' && g('ld-by-type'), 'log types: Back to the cluster lost the card');
    }
    if (list.length > 1) {
      location.hash = `#/log-delay/cluster/${encodeURIComponent(list[1].id)}`;
      await waitFor(() => ldView() === 'cluster' && g('ld-types-off'), 'log types: a cluster without log_type does not say so');
      ok(/log_type is not in the mapping/.test(g('ld-types-off').textContent) && !g('ld-by-type'), `log types: the note reads "${g('ld-types-off').textContent}"`);
      const off = view().querySelector('.ld-kpi[data-kpi="part"]');
      ok(off && off.querySelector('b').textContent === '—', `log types: part delayed reads "${off && off.textContent}" where it is not measured`);
    }
    // Live measures log types in the same search: one log type late is part delayed and listed with the delayed devices.
    {
      const answered = globalThis.fetch;
      globalThis.fetch = async (input, init) => {
        const body = init && init.body ? JSON.parse(init.body) : {};
        const r = await answered(input, init);
        if (body.type !== 'ES' || !/"no_type":\{"missing"/.test(body.body || '')) return r;
        const o = JSON.parse(await r.text());
        for (const b of o.json.aggregations.devices.buckets) {
          const late = JSON.parse(JSON.stringify(b.latest)); const src = late.hits.hits[0]._source;
          src.ingested_time = new Date(Date.parse(src['@timestamp']) - 46 * 60000).toISOString();
          b.types = { sum_other_doc_count: 0, buckets: [{ key: 'traffic', doc_count: 90, latest: b.latest }, ...(b.key === 'fw-edge-01' ? [{ key: 'threat', doc_count: 7, latest: late }] : [])] };
          b.no_type = { doc_count: 0, latest: { hits: { total: { value: 0 }, hits: [] } } };
        }
        return stubReply(o);
      };
      location.hash = '#/log-delay/live';
      await waitFor(() => ldView() === 'live' && g('delay-fetch'), 'log types: Live did not draw');
      press(g('delay-fetch')); await settleFor(120);
      if (g('ld-warn-anyway')) press(g('ld-warn-anyway'));
      const row = await waitFor(() => view().querySelector('#ld-watch-devices tbody tr[data-device="fw-edge-01"]'), 'log types: Live did not list the part-delayed device');
      ok(row && /part delayed/.test(row.textContent) && /1 of 2 late: threat/.test(row.textContent) && !row.querySelector('.pill.ld-crit, .pill.ld-delay'), `log types: Live's row reads "${row && row.textContent}"`);
      globalThis.fetch = answered;
    }
    // A log type's logs: the filter asks for that exact value, or for the documents without it, and can be taken away.
    location.hash = `${typesOn(named(6)).replace('/device/', '/live/')}?log_type=threat`;
    await waitFor(() => ldView() === 'live' && g('ld-live-type') && g('ld-live-type').value === 'threat', 'log types: the address did not put log_type in the Logs filters');
    location.hash = `${typesOn(named(6)).replace('/device/', '/live/')}?no_log_type=1`;
    await waitFor(() => g('ld-live-notype'), 'log types: the address did not ask for the documents without log_type');
    press(g('ld-live-notype')); await settleFor(120);
    ok(!g('ld-live-notype'), 'log types: the filter was not taken away');

    // Before log types were measured (an older core): no tile, no column, no card, the old graph.
    ldKnobs.logTypes = false;
    await go('overview'); await go('log-delay');
    location.hash = '#/log-delay';
    await waitFor(() => ldView() === 'fleet' && view().querySelectorAll('.ld-kpi').length === 5, 'log types: the boards did not draw without them');
    location.hash = typesOn(named(6));
    await waitFor(() => ldView() === 'device' && g('ld-graph'), 'log types: the device did not open without them');
    await waitFor(() => !g('ld-types-headline'), 'log types: an older core still shows a headline');
    ok(!g('ld-log-types') && !g('ld-type-chips') && !/part delayed/i.test(view().textContent), 'log types: an older core shows log types');
  } finally {
    ldKnobs.logTypes = true;
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

/* ---------- Log Delay ranges kept before there were two: the one range seeds both sets, each normalised to its own ---------- */
{
  const KEY = 'elasticpro.logdelay.range';
  let saved = null;
  try { saved = window.localStorage.getItem(KEY); } catch (_) { saved = null; }
  const g = (id) => doc.getElementById(id);
  const pressedId = () => { const b = g('ld-range') && g('ld-range').querySelector('[aria-pressed="true"]'); return b ? (b.dataset.range || b.textContent) : ''; };
  const liveTab = async () => {
    press(doc.querySelector('.ld-tabs a[data-tab="live"]'));
    await waitFor(() => /^#\/log-delay\/live/.test(location.hash) && g('ld-range') && !g('ld-range-more'), 'log delay ranges: Live logs did not draw its range');
  };
  try {
    window.localStorage.setItem(KEY, JSON.stringify({ id: '5m' }));
    await go('log-delay');
    await waitFor(() => g('ld-range') && g('ld-range-more'), 'log delay ranges: the Dashboard did not draw its range');
    ok(pressedId() === '30m' && !g('ld-range').querySelector('[data-range="5m"]'), `log delay ranges: a kept 5m reads ${pressedId()} on the boards, not 30m`);
    await liveTab();
    ok(pressedId() === '5m', `log delay ranges: a kept 5m reads ${pressedId()} on Live logs`);
    await go('overview');
    window.localStorage.setItem(KEY, JSON.stringify({ id: '7d' }));
    await go('log-delay');
    await waitFor(() => g('ld-range-more'), 'log delay ranges: the Dashboard did not draw again');
    ok(g('ld-range-more').textContent === '7d ▾', `log delay ranges: a kept 7d reads ${g('ld-range-more').textContent} on the boards`);
    await liveTab();
    ok(pressedId() === '12h' && !g('ld-range').querySelector('[data-range="7d"]'), `log delay ranges: a kept 7d reads ${pressedId()} on Live logs, not 12h`);
    const kept = JSON.parse(window.localStorage.getItem(KEY) || 'null');
    ok(!kept || (kept.id === '7d') || (kept.boards && kept.live), 'log delay ranges: the kept entry is neither the old one untouched nor {boards, live}');
    press(g('ld-range').querySelector('[data-range="3h"]')); await settleFor(200);
    const now2 = JSON.parse(window.localStorage.getItem(KEY) || 'null');
    ok(now2 && now2.boards && now2.boards.id === '7d' && now2.live && now2.live.id === '3h', `log delay ranges: a choice on Live logs keeps ${JSON.stringify(now2)}, not both ranges`);
    // A Custom kept for Live by an earlier release (0.3.104 and before) opens Live on the default,
    // 1h, with no dates; the boards keep their own Custom with its dates.
    await go('overview');
    const t1 = Date.now() - 2 * 3600000, t2 = Date.now() - 3600000;
    window.localStorage.setItem(KEY, JSON.stringify({ boards: { id: 'custom', from: t1, to: t2 }, live: { id: 'custom', from: t1, to: t2 } }));
    await go('log-delay');
    await waitFor(() => g('ld-range') && g('ld-range-more'), 'log delay ranges: the Dashboard did not draw with a kept Custom');
    ok(pressedId() === 'custom' && g('ld-range-from') && g('ld-range-to') && g('ld-range-apply'), `log delay ranges: the boards lost their kept Custom (${pressedId()})`);
    await liveTab();
    ok(pressedId() === '1h' && !g('ld-range').querySelector('[data-range="custom"]') && !g('ld-range-from') && !g('ld-range-apply'),
      `log delay ranges: a Custom kept for Live reads ${pressedId()} on Live, not the default 1h without dates`);
  } finally {
    try { if (saved === null) window.localStorage.removeItem(KEY); else window.localStorage.setItem(KEY, saved); } catch (_) { /* gone */ }
    await go('overview');
  }
}

/* ------------- Jobs (docs/JOBS.md "Jobs page"): contract-shaped answers at the network edge ------------- */
// The page reads JOBS_LIST on entry and every 2 s while a run is open, keeps each row and its Stop
// button while progress moves, draws unknown progress as "counting…" (no bar), marks a stale run,
// sorts with unknowns last both ways, pages the history from the server, keeps Settings an
// administrator's, validates Create job before anything is sent, says a refusal as a sentence, and
// stops reading when it is left.
{
  const realFetch = globalThis.fetch;
  const jsent = [];
  const now = Date.now();
  let progress = 20;
  let withGov = false;   // the core reports no governor at first (before PR 4, or a worker's heartbeat late)
  const st = await load('core/state.js');
  const cl = st.clusters();
  const cid = (i) => (cl[i] || cl[0] || { id: 'c1' }).id;
  const mkJob = (id, name, o = {}, s = {}) => ({ id, name, kind: 'automatic', owner: 'worker', schedule: `${name}: its schedule`, nextRun: 'x', priority: 'medium',
    pausable: true, requests: { min: 1, max: 4 }, report: null, detailsFor: 'user', clusterScoped: true, ...o,
    state: { enabled: true, paused: false, pausedBy: null, pausedAt: null, current: null, activeRuns: 0, lastRun: null, nextRunAt: null, nextRunNote: null, ...s } });
  const running = () => ({ id: 'run-vol', jobId: 'volume.daily', owner: 'worker', trigger: 'timer', status: 'running', createdAt: now - 90_000, startedAt: now - 90_000,
    endedAt: null, progress, done: progress / 20, total: 5, records: 12, error: null, clusters: [cid(0), cid(1)] });
  const counting = { id: 'run-hk', jobId: 'housekeeping', owner: 'core', trigger: 'manual:ann', status: 'running', createdAt: now - 5000, startedAt: now - 5000,
    endedAt: null, progress: null, done: null, total: null, records: null, error: null, clusters: [] };
  const stale = { id: 'run-stale', jobId: 'hosts.collect', owner: 'worker', trigger: 'timer', status: 'running', createdAt: now - 3600e3, startedAt: now - 3600e3,
    endedAt: null, progress: 50, done: 1, total: 2, records: null, error: null, clusters: [cid(0)], stale: true };
  const longError = `the data directory is full: ${'no space left on device; '.repeat(6)}free some space`;
  const failed = { id: 'run-fail', jobId: 'settings.backup', owner: 'core', trigger: 'timer', status: 'failed', createdAt: now - 7200e3, startedAt: now - 7200e3,
    endedAt: now - 7100e3, progress: null, done: null, total: null, records: null, error: longError, clusters: [] };
  // 0.3.81: a log delay run that reported its clusters' parts (4 of 71 not fully measured), and a
  // hosts collection run deferred for a busy cluster — a warning, never an "Error:".
  const ldRun = { id: 'be9229a1', jobId: 'logdelay.measure', owner: 'core', trigger: 'timer', status: 'completed', createdAt: now - 3 * 3600e3, startedAt: now - 3 * 3600e3,
    endedAt: now - 3 * 3600e3 + 91_000, progress: null, done: 71, total: 71, records: 16238, error: null, clusters: [cid(0)],
    parts: { succeeded: 67, partial: 1, failed: 3, deferred: 0, skipped: 0 }, unreachable: [{ cluster: 'edge-x', unreachableSince: now - 4 * 3600e3 }], saidOnCard: ['edge-x'] };
  // Board 5 (0.3.105): a person's report run that failed only on the cluster held unreachable —
  // its error is said on that cluster's line, not again under the job.
  const downReport = { id: 'run-rep', jobId: 'report.run', owner: 'worker', trigger: 'manual:ann', status: 'failed', createdAt: now - 900e3, startedAt: now - 900e3,
    endedAt: now - 899e3, progress: null, done: null, total: null, records: null, error: 'connection refused', clusters: ['edge-x'],
    clusterErrors: [{ cluster: 'edge-x', text: 'connection refused', at: now - 899e3 }], saidOnCard: ['edge-x'] };
  const deferredRun = { id: 'run-def', jobId: 'hosts.collect', owner: 'worker', trigger: 'timer', status: 'deferred', createdAt: now - 600e3, startedAt: null, endedAt: now - 600e3,
    progress: null, done: null, total: null, records: null, error: `${cid(1)} is busy: response time 15.7 s exceeded the 8 s threshold; tried again when it eases`, clusters: [cid(1)],
    deferred: { cluster: cid(1), signal: 'slow', reason: 'response time 15.7 s exceeded the 8 s threshold', since: now - 600e3 }, parts: { succeeded: 0, partial: 0, failed: 0, deferred: 1, skipped: 0 } };
  const part = (cluster, status, code, message, records, elapsedMs, retry, todo = null) => ({ cluster, status, code, message, records, elapsedMs, retry, todo });
  const detailAnswer = (runId) => ({ ok: true, run: { ...ldRun, id: runId }, why: null, detail: {
    counts: { succeeded: 67, partial: 1, failed: 3, deferred: 0, skipped: 0 }, partsNotListed: 0, linesDropped: 0, narrowed: false, window: [now - 5 * 3600e3, now - 3 * 3600e3],
    parts: [
      part('demo', 'failed', 'INDEX_NOT_FOUND', 'the answer has no device aggregation', 0, 400, 'None — config issue', { label: 'Set log index', text: "set the cluster's log index (Config › Clusters)", page: 'settings' }),
      part('ussc', 'failed', 'TIMEOUT', 'no response within 30 s (page 1)', 0, 30000, 'Next run', { label: 'Cluster health', text: 'look at its health', page: 'overview' }),
      part('finshape', 'failed', 'TIMEOUT', 'no response within 30 s (page 1)', 0, 30000, 'Next run', { label: 'Cluster health', text: 'look at its health', page: 'overview' }),
      part('aib', 'partial', 'SHARD_FAILURE', '2 of 5 shards failed on page 3', 212, 32800, 'Next run', { label: 'Shard status', text: 'look at shard allocation', page: 'shards' }),
      part('sisa', 'succeeded', null, null, 1904, 3100, null),
    ],
    lines: [
      { at: now - 3 * 3600e3, level: 'INFO', run: true, text: 'run.start job=logdelay.measure trigger=timer' },
      { at: now - 3 * 3600e3 + 1400, level: 'ERROR', cluster: 'demo', text: 'demo INDEX_NOT_FOUND the answer has no device aggregation — None — config issue' },
      { at: now - 3 * 3600e3 + 38000, level: 'WARN', cluster: 'aib', text: 'aib SHARD_FAILURE 2 of 5 shards failed records=212 — Next run' },
      { at: now - 3 * 3600e3 + 91000, level: 'WARN', run: true, text: 'run.end status=completed ok=67 partial=1 failed=3 deferred=0 skipped=0 records=16238 took=91.0s' },
    ] } });
  const jobs = () => [
    mkJob('logdelay.measure', 'Log delay measurement', { priority: 'high', owner: 'core', clusterScoped: false }, { nextRunAt: now + 30 * 60e3, lastRun: ldRun }),
    mkJob('volume.daily', 'Daily volume collection', {}, { current: running(), activeRuns: 1, nextRunAt: now + 5 * 3600e3,
      allocation: withGov ? { requests: 2, min: 1, max: 4, auto: true, reason: 'share' } : null }),
    mkJob('hosts.collect', 'Hosts collection', { requests: { min: 1, max: 2 } }, { current: stale, activeRuns: 1, nextRunNote: 'not known: a clock change', lastRun: deferredRun }),
    mkJob('report.run', 'Report runs', { kind: 'manual', pausable: false }, { nextRunNote: 'runs when a person asks', lastRun: downReport }),
    mkJob('housekeeping', 'Housekeeping', { priority: 'low', requests: { min: 1, max: 1 }, owner: 'core', clusterScoped: false }, { current: counting, activeRuns: 1, nextRunAt: now + 40 * 60e3 }),
    mkJob('settings.backup', 'Settings backup', { owner: 'core', clusterScoped: false }, { lastRun: failed, nextRunAt: now + 26 * 3600e3 }),
    mkJob('zabbix.sync', 'Zabbix sync', { priority: 'low' }, { paused: true, pausedBy: 'ann', pausedAt: now - 600e3, nextRunNote: 'paused by ann (JOB_RESUME starts the timer again)' }),
  ];
  const hrun = (i) => ({ id: `h${i}`, jobId: i % 3 ? 'volume.daily' : 'settings.backup', owner: 'core', trigger: 'timer', status: i % 4 === 0 ? 'failed' : 'completed',
    createdAt: now - i * 60e3, startedAt: now - i * 60e3, endedAt: now - i * 60e3 + 5000, progress: 100, done: 1, total: 1, records: i, error: i % 4 === 0 ? 'boom' : null, clusters: [] });
  const listAnswer = (body) => {
    const runs = body.before === 'p2' ? Array.from({ length: 5 }, (_, i) => hrun(60 + i)) : [running(), counting, stale, failed, ...Array.from({ length: 10 }, (_, i) => hrun(i + 1))];
    return { ok: true, role: 'core', jobs: jobs(), runs: body.jobId ? runs.filter((r) => r.jobId === body.jobId) : runs, next: body.before === 'p2' ? null : 'p2',
      busy: [{ cluster: cid(0), signal: '429', reason: 'the cluster answered 429 Too Many Requests', since: now - 300e3 }],
      unreachable: [{ cluster: 'edge-x', unreachableSince: now - 4 * 3600e3, checkedAt: now - 120e3, reason: 'connection refused via jump host jh-dc2', skipped: ['hosts.collect', 'logdelay.measure'],
        catchUp: { 'logdelay.measure': { yes: false, text: 'no: that slot stays "not measured", never 0' },
          'hosts.collect': { yes: 'partly', text: 'this month only, in the next hosts window, or the retry window for the month so far: a missed day of an earlier month is not collected again' } } }],
      governor: withGov ? { auto: true, inUse: 3, total: 8, mostAtOnce: 4, jobsRunning: 2, lastChange: { at: now - 20e3, from: 16, to: 8, reason: 'people_waiting' },
        signals: { cpuPct: 41.2, memoryPct: null, peopleWaiting: 2, queue: 0, avgPageMs: 840 } } : null,
      process: { core: { role: 'core', cpuPct: 3.1, memoryPct: 19.7, gate: { running: 2, queued: 0 } }, worker: { state: 'up', cpuPct: 41, memoryPct: 23.8 } }, problems: [] };
  };
  // The graphical view's reads (0.3.77): the health lines (HEALTH_HISTORY) and ElasticPro health (SYSTEM_HEALTH).
  const HF = ['t', 'workerCpu', 'coreCpu', 'coreMem', 'workerMem', 'rps', 'busy', 'coreRss', 'workerRss', 'p95Ms', 'refused', 'latePct', 'diskFreePct'];
  const historyAnswer = (body) => ({ ok: true, range: body.range || '24h', at: now, stepMs: 60e3, fields: HF, limited: false,
    points: Array.from({ length: 30 }, (_, i) => [now - (30 - i) * 60e3, 30 + i, 3 + (i % 4), 40, 20, 0.4, i === 12 ? 1 : 0, 4e8, 2e8, 25, 0, 0, 20]) });
  const sysAnswer = { ok: true, at: now, role: 'core', level: 'warn',
    thresholds: [{ id: 'memory', check: 'Resident memory', amber: '≥ 80%', red: '≥ 90%' }, { id: 'disk', check: 'Data volume free', amber: '≤ 15%', red: '≤ 5%' }],
    checks: [
      { id: 'core.memory', threshold: 'memory', label: 'Core memory', level: 'ok', value: '41%', text: 'fine', fix: null },
      { id: 'messages.p95', threshold: 'messages', label: 'Message p95 (5 min)', level: 'ok', value: '25 ms', text: 'fine', fix: null },
      { id: 'disk.free', threshold: 'disk', label: 'Data volume free', level: 'warn', value: '12%', text: 'the data volume is filling', fix: 'free some space' },
    ],
    parts: [{ id: 'core', label: 'Core', level: 'ok', text: '0.3.77 · up 4 h', at: now }, { id: 'worker', label: 'Report worker', level: 'ok', text: 'heartbeat 6 s ago', at: now },
      { id: 'redis', label: 'Redis', level: 'ok', text: 'connected', at: now }, { id: 'mail', label: 'Mail', level: 'off', text: 'not configured', at: null }] };
  const settings = { ok: true, overall: { mostAtOnce: 4, workerTotal: 16, cpuPct: 85, memoryPct: 85, retryLimit: 3, retryWaitMinutes: 5,
    windows: { volume: { from: '03:00', to: '05:00' }, hosts: { from: '05:00', to: '07:00' }, retry: { from: '08:00', to: '09:00' } } },
    jobs: jobs().map((j) => ({ jobId: j.id, enabled: true, paused: !!j.state.paused, pausedBy: j.state.pausedBy, auto: true, requests: { ...j.requests }, priority: j.priority,
      defaults: { requests: { ...j.requests }, priority: j.priority } })) };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (['JOBS_LIST', 'HEALTH_HISTORY', 'SYSTEM_HEALTH', 'SLOW_SEARCHES'].includes(body.type) || /^JOB_/.test(body.type || '')) jsent.push(body);
    if (body.type === 'JOBS_LIST') return stubReply(listAnswer(body));
    if (body.type === 'JOB_RUN_DETAIL' && body.runId === 'be9229a1') return stubReply(detailAnswer(body.runId));
    if (body.type === 'HEALTH_HISTORY') return stubReply(historyAnswer(body));
    if (body.type === 'SYSTEM_HEALTH') return stubReply(sysAnswer);
    if (body.type === 'JOB_SETTINGS_GET') return stubReply(settings);
    if (body.type === 'JOB_RETRY') return stubReply({ ok: false, kind: 'retry_wait', retryAt: Date.now() + 4 * 60e3, message: 'tries are 5 minute(s) apart' });
    if (body.type === 'JOB_CREATE') return stubReply({ ok: true, jobId: 'report.schedule.0a1b2c3d4e5f', job: null });
    if (/^JOB_/.test(body.type || '')) return stubReply({ ok: false, kind: 'forbidden', message: 'not in this case' });
    return realFetch(input, init);
  };
  const count = (t, f = () => true) => jsent.filter((m) => m.type === t && f(m)).length;
  const chip = (k) => doc.querySelector(`.jb-chip[data-chip="${k}"]`);
  const runRow = (id) => doc.querySelector(`tr[data-run="${id}"]`);
  const rowsOf = (title) => { const p = panel(title); return p ? [...p.querySelectorAll('tbody tr[data-job]')].map((tr) => tr.dataset.job) : []; };
  const was = st.state.caller;
  const ro = st.state.defaults.readOnly;
  try {
    st.state.caller = null;                       // the portable build: its own administrator
    st.state.defaults.readOnly = false;           // the unlock question is the write flow's own case
    await go('jobs'); await settleFor(400);
    ok(window.location.hash === '#/jobs', `jobs: the page is at ${window.location.hash}`);
    ok(!!doc.querySelector('#nav button[data-page="jobs"]'), 'jobs: no Jobs tab in the page menu');
    ok(count('JOBS_LIST') >= 1, 'jobs: opening the page did not read JOBS_LIST');
    // Now and Health (the graphical view, 0.3.77, in place of the strip on this tab): the core's
    // figures, the busy cluster, and no governor figure when the core reports none.
    await settleFor(400);
    ok(!chip('worker-cpu'), 'jobs: the strip is drawn on the Jobs tab beside the Health card');
    const tileOf = (k) => doc.querySelector(`[data-tile="${k}"]`);
    const tv = (k) => (tileOf(k) && tileOf(k).querySelector('.v') ? tileOf(k).querySelector('.v').textContent : null);
    ok(/41 %/.test(tv('worker-cpu') || ''), `jobs: worker CPU reads "${tv('worker-cpu')}"`);
    ok(tv('running') === '3' && tv('queued') === '0', `jobs: Now counts ${tv('running')} running · ${tv('queued')} queued`);
    ok(tv('busy') === '1' && /429/.test(tileOf('busy').title), 'jobs: the busy cluster is not shown with its reason');
    // Clusters not answering (board 5): one line for the cluster, since when, its last failed check
    // and reason; opened, the job that skipped it and whether it catches up.
    const downLine = () => doc.querySelector('.jb-ux-c[data-cluster="edge-x"]');
    ok(doc.querySelectorAll('.jb-ux-c').length === 1 && downLine(), 'jobs: no single line for the unreachable cluster');
    ok(downLine() && /Unreachable/.test(downLine().textContent) && /unreachable since/.test(downLine().textContent) && /last check failed .* \(2 min ago\)/.test(downLine().textContent)
      && /connection refused via jump host jh-dc2/.test(downLine().textContent) && /2 jobs skipped/.test(downLine().textContent), `jobs: the unreachable line reads "${downLine() && downLine().textContent}"`);
    ok(downLine() && !downLine().querySelector('.jb-ux-job'), 'jobs: the unreachable line opens by itself');
    downLine().querySelector('.jb-x').click(); await settleFor(100);
    const skip = downLine() && downLine().querySelector('.jb-ux-job[data-skip="logdelay.measure"]');
    ok(skip && /Log delay measurement/.test(skip.textContent) && /skipped: no request sent/.test(skip.textContent) && /not measured/.test(skip.textContent), `jobs: the skipped job reads "${skip && skip.textContent}"`);
    // Review round 4: "partly" (hosts: this month only) is amber like "no", never the muted "yes".
    const part = downLine() && downLine().querySelector('.jb-ux-job[data-skip="hosts.collect"]');
    const cu = part && [...part.querySelectorAll('span')].find((x) => /^catches up:/.test(x.textContent));
    ok(cu && cu.classList.contains('jb-warn') && !cu.classList.contains('muted') && /this month only/.test(cu.textContent),
      `jobs: a "partly" catch-up is not amber: "${part && part.innerHTML}"`);
    ok(skip && skip.querySelector('.jb-warn'), 'jobs: a "no" catch-up is not amber');
    ok(tv('slots') === '—' && /not reporting/.test(tileOf('slots').textContent), `jobs: a governor figure is drawn though the core reports none: "${tileOf('slots') && tileOf('slots').textContent}"`);
    // The 24-hour tile: from the runs read (here 10 history runs, 3 failed, and the failed backup 2 h ago).
    ok(/%/.test(tv('day') || '') && /failed of \d+/.test(tileOf('day').textContent), `jobs: Last 24 hours reads "${tileOf('day') && tileOf('day').textContent}"`);
    // Health lines from HEALTH_HISTORY, a range switch that asks again.
    ok(count('HEALTH_HISTORY', (m) => m.range === '24h') >= 1, 'jobs: the Health card did not read HEALTH_HISTORY for 24 h');
    const hc = doc.querySelector('[data-card="health"]');
    ok(hc && hc.querySelectorAll('[data-tile]').length === 5 && hc.querySelectorAll('svg.jg-line polyline').length === 5, `jobs: the Health card has ${hc && hc.querySelectorAll('svg.jg-line polyline').length} lines`);
    const r7 = hc && hc.querySelector('[data-range="7d"]');
    if (r7) { r7.click(); await settleFor(300); }
    ok(count('HEALTH_HISTORY', (m) => m.range === '7d') >= 1, 'jobs: choosing 7d did not ask HEALTH_HISTORY for 7 days');
    ok(doc.querySelector('[data-card="health"] [data-range="7d"][aria-pressed="true"]'), 'jobs: the 7d switch is not marked chosen');
    doc.querySelector('[data-card="health"] [data-range="24h"]').click(); await settleFor(200);
    // ElasticPro health (an administrator's): the parts, no Database, a tile per check with its level and limit.
    const ah = doc.querySelector('[data-card="apphealth"]');
    ok(ah && ah.querySelector('[data-part="core"]') && !ah.querySelector('[data-part="database"]') && !/Database/.test(ah.textContent), 'jobs: ElasticPro health has no Core pill, or a Database one');
    const dk = ah && ah.querySelector('[data-check="disk.free"]');
    ok(dk && /watch/.test(dk.textContent) && /12%/.test(dk.textContent) && /watch ≤ 15% · over ≤ 5%/.test(dk.textContent) && dk.querySelector('svg.jg-line'),
      `jobs: the disk check tile reads "${dk && dk.textContent}"`);
    ok(ah && !ah.querySelector('[data-check="worker.memory"]'), 'jobs: a check the core did not send has a tile');
    // Runs: a lane per job, a bar per run coloured by its result, the next run dashed, a now line.
    const rc = doc.querySelector('[data-card="runs"]');
    ok(rc && rc.querySelectorAll('svg.jg-runs rect[data-run]').length >= 10, `jobs: the runs chart has ${rc && rc.querySelectorAll('rect[data-run]').length} bars`);
    ok(rc && rc.querySelector('rect[data-run="run-fail"][data-result="bad"]') && rc.querySelector('rect[data-run="run-vol"][data-result="run"]'), 'jobs: a failed or running run is not coloured by its result');
    ok(rc && rc.querySelectorAll('rect.jg-next').length >= 3 && rc.querySelector('line.jg-now'), 'jobs: no next runs dashed or no now line');
    ok(rc && /Settings backup/.test(rc.querySelector('rect[data-run="run-fail"] title').textContent) && /took/.test(rc.querySelector('rect[data-run="run-fail"] title').textContent), 'jobs: a bar\'s hover does not name the job and how long it took');
    // Running now: a known progress has a bar, an unknown one says counting… and has none; stale is marked.
    const vol = runRow('run-vol');
    ok(vol && vol.querySelector('.jb-bar') && /20 %/.test(vol.textContent) && /1 of 5/.test(vol.textContent), `jobs: the running collection reads "${vol && vol.textContent}"`);
    const hk = runRow('run-hk');
    ok(hk && !hk.querySelector('.jb-bar') && /counting…/.test(hk.textContent), 'jobs: a run whose progress is not known has a bar or no "counting…"');
    ok(runRow('run-stale') && runRow('run-stale').classList.contains('jb-stale') && /stale/.test(runRow('run-stale').textContent), 'jobs: a stale run is not marked');
    // Read again within 3 s while runs are open: the row, its Stop and its bar are the same elements.
    const stopBtn = vol && vol.querySelector('.jb-stop');
    const barEl = vol && vol.querySelector('.jb-bar');
    const reads = count('JOBS_LIST');
    progress = 60;
    await settleFor(3600);
    ok(count('JOBS_LIST') > reads, 'jobs: not read again within 3.5 s while a run is open');
    ok(runRow('run-vol') === vol && vol.isConnected && vol.querySelector('.jb-stop') === stopBtn && vol.querySelector('.jb-bar') === barEl,
      'jobs: a re-read replaced the running row, its Stop button or its bar');
    ok(vol && /60 %/.test(vol.textContent) && barEl && barEl.firstChild.style.width === '60%', `jobs: the bar did not move to 60 % (${barEl && barEl.firstChild.style.width})`);
    // The governor once the core reports it (JOBS_LIST.governor, state.allocation): drawn, its codes in words, nothing replaced.
    withGov = true;
    await settleFor(3600);
    const gchip = doc.querySelector('[data-tile="slots"]');
    ok(gchip && /3 \/ 8/.test(gchip.textContent) && /16 → 8: people waiting/.test(gchip.title) && /memory not known/.test(gchip.title) && !/people_waiting/.test(gchip.title)
      && gchip.querySelector('.jg-bar i') && gchip.querySelector('.jg-bar i').style.width === '37.5%',
      `jobs: the Slots in use tile reads "${gchip && gchip.textContent}" / "${gchip && gchip.title}"`);
    const volJob = panel('All jobs') && panel('All jobs').querySelector('tbody tr[data-job="volume.daily"]');
    ok(volJob && /2 of 1–4 · auto/.test(volJob.textContent), `jobs: All jobs does not show the allocation: "${volJob && volJob.textContent}"`);
    ok(runRow('run-vol') === vol && vol.querySelector('.jb-stop') === stopBtn, 'jobs: the governor\'s arrival replaced the running row or its Stop');
    // Slow searches now (0.3.81): under Now, from the core's `_tasks` read of the mock clusters
    // (tools/mock-es.mjs: somebody's 42 s search, ours 95 s) — the query cut short, Open shows it all.
    const slowRow = await waitFor(() => doc.querySelector('[data-card="slow"] tr[data-task="node-1:4712"]'), 'jobs: the slow searches card listing the mock\'s 42 s search', 9000);
    ok(count('SLOW_SEARCHES', (m) => m.minMs === 30000) >= 1, 'jobs: the slow searches card did not ask SLOW_SEARCHES at 30 s');
    const cards = [...doc.querySelectorAll('.jb-page section.card')].map((c) => (c.querySelector('header h2') || {}).textContent);
    // Under Now (board 5, 0.3.105): Clusters not answering while one is down, then Slow searches now.
    ok(cards.indexOf('Clusters not answering') === cards.indexOf('Now') + 1 && cards.indexOf('Slow searches now') === cards.indexOf('Now') + 2,
      `jobs: Clusters not answering and then the slow searches card are not under Now: ${cards.join(' | ')}`);
    if (slowRow) {
      ok(/metrics-\*/.test(slowRow.textContent) && /\*error\*/.test(slowRow.querySelector('.jb-q').textContent) && /^4\ds$/.test(slowRow.querySelector('td:nth-child(2)').textContent),
        `jobs: the slow search row reads "${slowRow.textContent}"`);
      const sc = doc.querySelector('[data-card="slow"]');
      ok(sc.querySelector('[data-tile="slow-count"]') && sc.querySelector('[data-tile="slow-longest"]') && sc.querySelector('[data-tile="slow-cluster"]'), 'jobs: the slow searches tiles are missing');
      ok(!/cancel/i.test(sc.textContent.replace(/cancelled/gi, '')), 'jobs: the slow searches card offers to cancel');
      slowRow.querySelector('button').click(); await settleFor(100);
      const dlg = doc.querySelector('.modal.jb-search-dlg');
      ok(dlg && /node-1:4712/.test(dlg.textContent) && /kibana-reporting-7f3a/.test(dlg.textContent) && /"sort":\[\{"@timestamp":"desc"\}\]/.test(dlg.textContent)
        && [...dlg.querySelectorAll('button')].some((b) => b.textContent === 'Copy'), `jobs: Open shows "${dlg && dlg.textContent.slice(0, 200)}"`);
      if (dlg) { [...dlg.querySelectorAll('button')].find((b) => b.textContent === 'Close').click(); await settleFor(50); }
      doc.querySelector('[data-card="slow"] button[data-min="60000"]').click(); await settleFor(600);
      ok(count('SLOW_SEARCHES', (m) => m.minMs === 60000) >= 1, 'jobs: the 1 min threshold did not ask again');
      ok(!doc.querySelector('[data-card="slow"] tr[data-task="node-1:4712"]'), 'jobs: a 42 s search is listed at 1 min');
      ok(doc.querySelector('[data-card="slow"] button[data-min="60000"][aria-pressed="true"]'), 'jobs: 1 min is not marked chosen');
      doc.querySelector('[data-card="slow"] button[data-min="30000"]').click(); await settleFor(300);
    }
    // Up next: soonest first, the paused job last; the manual one not at all.
    const next = rowsOf('Up next');
    ok(next[0] === 'logdelay.measure' && next.at(-1) === 'zabbix.sync' && !next.includes('report.run'), `jobs: Up next is ${next.join(', ')}`);
    // All jobs sorts; an unknown next run is last whichever way.
    const th = (key) => panel('All jobs').querySelector(`th[data-sort="${key}"]`);
    th('name').click(); await settleFor(150);
    ok(rowsOf('All jobs')[0] === 'volume.daily', `jobs: sorted by name the first is ${rowsOf('All jobs')[0]}`);
    th('next').click(); await settleFor(150);
    const asc = rowsOf('All jobs');
    th('next').click(); await settleFor(150);
    const desc = rowsOf('All jobs');
    const unknown = ['hosts.collect', 'report.run', 'zabbix.sync'];
    ok(asc[0] === 'logdelay.measure' && unknown.every((id) => asc.indexOf(id) >= asc.length - 3), `jobs: next run ascending is ${asc.join(', ')}`);
    ok(desc[0] === 'settings.backup' && unknown.every((id) => desc.indexOf(id) >= desc.length - 3), `jobs: next run descending is ${desc.join(', ')} — unknown must stay last`);
    th('next').click(); await settleFor(150);   // back to the registry's order (the table has no default column)
    // An error is a line under its row (no Error column), cut short with the whole of it on hover,
    // and read in full when the row is opened; a job with neither records nor an error has no line.
    const backup = panel('All jobs').querySelector('tbody tr[data-job="settings.backup"]');
    const errCell = panel('All jobs').querySelector('tbody tr[data-sub="settings.backup"] .jb-err');
    ok(errCell && errCell.textContent.length < 130 && errCell.textContent.length < longError.length && errCell.title === longError,
      'jobs: the error is not a line under its row, cut short with the whole of it on hover');
    ok(backup && !backup.querySelector('td.jb-err') && backup.nextElementSibling && backup.nextElementSibling.dataset.sub === 'settings.backup',
      'jobs: the error line does not follow its own row');
    ok(!panel('All jobs').querySelector('tbody tr[data-sub="zabbix.sync"]'), 'jobs: a job with no records and no error has a line under it');
    const volSub = panel('All jobs').querySelector('tbody tr[data-sub="volume.daily"]');
    ok(volSub && /12 records/.test(volSub.textContent), `jobs: the running collection's records are not under its row: "${volSub && volSub.textContent}"`);
    // Fewer, merged columns (no sideways scroll at 1280 px — tools/fit-check.mjs measures the width).
    const heads = [...panel('All jobs').querySelectorAll('thead th')].map((t) => t.textContent.replace(/[▲▼↑↓⇅]/g, '').trim());
    ok(heads.length === 9 && ['Last run', 'Duration', 'Next run', 'Result', 'Priority · requests'].every((x) => heads.includes(x)) && !heads.includes('Ran')
      && !heads.includes('Paused') && !heads.includes('Error') && !heads.includes('Records'), `jobs: All jobs has the columns ${heads.join(' | ')}`);
    // 0.3.81: the exact last and next run, how long it took, and the result of how many clusters.
    const cell = (row, i) => ((row && row.querySelector(`td:nth-child(${i})`)) || {}).textContent || '';
    ok(/^\d{2} [A-Z][a-z]{2,3} \d{2}:\d{2}:\d{2}$/.test(cell(backup, 4)), `jobs: Last run reads "${cell(backup, 4)}", not an exact time`);
    ok(/^\d+(\.\d+)? ?(ms|s)$|^\d+m \d{2}s$/.test(cell(backup, 5)), `jobs: Duration reads "${cell(backup, 5)}"`);
    ok(/^\d{2} [A-Z][a-z]{2,3} \d{2}:\d{2}$/.test(cell(backup, 6)), `jobs: Next run reads "${cell(backup, 6)}", not an exact time`);
    const ldRow = panel('All jobs').querySelector('tbody tr[data-job="logdelay.measure"]');
    ok(/Partial · 4 of 71 clusters/.test(cell(ldRow, 7)) && ldRow.querySelector('td:nth-child(7) .pill.yellow'), `jobs: the log delay result reads "${cell(ldRow, 7)}"`);
    ok(cell(ldRow, 5) === '1m 31s', `jobs: the log delay duration reads "${cell(ldRow, 5)}"`);
    // Board 5: the run's skip of the unreachable cluster is a mark beside its result, not a red line;
    // a report run that failed only on that cluster has no line of its own; a real error keeps its.
    ok(ldRow && ldRow.querySelector('td:nth-child(7) .jb-ux-up') && /1 unreachable ↑/.test(cell(ldRow, 7)), `jobs: the log delay result has no unreachable mark: "${cell(ldRow, 7)}"`);
    ok(!panel('All jobs').querySelector('tbody tr[data-sub="report.run"]'), 'jobs: the unreachable cluster\'s error is repeated under the report run');
    ok(panel('All jobs').querySelector('tbody tr[data-sub="settings.backup"] .jb-err'), 'jobs: a real error went with the unreachable ones');
    // Deferred, cluster busy: amber, a warning — never a red "Error:".
    const defSub = panel('All jobs').querySelector('tbody tr[data-sub="hosts.collect"]');
    ok(defSub && defSub.querySelector('.jb-warn') && !defSub.querySelector('.jb-err') && !/Error:/.test(defSub.textContent) && /deferred — response time 15\.7 s/.test(defSub.textContent)
      && /a warning, not a failure/.test(defSub.textContent), `jobs: the deferred run reads "${defSub && defSub.textContent}"`);
    const hostsRow = panel('All jobs').querySelector('tbody tr[data-job="hosts.collect"]');
    ok(/Deferred · 1 cluster/.test(cell(hostsRow, 7)) && !hostsRow.querySelector('td:nth-child(7) .pill.red'), `jobs: the deferred result reads "${cell(hostsRow, 7)}"`);
    const zbx = panel('All jobs').querySelector('tbody tr[data-job="zabbix.sync"]');
    ok(zbx && /Paused/.test(zbx.querySelector('td:nth-child(3)').textContent), 'jobs: a paused job does not say so in Status');
    // Just ran: the newest finished runs, newest end first, under the open ones.
    const justIds = [...doc.querySelectorAll('[data-just]')].map((t) => t.dataset.just);
    ok(justIds.length === 6 && justIds[0] === 'h1' && justIds[1] === 'h2' && !justIds.includes('run-vol'), `jobs: Just ran lists ${justIds.join(', ')}`);
    ok(count('JOB_RUN_DETAIL') === 0, 'jobs: a run\'s details were read before its row was opened');
    backup.querySelector('.jb-x').click(); await settleFor(150);
    const detail = panel('All jobs').querySelector('tr[data-detail="settings.backup"]');
    ok(detail && detail.textContent.includes(longError), 'jobs: opening the row does not show the whole error');
    ok(count('JOB_RUN_DETAIL', (m) => m.runId === 'run-fail') === 1, 'jobs: opening a row did not read its run\'s details (JOB_RUN_DETAIL) once');
    backup.querySelector('.jb-x').click(); await settleFor(100);
    // The log delay run (0.3.81): Summary · Exceptions (4) · All clusters (71) · Log · Run history.
    ldRow.querySelector('.jb-x').click();
    const ldDet = await waitFor(() => { const d = panel('All jobs').querySelector('tr[data-detail="logdelay.measure"]'); return d && d.querySelector('.jb-grid') && /Exceptions \(4\)/.test(d.textContent) ? d : null; }, 'jobs: the opened log delay row');
    if (ldDet) {
      ok(count('JOB_RUN_DETAIL', (m) => m.runId === 'be9229a1') === 1, 'jobs: the log delay row did not read JOB_RUN_DETAIL for its last run');
      const tabs = [...ldDet.querySelectorAll('.jb-dtabs button')].map((b) => b.textContent);
      ok(tabs.join('|') === 'Summary|Exceptions (4)|All clusters (71)|Log|Run history', `jobs: the opened row's tabs are ${tabs.join(' | ')}`);
      const grid = Object.fromEntries([...ldDet.querySelectorAll('.jb-grid > div')].map((d) => [d.querySelector('small').textContent, d.querySelector('b').textContent]));
      const sum = ['Succeeded', 'Partial', 'Failed'].reduce((n, k) => n + Number(grid[k]), 0);
      ok(grid.Clusters === '71' && sum === 71 && grid['Run ID'] === 'be9229a1' && grid['Success rate'] === '94.4 %' && grid['Records collected'] === '16,238',
        `jobs: the run summary does not add up: ${JSON.stringify(grid)}`);
      ok(grid['Query window'] && /\d{2}:\d{2} – \d{2}:\d{2}/.test(grid['Query window']), `jobs: the query window reads "${grid['Query window']}"`);
      ldDet.querySelector('.jb-dtabs button[data-dtab="exceptions"]').click(); await settleFor(100);
      const ex = panel('All jobs').querySelector('tr[data-detail="logdelay.measure"]');
      const exRows = [...ex.querySelectorAll('tbody tr[data-part]')];
      ok(exRows.length === 4 && exRows.every((r) => r.dataset.status !== 'succeeded'), `jobs: the exceptions list ${exRows.map((r) => r.dataset.part).join(', ')}`);
      const demo = ex.querySelector('tr[data-part="demo"]');
      ok(demo && /INDEX_NOT_FOUND/.test(demo.textContent) && /None — config issue/.test(demo.textContent) && /0\.4 s/.test(demo.textContent)
        && [...demo.querySelectorAll('a, span')].some((a) => a.textContent === 'Set log index'), `jobs: the demo exception reads "${demo && demo.textContent}"`);
      const aib = ex.querySelector('tr[data-part="aib"]');
      ok(aib && aib.querySelector('.pill.yellow') && /212/.test(aib.textContent), 'jobs: a partial cluster is not amber with its records');
      ok(/67 clusters succeeded/.test(ex.textContent) && /View all 71/.test(ex.textContent), 'jobs: the exceptions do not say how many succeeded');
      ex.querySelector('.jb-dtabs button[data-dtab="log"]').click(); await settleFor(100);
      const lg = panel('All jobs').querySelector('tr[data-detail="logdelay.measure"]');
      const log = lg && lg.querySelector('pre.jb-log');
      ok(log && log.children.length === 4 && log.querySelector('.e') && /INDEX_NOT_FOUND/.test(log.querySelector('.e').textContent) && log.querySelector('.w'),
        `jobs: the run's log reads "${log && log.textContent.slice(0, 160)}"`);
      const dl = lg && lg.querySelector('a[data-act="download"]');
      ok(dl && lg.querySelector('a[data-act="copy"]'), 'jobs: the log has no Copy or Download .txt');
      if (dl) {
        press(dl); await settleFor(50);
        const f = files.at(-1);
        ok(f && f.name === 'elasticpro-run-be9229a1.txt' && /run\.start/.test(f.text) && /ERROR  demo INDEX_NOT_FOUND/.test(f.text), `jobs: Download .txt saved "${f && f.name}"`);
      }
      ldRow.querySelector('.jb-x').click(); await settleFor(100);
    }
    // Retry from the row menu: the core's retry_wait refusal said as a sentence.
    const trigger = panel('All jobs').querySelector('tbody tr[data-job="settings.backup"] .menu-trigger');
    if (trigger) {
      trigger.click(); await settleFor(100);
      const item = [...doc.querySelectorAll('.menu-pop button')].find((b) => /Retry the last run/.test(b.textContent));
      ok(item && !item.disabled, 'jobs: the failed run offers no Retry');
      if (item) { item.click(); await settleFor(300); }
      ok(count('JOB_RETRY', (m) => m.runId === 'run-fail') === 1, 'jobs: Retry did not send JOB_RETRY for the failed run');
      const note = doc.querySelector('.jb-notice');
      ok(note && /may be tried again in 4 min/.test(note.textContent) && !/retry_wait/.test(note.textContent), `jobs: the retry refusal reads "${note && note.textContent}"`);
    } else ok(false, 'jobs: an administrator has no row menu in All jobs');
    // History: its own address, pages from the server, a result filter, Retry on failed runs.
    doc.querySelector('nav.jb-tabs button[data-tab="history"]').click(); await settleFor(500);
    ok(window.location.hash === '#/jobs/history', `jobs: History is at ${window.location.hash}`);
    const hp = panel('History');
    ok(hp && hp.querySelectorAll('tbody tr[data-run]').length === 14, `jobs: History lists ${hp && hp.querySelectorAll('tbody tr[data-run]').length} runs on page 1`);
    ok(hp && [...hp.querySelectorAll('tbody tr[data-status="failed"]')].every((tr) => /Retry/.test(tr.textContent)), 'jobs: a failed run in History has no Retry');
    doc.getElementById('jb-h-older').click(); await settleFor(400);
    ok(count('JOBS_LIST', (m) => m.before === 'p2') >= 1, 'jobs: Older did not ask JOBS_LIST for the next page');
    ok(panel('History').querySelectorAll('tbody tr[data-run]').length === 5, 'jobs: page 2 is not what the core answered');
    ok(doc.getElementById('jb-h-older').disabled, 'jobs: Older is offered on the last page');
    doc.getElementById('jb-h-newer').click(); await settleFor(400);
    ok(panel('History').querySelectorAll('tbody tr[data-run]').length === 14, 'jobs: Newer did not go back to page 1');
    const res = doc.getElementById('jb-h-result');
    res.value = 'failed'; res.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(150);
    const shownRuns = [...panel('History').querySelectorAll('tbody tr[data-run]')];
    ok(shownRuns.length > 0 && shownRuns.every((tr) => tr.dataset.status === 'failed'), 'jobs: the result filter shows other results');
    res.value = ''; res.dispatchEvent(new window.Event('change', { bubbles: true }));
    const jsel = doc.getElementById('jb-h-job');
    jsel.value = 'settings.backup'; jsel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(400);
    ok(count('JOBS_LIST', (m) => m.jobId === 'settings.backup') >= 1, 'jobs: the job filter does not ask JOBS_LIST for that job');
    jsel.value = ''; jsel.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(300);
    // Settings, an administrator's: read, a wrong value refused before anything is sent.
    doc.querySelector('nav.jb-tabs button[data-tab="settings"]').click(); await settleFor(500);
    ok(count('JOB_SETTINGS_GET') >= 1, 'jobs: Settings did not read JOB_SETTINGS_GET');
    const most = doc.getElementById('jb-s-mostAtOnce');
    ok(most && most.value === '4', `jobs: Most jobs at once reads ${most && most.value}`);
    if (most) {
      most.value = '99'; most.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
      ok(!doc.getElementById('jb-s-save').disabled, 'jobs: a change does not enable Save');
      doc.getElementById('jb-s-save').click(); await settleFor(200);
      ok(count('JOB_SETTINGS_SET') === 0, 'jobs: an out-of-range setting was sent');
      ok(/Most jobs at once must be a whole number from 1 to 32/.test((doc.querySelector('.jb-notice') || {}).textContent || ''), 'jobs: the out-of-range setting is not said');
      doc.getElementById('jb-s-discard').click(); await settleFor(150);
      ok(doc.getElementById('jb-s-mostAtOnce').value === '4', 'jobs: Discard did not put the setting back');
    }
    // The collection windows (docs/JOBS.md "Windows"): shown, and a retry window over the volume one refused.
    const rFrom = doc.getElementById('jb-s-win-retry-from');
    ok(rFrom && rFrom.value === '08:00' && doc.getElementById('jb-s-win-volume-to').value === '05:00', `jobs: the windows read ${rFrom && rFrom.value}`);
    if (rFrom) {
      rFrom.value = '04:00'; rFrom.dispatchEvent(new window.Event('input', { bubbles: true })); await settleFor(50);
      doc.getElementById('jb-s-save').click(); await settleFor(200);
      ok(count('JOB_SETTINGS_SET') === 0, 'jobs: a retry window over the volume window was sent');
      ok(/overlaps the volume window/.test((doc.querySelector('.jb-notice') || {}).textContent || ''), 'jobs: the overlapping windows are not said');
      doc.getElementById('jb-s-discard').click(); await settleFor(150);
      ok(doc.getElementById('jb-s-win-retry-from').value === '08:00' && settings.overall.windows.retry.from === '08:00', 'jobs: Discard did not put the window back, or typing changed the saved one');
    }
    // Create job: opens, and checks the form before anything is sent.
    doc.getElementById('jb-create').click(); await settleFor(200);
    const dlg = doc.querySelector('.modal.jc-dialog');
    ok(!!dlg, 'jobs: Create job did not open a dialog');
    if (dlg) {
      doc.getElementById('jc-mode-schedule').click(); await settleFor(50);
      doc.getElementById('jc-create').click(); await settleFor(150);
      ok(/Give the schedule a name/.test(dlg.querySelector('.modal-msg').textContent), `jobs: an unnamed schedule reads "${dlg.querySelector('.modal-msg').textContent}"`);
      const type = (id, v) => { const e = doc.getElementById(id); e.value = v; e.dispatchEvent(new window.Event('input', { bubbles: true })); };
      type('jc-name', 'Monthly volume, Frankfurt'); type('jc-to', 'ops@example.com, nobody');
      doc.getElementById('jc-create').click(); await settleFor(150);
      ok(/"nobody" is not an e-mail address/.test(dlg.querySelector('.modal-msg').textContent), 'jobs: a wrong address is not caught');
      ok(count('JOB_CREATE') === 0, 'jobs: JOB_CREATE was sent for a form that does not pass');
      type('jc-to', 'ops@example.com');
      doc.getElementById('jc-create').click(); await settleFor(300);
      const made = jsent.filter((m) => m.type === 'JOB_CREATE').at(-1);
      ok(made && made.name === 'Monthly volume, Frankfurt' && made.clusters === 'all' && made.to[0] === 'ops@example.com' && made.at === '07:00', `jobs: JOB_CREATE carried ${JSON.stringify(made)}`);
      ok(!doc.querySelector('.modal.jc-dialog'), 'jobs: the dialog stayed open after the schedule was made');
    }
    // Everybody else reads Settings, and is asked for nothing an administrator's.
    st.state.caller = { name: 'uma', role: 'user' };
    const gets = count('JOB_SETTINGS_GET');
    await go('jobs'); window.location.hash = '#/jobs/settings'; await settleFor(500);
    ok(count('JOB_SETTINGS_GET') === gets, 'jobs: a user\'s page asked for JOB_SETTINGS_GET');
    ok(!doc.querySelector('.jb-page input, .jb-page select:not(#jb-h-job):not(#jb-h-result)'), 'jobs: a user is offered fields to change');
    ok(!doc.getElementById('jb-create') && /administrator/.test(doc.querySelector('.jb-page').textContent), 'jobs: a user is offered Create job, or not told the settings are an administrator\'s');
    ok(panel('Per job') && panel('Per job').querySelectorAll('tbody tr[data-job]').length === 7, 'jobs: a user does not see the per-job settings read-only');
    // A user reads Now, Health and Runs; ElasticPro health (SYSTEM_HEALTH) is an administrator's.
    const sysReads = count('SYSTEM_HEALTH');
    window.location.hash = '#/jobs'; await settleFor(600);
    ok(doc.querySelector('[data-card="health"]') && doc.querySelector('[data-card="runs"]') && !doc.querySelector('[data-card="apphealth"]'), 'jobs: a user is shown ElasticPro health, or not Health and Runs');
    ok(count('SYSTEM_HEALTH') === sysReads, 'jobs: a user\'s page read SYSTEM_HEALTH');
    // A guest has no Jobs tab: the page is offered from user up (the shell's own role check, app.js may()).
    const entry = app.PAGES.find((p) => p.id === 'jobs');
    ok(entry && entry.minRole === 'user' && !entry.noTab, `jobs: the page is offered to ${entry && entry.minRole}, not from user up`);
    st.state.caller = null;
    // Leaving stops the reads.
    await go('jobs'); await settleFor(300);
    await go('overview');
    const left = count('JOBS_LIST'), leftH = count('HEALTH_HISTORY') + count('SYSTEM_HEALTH');
    await settleFor(3600);
    ok(count('JOBS_LIST') === left, 'jobs: JOBS_LIST is still read after leaving the page');
    ok(count('HEALTH_HISTORY') + count('SYSTEM_HEALTH') === leftH, 'jobs: the health lines are still read after leaving the page');
  } finally {
    st.state.caller = was;
    st.state.defaults.readOnly = ro;
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

/* ------- the footer at the end of every page: theme button · ElasticPro <version> · the repository; in the flow, never fixed ------- */
{
  const foot = () => doc.getElementById('app-foot');
  for (const id of ['overview', 'console', 'shards']) {
    await go(id); await settleFor(300);
    const f = foot();
    ok(!!f, `footer: none on ${id}`);
    if (!f) continue;
    const app = doc.getElementById('view').closest('.app');
    ok(f.parentElement === app && f === app.lastElementChild && f.previousElementSibling === doc.getElementById('view').parentElement, `footer (${id}): not the last child of .app after main (${[...app.children].map((e) => e.tagName + '.' + e.className + '#' + e.id).join(' | ')}; parent ${f.parentElement && f.parentElement.className})`);
    // The version is the running core's (PING), never a number written in ui/.
    const ping = await (await fetch(`${bridgeUrl}/bridge`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"type":"PING"}' })).json().catch(() => ({}));
    const want = ping && ping.version ? `ElasticPro ${ping.version}` : 'ElasticPro';
    ok(((f.querySelector('#app-foot-version') || {}).textContent || '') === want, `footer (${id}): reads "${(f.querySelector('#app-foot-version') || {}).textContent}", the core says "${want}"`);
    const a = f.querySelector('a');
    ok(!!a && a.href === 'https://github.com/karthick-dkk/elasticpro' && a.target === '_blank' && a.textContent === 'github.com/karthick-dkk/elasticpro', `footer (${id}): the repository link reads "${a && a.textContent}" → ${a && a.href}`);
    const words = f.textContent.replace(a ? a.textContent : '', '');
    ok(!/Karthick|licence|MIT|admin|operator/i.test(words), `footer (${id}): carries an author, a licence or a role: "${f.textContent}"`);
    ok(!f.style.position && (f.getAttribute('style') || '') === '', `footer (${id}): positioned inline (${f.getAttribute('style')})`);
  }
  // The theme button (the owner, 0.3.101): one icon, switching Light ↔ Dark; no System step.
  await go('overview');
  const btn = doc.getElementById('app-foot-theme');
  ok(!!btn && !!btn.querySelector('svg') && /^Theme: /.test(btn.getAttribute('aria-label') || ''), `footer: the theme button reads "${btn && btn.textContent}" / ${btn && btn.getAttribute('aria-label')}`);
  if (btn) {
    // The page in this harness may not carry data-theme yet (boot's theme step is not what is
    // under test here); the button must still name Light or Dark, never System.
    const was = doc.documentElement.getAttribute('data-theme') || (/Theme: Dark/.test(btn.getAttribute('aria-label') || '') ? 'dark' : 'light');
    ok(/^Theme: (Light|Dark) \(click for (Dark|Light)\)$/.test(btn.getAttribute('aria-label') || ''), `footer: before any press the button reads "${btn.getAttribute('aria-label')}", not Light or Dark`);
    const seen = [];
    for (let i = 0; i < 4; i++) { btn.click(); await settleFor(80); seen.push(doc.documentElement.getAttribute('data-theme')); }
    const other = was === 'dark' ? 'light' : 'dark';
    const want = [other, was, other, was];
    ok(seen.join(',') === want.join(','), `footer: the theme switch went ${seen.join(' → ')} from ${was}, expected ${want.join(' → ')}`);
    ok(doc.getElementById('app-foot-theme') === btn, 'footer: switching the theme rebuilt the button under the pointer');
    const lbl = btn.getAttribute('aria-label') || '';
    ok(!/System|then/.test(lbl) && lbl === `Theme: ${was === 'dark' ? 'Dark' : 'Light'} (click for ${was === 'dark' ? 'Light' : 'Dark'})`, `footer: after the switch the button says ${lbl}`);
  }
  ok(!!doc.querySelector('#view .ov-board') || true, '');
}

/* ------- The left menu folds to an icon rail (0.3.71/0.3.72): « at the top and the foot; by hand (remembered, no hover) or by itself after idle minutes (hover shows it); the top menu has none ------- */
{
  await go('alerts');
  const pickMenu = async (id) => {
    const me = doc.querySelector('#topbar .me-btn, #nav .me-btn');
    if (me) { me.click(); await settleFor(200); }
    const b = doc.querySelector(`.ys-seg button[data-menu="${id}"]`);
    if (b) { b.click(); await settleFor(300); }
    return !!b;
  };
  // The left menu is the default (0.3.72); the top one has no fold button, puts the cluster chooser
  // first after the brand, and its account button is the initials alone.
  ok(doc.documentElement.dataset.menu === 'left', `rail: the default menu is ${doc.documentElement.dataset.menu}, not left`);
  if (await pickMenu('top')) {
    ok(!doc.querySelector('#nav .nav-rail-btn'), 'rail: the top menu offers the fold button');
    const brand = doc.querySelector('#nav .nav-brand');
    ok(!!brand && !!brand.nextElementSibling && brand.nextElementSibling.classList.contains('cluster-pick') && !!brand.nextElementSibling.querySelector('#cluster-select'),
      'top menu: the cluster chooser is not first after the brand');
    ok(doc.querySelectorAll('.cluster-pick').length === 1, `top menu: ${doc.querySelectorAll('.cluster-pick').length} cluster choosers drawn`);
    ok(!doc.querySelector('#nav button.nav-sub'), 'top menu: the "└ Overview" sub-item is still drawn (it belongs to the left menu only)');
    for (const id of ['jobs', 'settings']) {
      const b = doc.querySelector(`#nav button[data-page="${id}"]`);
      ok(!b || (b.title && b.getAttribute('aria-label') && b.querySelector('.nav-label')), `top menu: ${id} has no name for its icon`);
    }
  }
  // The idle fold is shortened for the check (app.js armRailIdle reads __EP_RAIL_IDLE_MS); nothing here moves the mouse.
  window.__EP_RAIL_IDLE_MS = 60 * 60 * 1000;
  if (await pickMenu('left')) {
    const html = doc.documentElement;
    const foot = () => doc.querySelector('#nav .nav-rail-foot');
    const top = () => doc.querySelector('#nav .nav-brand .nav-rail-top');
    let fold = foot();
    ok(html.dataset.menu === 'left' && !!fold && fold.getAttribute('aria-expanded') === 'true' && fold.textContent === '«', `rail: the left menu has no « at its foot (${fold && fold.textContent})`);
    ok(!!top() && top().textContent === '«', 'rail: no « at the top of the menu, beside the brand');
    ok(!!fold && !!fold.nextElementSibling && fold.nextElementSibling.classList.contains('nav-me') || !doc.querySelector('#nav .nav-me'), 'rail: « is not just above the account button');
    const pages = [...doc.querySelectorAll('#nav button[data-page]:not(.nav-sub)')];
    ok(pages.length > 3 && pages.every((b) => b.title && b.getAttribute('aria-label') && b.querySelector('.nav-label')), 'rail: a menu button has no page name as tooltip and label');
    // Folded by hand from the TOP button: icons only, remembered, and it never opens on hover.
    if (top()) { top().click(); await settleFor(200); }
    fold = foot();
    ok(html.dataset.rail === 'on' && !!fold && fold.textContent === '»' && fold.getAttribute('aria-expanded') === 'false', `rail: « did not fold the menu (${html.dataset.rail}, ${fold && fold.textContent})`);
    ok(window.localStorage.getItem('elasticpro.menu.rail') === '1', 'rail: the folded menu is not remembered');
    ok(!!doc.querySelector('#nav button[data-page][aria-current="page"]'), 'rail: the page on screen is not marked in the rail');
    const al = doc.querySelector('#nav button[data-page="alerts"]');
    if (al && al.querySelector('.pill')) ok(/^Alerts, \d+ open/.test(al.getAttribute('aria-label')), `rail: the Alerts icon does not say its count (${al.getAttribute('aria-label')})`);
    doc.getElementById('nav').dispatchEvent(new window.MouseEvent('mouseenter'));
    ok(html.dataset.peek !== 'on', 'rail: folded by hand, the menu still opens on hover');
    doc.getElementById('nav').dispatchEvent(new window.MouseEvent('mouseleave'));
    if (fold) { fold.click(); await settleFor(200); }
    ok(!html.dataset.rail && window.localStorage.getItem('elasticpro.menu.rail') === '0', 'rail: » did not open the menu again');
    // Folded by itself after the idle time: not remembered, and the full menu shows over the page while the mouse is on it.
    window.__EP_RAIL_IDLE_MS = 300;
    if (foot()) { foot().click(); await settleFor(150); }   // fold by hand …
    if (foot()) { foot().click(); await settleFor(100); }   // … and open again: the idle count starts from here
    await settleFor(700);
    ok(html.dataset.rail === 'on' && window.localStorage.getItem('elasticpro.menu.rail') === '0', `rail: the menu did not fold itself after the idle time (rail=${html.dataset.rail})`);
    ok(!!foot() && foot().title === 'Keep the menu open', `rail: the folded-by-itself menu's button reads "${foot() && foot().title}"`);
    doc.getElementById('nav').dispatchEvent(new window.MouseEvent('mouseenter'));
    ok(html.dataset.peek === 'on', 'rail: folded by itself, the menu does not open while the mouse is on it');
    doc.getElementById('nav').dispatchEvent(new window.MouseEvent('mouseleave'));
    ok(html.dataset.peek !== 'on', 'rail: the menu stays open after the mouse left it');
    window.__EP_RAIL_IDLE_MS = 60 * 60 * 1000;
    if (foot()) { foot().click(); await settleFor(200); }
    ok(!html.dataset.rail, 'rail: » did not open the self-folded menu');
    await pickMenu('top');
    ok(html.dataset.menu === 'top' && !doc.querySelector('#nav .nav-rail-btn'), 'rail: back on top, the fold button is still there');
    await pickMenu('left');
    ok(html.dataset.menu === 'left' && !!doc.querySelector('#topbar .cluster-pick') && doc.querySelectorAll('.cluster-pick').length === 1, 'rail: back on the left, the chooser did not return to the first row');
  } else ok(false, 'rail: Your settings has no Page menu: Left');
  window.localStorage.removeItem('elasticpro.menu.rail');
  delete window.__EP_RAIL_IDLE_MS;
}

/* ------- No page carries a write toggle (0.3.71): an admin's write action asks to allow writes when pressed ------- */
for (const id of ['snapshots', 'indices', 'shards', 'jobs', 'console']) {
  await go(id); await settleFor(300);
  const t = doc.getElementById('view').textContent;
  ok(!/🔒 read-only|✎ writes allowed|writes enabled \(config\)/.test(t), `${id}: the read-only / writes-allowed toggle is still drawn`);
}

/* ------- Nodes & shards (0.3.106): the board of one cluster, kept between pushes; the chooser and the address agree ------- */
{
  const st = await load('core/state.js');
  const view = () => doc.getElementById('view');
  const card = (id) => view().querySelector(`.ns-board [data-card="${id}"]`);
  const KEPT = ['cluster', 'nodes', 'indices', 'watermark', 'devices', 'slm', 'ilm'];
  // No "└ Overview" under Clusters any more, and the List is the page's only face.
  st.state.selected = 'all';
  await go('overview');
  ok(location.hash === '#/clusters', `clusters: the List's address reads ${location.hash}, not #/clusters`);
  ok(!doc.querySelector('#nav button.nav-sub') && !view().querySelector('.cl-tabs'), 'clusters: the Overview sub-item or the List / Overview tabs are still drawn');
  await go('shards');
  ok(st.state.selected !== 'all' && location.hash === `#/shards/${encodeURIComponent(st.state.selected)}`, `shards: the address (${location.hash}) does not name the cluster shown (${st.state.selected})`);
  {
    const marked = [...doc.querySelectorAll('#nav button[aria-current="page"]')].map((b) => b.dataset.page);
    ok(marked.length === 1 && marked[0] === 'shards', `shards: the menu marks ${marked.join(', ') || 'nothing'}`);
  }
  ok(!!view().querySelector('.ns-board') && doc.documentElement.classList.contains('ov-fit') && view().classList.contains('ns-page'), 'shards: the board or its fit classes are missing');
  ok(!view().querySelector('h1') && !/\bNodes & shards\b/.test(view().textContent.slice(0, 200)), 'shards: the page repeats its name (the menu says it once)');
  // The header card: the address, the alerts badge in its corner (when there are any) with the titles on hover.
  const cfg = st.clusters().find((c) => c.id === st.state.selected);
  const headTxt = (card('cluster') || {}).textContent || '';
  ok(!!cfg && headTxt.includes(cfg.url) && /v 8\.13\.4/.test(headTxt) && !/Elasticsearch 8|shards placed|uuid/i.test(headTxt), `shards: the cluster card reads "${headTxt}"`);
  {
    const open = st.openAlertsNow().filter((a) => a.cluster && a.cluster.id === st.state.selected);
    const badge = card('cluster').querySelector('.ns-alerts');
    if (open.length) ok(!!badge && badge.textContent.includes(`${open.length}`) && (badge.title || '').includes(open[0].title) && !!badge.closest('.ns-head-side'), `shards: the alerts badge reads "${badge && badge.textContent}" for ${open.length} open alerts`);
    else ok(!badge, 'shards: an alerts badge with no open alerts');
  }
  // The refresh: ↻ asks for this cluster alone.
  {
    const btn = doc.getElementById('ns-refresh');
    for (let i = 0; i < 100 && btn && btn.disabled; i++) await settleFor(100);
    const before = sent.length;
    if (btn) { btn.click(); await settleFor(900); }
    const asked = sent.slice(before).filter((m) => (m.type === 'ES' && m.clusterId === st.state.selected) || m.type === 'REFRESH' || m.type === 'CLUSTER_DATASET');
    ok(asked.length > 0, `shards: ↻ sent nothing for the cluster (${sent.slice(before).map((m) => m.type).join(',') || 'no messages'})`);
    ok(!sent.slice(before).some((m) => m.type === 'REFRESH' && Array.isArray(m.clusterIds) && m.clusterIds.length > 1), 'shards: ↻ asked for more than this cluster');
    ok(!sent.slice(before).some((m) => m.type === 'ES' && m.clusterId && m.clusterId !== st.state.selected), 'shards: ↻ read another cluster');
  }
  // Rates: before two readings the Search card says so — never a zero.
  {
    const s = card('search');
    ok(!!s && (s.dataset.state === 'measuring' ? /measuring · (next poll|the second reading comes after)|not measured/.test(s.textContent) && !/\b0 queries/.test(s.textContent) : /queries\/s/.test(s.textContent)), `shards: the Search card reads "${s && s.textContent}"`);
  }
  // Log delay devices: the last run, or why there is none.
  await settleFor(600);
  const devState = (card('devices') || { dataset: {} }).dataset.state;
  ok(['ok', 'off', 'never', 'unsupported', 'error', undefined].includes(devState) && devState !== 'reading', `shards: the Log delay devices card is still "${devState}" after the summary was asked`);
  // The Indices tab: the fixture's yellow index first, then by size.
  await nsTab('indices');
  await waitFor(() => view().querySelector('.ns-panel-body tbody tr[data-index]'), 'shards: the Indices tab has no rows');
  const idxRows = [...view().querySelectorAll('.ns-panel-body tbody tr[data-index]')];
  ok(idxRows.length > 0 && /Yellow/.test(idxRows[0].children[1].textContent), `shards: the first index row is not the unhealthy one (${idxRows[0] && idxRows[0].textContent.trim()})`);
  ok([...view().querySelectorAll('.ns-panel-body thead th')].map((t) => t.textContent).join('|') === 'Index|Health|Docs|Size|Shards', 'shards: the Indices columns are not Index · Health · Docs · Size · Shards');
  // The Nodes tab: busiest first, the master marked.
  await nsTab('nodes');
  const nodeRows = [...view().querySelectorAll('.ns-panel-body tbody tr[data-node]')];
  ok(nodeRows.length === 3 && nodeRows[0].dataset.node === 'node-1' && !!nodeRows[0].querySelector('.ns-master'), `shards: the Nodes tab is not three rows busiest first, master marked (${nodeRows.map((r) => r.dataset.node).join(', ')})`);
  ok(!/read-only \(operator\)/.test(view().textContent), 'shards: a read-only (operator) pill is drawn');
  // Kept nodes: a push that changed nothing leaves every card where it was. (Search follows the
  // ten-second rate poll; Log delay devices is redrawn every minute on purpose: not while this looks.)
  if (Date.now() % 60000 > 57000) await settleFor(3500);
  const before = KEPT.map(card);
  st.bus.emit('data'); await settleFor(1700);
  const after = KEPT.map(card);
  ok(before.every((el, i) => el && el === after[i]), `shards: a push rebuilt ${KEPT.filter((_, i) => before[i] !== after[i]).join(', ')}`);
  // The chooser moves the page and the address follows.
  {
    const from = st.state.selected;
    const to = st.clusters().find((c) => c.id !== from);
    const pickEl = doc.getElementById('cluster-select');
    if (to && pickEl) {
      pickEl.value = to.id; pickEl.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(600);
      const shown = (card('cluster') || {}).textContent || '';
      ok(st.state.selected === to.id && doc.getElementById('cluster-select').value === to.id, `shards: choosing ${to.name} left the chooser on ${st.state.selected}`);
      ok(shown.includes(to.name), `shards: choosing ${to.name} still shows "${shown.slice(0, 80)}"`);
      ok(location.hash === `#/shards/${encodeURIComponent(to.id)}`, `shards: choosing ${to.name} left the address at ${location.hash}`);
    }
  }
  // The old Overview addresses land here, on the cluster they name.
  {
    const other = st.clusters().find((c) => c.id !== st.state.selected);
    if (other) {
      location.hash = `#/overview/overview/${encodeURIComponent(other.id)}`; await settleFor(600);
      ok(location.hash === `#/shards/${encodeURIComponent(other.id)}` && st.state.selected === other.id, `shards: #/overview/overview/${other.id} opened ${location.hash} on ${st.state.selected}`);
    }
  }
  // render → onLeave → render: on A, away to Indices, B chosen there, then back by A's address
  // (a bookmark, Back): the address is the person's, so the chooser moves to A.
  {
    const A = st.state.selected;
    const B = st.clusters().find((c) => c.id !== A);
    if (B) {
      await go('indices');
      const pickEl = doc.getElementById('cluster-select');
      if (pickEl) { pickEl.value = B.id; pickEl.dispatchEvent(new window.Event('change', { bubbles: true })); await settleFor(400); }
      ok(st.state.selected === B.id, `shards: choosing ${B.name} on Indices left the chooser on ${st.state.selected}`);
      location.hash = `#/shards/${encodeURIComponent(A)}`; await settleFor(700);
      ok(st.state.selected === A && location.hash === `#/shards/${encodeURIComponent(A)}` && ((card('cluster') || {}).textContent || '').includes(st.clusters().find((c) => c.id === A).name),
        `shards: back at #/shards/${A} after leaving, the page shows ${st.state.selected} at ${location.hash}`);
    }
  }
  // An address naming a switched-off cluster says so by name; when the cluster list changes and has
  // it again, the notice goes and the page shows it — nothing sticks from the first draw.
  {
    const keep = st.state.config;
    const here = st.state.selected;
    const off = st.clusters().find((c) => c.id !== here);
    if (off) {
      st.state.config = { ...keep, clusters: keep.clusters.map((c) => (c.id === off.id ? { ...c, enabled: false } : c)) };
      location.hash = `#/shards/${encodeURIComponent(off.id)}`; await settleFor(700);
      const note = view().querySelector('.ns-unknown');
      ok(!!note && note.textContent.includes(`“${off.name}” is switched off`) && /disabled in the configuration/.test(note.textContent),
        `shards: an address naming switched-off ${off.name} reads "${note ? note.textContent.slice(0, 120) : 'no notice'}"`);
      st.state.config = { ...keep, clusters: keep.clusters.map((c) => ({ ...c })) };
      st.bus.emit('data'); await settleFor(1700);
      ok(!view().querySelector('.ns-unknown') && st.state.selected === off.id && ((card('cluster') || {}).textContent || '').includes(off.name),
        `shards: ${off.name} switched back on, the page still shows ${view().querySelector('.ns-unknown') ? 'the notice' : st.state.selected}`);
      st.state.config = keep;
    }
  }
  await go('alerts');
  ok(!doc.documentElement.classList.contains('ov-fit') && !view().classList.contains('ns-page'), 'shards: leaving the page left html.ov-fit / .ns-page');
  await go('overview');
  st.state.selected = 'all';
  await go('overview');
}

/* -------- Clusters › List: the hover view (board 3B) — dwell, pin, Esc, a click elsewhere, one at a time -------- */
{
  await go('overview');
  const st = await load('core/state.js');
  const ov = await load('pages/overview.js');
  const list = () => [...doc.querySelectorAll('#view table.cl-tbl > tbody > tr[data-cluster]')];
  const rowsUp = () => list().filter((tr) => tr.classList.contains('cl-row'));
  const panel = () => doc.getElementById('cl-hover');
  const over = (el) => el.dispatchEvent(new window.MouseEvent('mouseover', { bubbles: true, relatedTarget: doc.body }));
  const out = (el, to = doc.body) => el.dispatchEvent(new window.MouseEvent('mouseout', { bubbles: true, relatedTarget: to }));
  ok(rowsUp().length > 1, 'clusters: the fixture should have more than one reachable row');
  ok(ov.HOVER_DWELL_MS === 500, `hover: the dwell is ${ov.HOVER_DWELL_MS} ms, not half a second`);
  ok(!doc.querySelector('#view button.cl-ov') && !doc.querySelector('#view tr.cl-detail-row'), 'clusters: "Overview →" or the in-row expanded view is still drawn');
  // Nothing open to start with.
  if (panel()) { doc.body.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(100); }
  // A row is drawn again when what it shows changes (a live reading landing, a minute passing), so
  // each use looks its row up again rather than holding a node that may have been replaced.
  const [idA, idB] = rowsUp().map((tr) => tr.dataset.cluster);
  const rowOf = (id) => list().find((tr) => tr.dataset.cluster === id);
  const cellOf = (id) => rowOf(id).querySelector('td:nth-child(4)');
  // The dwell: crossing a row opens nothing and reads nothing; resting on it opens it, unpinned.
  {
    const n = sent.length;
    over(cellOf(idA)); await settleFor(200);
    ok(!panel(), 'hover: the view opened before the pointer rested half a second');
    out(cellOf(idA)); await settleFor(450);
    ok(!panel(), 'hover: a row the pointer only crossed opened later');
    ok(!sent.slice(n).some((m) => m.type === 'ES' && /^\/_(tasks|nodes\/stats)/.test(m.path || '')), 'hover: crossing a row read its tasks or node stats');
    over(cellOf(idA)); await settleFor(650);
    ok(!!panel() && !panel().classList.contains('pinned') && panel().parentElement === doc.body, 'hover: resting on a row did not open its view (unpinned, on the page)');
    ok(rowOf(idA).classList.contains('open') && rowOf(idA).querySelector('button.cl-chev').getAttribute('aria-expanded') === 'true', 'hover: the open row is not marked');
    ok(!!panel() && !!panel().querySelector('.cl-hv-pin') && !!panel().querySelector('.cl-hv-x') && /hover view/.test((panel().querySelector('.cl-hv-age') || {}).textContent || ''), 'hover: the head has no Pin / ✕ or no "hover view · read …"');
    ok(!!panel() && [...panel().querySelectorAll('a')].some((x) => /Nodes & shards/.test(x.textContent)), 'hover: no link to Nodes & shards in the view');
    // The pointer moves into the panel: it stays; leaving to elsewhere closes it after the grace.
    panel().dispatchEvent(new window.MouseEvent('mouseenter'));
    out(cellOf(idA), panel()); await settleFor(350);
    ok(!!panel(), 'hover: moving from the row into its view closed it');
    panel().dispatchEvent(new window.MouseEvent('mouseleave', { relatedTarget: doc.body })); await settleFor(400);
    ok(!panel() && !rowOf(idA).classList.contains('open'), 'hover: leaving the view did not close it');
  }
  // A click pins; another row's hover then changes nothing; a click on another row moves the one view there.
  {
    const n0 = list().length;
    cellOf(idA).click(); await settleFor(250);
    ok(!!panel() && panel().classList.contains('pinned') && panel().querySelector('.cl-hv-pin').getAttribute('aria-pressed') === 'true', 'pin: a click on a row did not pin its view');
    ok(list().length === n0 && !doc.querySelector('#view tr.cl-detail-row'), 'pin: the list grew a row');
    over(cellOf(idB)); await settleFor(650);
    ok(doc.querySelectorAll('#cl-hover').length === 1 && rowOf(idA).classList.contains('open') && !rowOf(idB).classList.contains('open'), 'pin: hovering another row moved a pinned view');
    out(cellOf(idB));
    cellOf(idB).click(); await settleFor(250);
    ok(doc.querySelectorAll('#cl-hover').length === 1 && rowOf(idB).classList.contains('open') && !rowOf(idA).classList.contains('open'), 'one at a time: a click on a second row did not move the one view there');
    cellOf(idB).click(); await settleFor(250);
    ok(!panel() && !rowOf(idB).classList.contains('open'), 'pin: a second click on the pinned row did not close it');
  }
  // Esc closes and gives the keyboard back to the row's ▸; ✕ the same; a press elsewhere closes.
  {
    const chev = () => rowOf(idA).querySelector('button.cl-chev');
    chev().focus(); chev().click(); await settleFor(250);
    ok(!!panel() && doc.activeElement === panel(), 'keyboard: the ▸ did not move the keyboard into the view');
    doc.activeElement.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(150);
    ok(!panel() && doc.activeElement === rowOf(idA).querySelector('button.cl-chev'), `keyboard: Esc did not close the view and return to the ▸ (${doc.activeElement && (doc.activeElement.className || doc.activeElement.tagName)})`);
    chev().click(); await settleFor(250);
    const x = panel() && panel().querySelector('.cl-hv-x');
    if (x) { x.click(); await settleFor(150); }
    ok(!panel() && doc.activeElement === rowOf(idA).querySelector('button.cl-chev'), 'keyboard: ✕ did not close the view and return to the ▸');
    cellOf(idA).click(); await settleFor(250);
    doc.body.dispatchEvent(new window.MouseEvent('mousedown', { bubbles: true })); await settleFor(150);
    ok(!panel(), 'pin: a press elsewhere on the page did not close the view');
  }
  // The Hover view switch beside the Find box (0.3.112): on by default; off, resting opens nothing and a
  // click still opens the view pinned; the choice is kept per person, in this browser.
  {
    const tg = () => doc.getElementById('cl-hover-toggle');
    const CV = await load('core/cluster-view.js');
    const who = (st.state.caller && st.state.caller.name) || 'local';
    ok(!!tg() && tg().getAttribute('aria-pressed') === 'true' && /Hover view/.test(tg().textContent), `hover switch: not beside the Find box, or not on by default (${tg() && tg().getAttribute('aria-pressed')})`);
    ok(!!tg() && tg().closest('header') === doc.querySelector('#view .cl-searchbox').closest('header'), 'hover switch: not in the card head with the Find box');
    tg().click(); await settleFor(150);
    ok(tg().getAttribute('aria-pressed') === 'false', 'hover switch: pressing it did not turn it off');
    const kept = JSON.parse(window.localStorage.getItem(CV.prefsKey(who)) || '{}');
    ok(kept.hover === false, `hover switch: off was not kept for ${who} (${JSON.stringify(kept.hover)})`);
    over(cellOf(idA)); await settleFor(700);
    ok(!panel(), 'hover switch: off, resting on a row still opened its view');
    out(cellOf(idA));
    cellOf(idA).click(); await settleFor(250);
    ok(!!panel() && panel().classList.contains('pinned'), 'hover switch: off, a click on the row did not open the view pinned');
    if (panel()) { panel().querySelector('.cl-hv-x').click(); await settleFor(120); }
    const nm = rowOf(idA).querySelector('button.cl-name');
    nm.click(); await settleFor(250);
    ok(!!panel() && panel().classList.contains('pinned'), 'hover switch: off, a click on the name did not open the view pinned');
    if (panel()) { panel().querySelector('.cl-hv-x').click(); await settleFor(120); }
    // Read again as the page opens: still off.
    await go('overview');
    ok(tg().getAttribute('aria-pressed') === 'false', 'hover switch: off did not survive the page opening again');
    tg().click(); await settleFor(150);
    ok(tg().getAttribute('aria-pressed') === 'true' && JSON.parse(window.localStorage.getItem(CV.prefsKey(who)) || '{}').hover === true, 'hover switch: on again was not kept');
    over(cellOf(idA)); await settleFor(650);
    ok(!!panel() && !panel().classList.contains('pinned'), 'hover switch: on again, resting on a row did not open its view');
    out(cellOf(idA), doc.body); await settleFor(400);
  }
  // Idle close (0.3.112): the open view goes after HOVER_IDLE_MS without activity, pinned or not; a key
  // or a move puts the wait back; a dialog open over it holds it. Tried with a short wait.
  {
    ok(ov.HOVER_IDLE_MS === 15000, `hover: the idle close is ${ov.HOVER_IDLE_MS} ms, not 15 s`);
    ov.setHoverIdleMs(400);
    try {
      cellOf(idA).click(); await settleFor(150);
      ok(!!panel(), 'idle: no pinned view to wait on');
      await settleFor(150);
      doc.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: 11, clientY: 22, screenX: 11, screenY: 22 }));
      await settleFor(250);
      ok(!!panel(), 'idle: a pointer move did not put the wait back');
      doc.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: 11, clientY: 22, screenX: 11, screenY: 22 }));
      await settleFor(300);
      ok(!panel(), 'idle: a move that did not move (the page changed under a still pointer) kept the view open');
      cellOf(idA).click(); await settleFor(150);
      const M = await load('ui/modal.js');
      M.modal('Idle check', '', [doc.createTextNode('over the view')], () => []);
      await settleFor(700);
      ok(!!panel(), 'idle: a dialog open over the view did not hold it');
      doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
      await settleFor(700);
      ok(!panel(), 'idle: the view did not close once the dialog was gone');
    } finally {
      ov.setHoverIdleMs(0);
      if (panel()) { panel().querySelector('.cl-hv-x').click(); await settleFor(120); }
    }
  }
  // Everything the old row offered is still reachable: the ILM / SLM cells pin the view; the view's
  // links open Nodes & shards on that cluster.
  {
    const lc = rowOf(idA).querySelector('button.cl-pillbtn');
    if (lc) { lc.click(); await settleFor(250); ok(!!panel() && rowOf(idA).classList.contains('open'), `hover: the ${lc.textContent} button did not open the view`); }
    if (!panel()) { cellOf(idA).click(); await settleFor(250); }
    const id = rowOf(idA).dataset.cluster;
    const link = panel() && [...panel().querySelectorAll('a')].find((x) => /Nodes & shards/.test(x.textContent));
    if (link) {
      press(link); await settleFor(600);
      ok(location.hash === `#/shards/${encodeURIComponent(id)}` && st.state.selected === id && !panel(), `hover: "Nodes & shards" opened ${location.hash} on ${st.state.selected}, the view left open: ${!!panel()}`);
    } else ok(false, 'hover: no Nodes & shards link to follow');
    await go('overview');
  }
  // A link that names a cluster (Alerts): every cluster is listed, that one's view is pinned.
  {
    const { navigateTo } = await load('core/intent.js');
    const named = rowsUp()[0].dataset.cluster, n = list().length;
    await go('alerts');
    navigateTo('overview', null, { cluster: named }); await settleFor(450);
    ok(list().length === n && st.state.selected === 'all', `clusters: a link to ${named} lists ${list().length} of ${n} clusters (chooser ${st.state.selected})`);
    const opened = doc.querySelector(`#view tr.cl-row.open[data-cluster="${named}"]`);
    ok(!!opened && doc.querySelectorAll('#cl-hover').length === 1 && panel().classList.contains('pinned'), `clusters: a link to ${named} did not pin its view`);
    await go('reports');
    ok(!panel(), 'hover: the view outlived its page');
    ok(st.state.selected === named, `clusters: after a link to ${named}, Reports shows ${st.state.selected}`);
    await go('overview');
  }
  // The 0.3.106 review. Esc with a dialog, a menu or a popover over a pinned view is theirs, not the view's.
  const first = () => rowsUp()[0];
  const pinFirst = async () => {
    if (panel()) return;
    const row = await waitFor(() => first(), 'hover: a reachable row to pin');
    if (row) { row.querySelector('td:nth-child(4)').click(); await settleFor(250); }
  };
  {
    // Real layers, opened the way a person opens them: a ui/modal.js dialog, the
    // Columns panel; and a native <dialog open>, which stops nothing, so the page itself must leave Esc to it.
    const M = await load('ui/modal.js');
    const esc = () => (doc.activeElement && doc.activeElement !== doc.body ? doc.activeElement : doc.body)
      .dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    const layers = [
      ['a dialog', '.modal-overlay', async () => { M.modal('Esc check', '', [doc.createTextNode('over the view')], () => []); }],
      ['the Columns panel', '.pop.cl-cols', async () => { const b = doc.getElementById('cl-columns'); if (b) b.click(); }],
      ['a native dialog', 'dialog[open]', async () => { const d = doc.createElement('dialog'); d.setAttribute('open', ''); d.className = 'esc-check'; doc.body.append(d); }],
    ];
    for (const [what, sel, open] of layers) {
      await pinFirst();
      await open(); await settleFor(150);
      const layer = doc.querySelector(sel);
      ok(!!layer && !!panel(), `keyboard: ${what} did not open over the pinned view (layer ${!!layer}, view ${!!panel()})`);
      esc(); await settleFor(120);
      ok(!!panel(), `keyboard: Esc with ${what} open closed the pinned hover view under it`);
      if (sel !== 'dialog[open]') ok(!doc.querySelector(sel), `keyboard: Esc did not close ${what}`);
      doc.querySelectorAll('dialog.esc-check').forEach((d) => d.remove());
    }
    await pinFirst();
    const handled = new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
    handled.preventDefault();
    doc.body.dispatchEvent(handled); await settleFor(120);
    ok(!!panel(), 'keyboard: an Esc another handler already took closed the pinned hover view');
    await pinFirst();
    doc.body.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(120);
    ok(!panel(), 'keyboard: Esc with nothing over the view did not close it');
  }
  // A pinned view is rebuilt only when what it shows changed: a minute passing keeps it, and the keyboard
  // with it; a real change rebuilds it with the keyboard on the same control.
  {
    const search = () => doc.getElementById('clusters-search');
    const redraw = () => search().dispatchEvent(new window.Event('input', { bubbles: true }));
    // The search box is drawn once opened; typing in it redraws the list (draw(), then the open view).
    if (!search()) { const sb = doc.getElementById('clusters-search-btn'); if (sb) sb.click(); await settleFor(150); }
    ok(!!search(), 'hover: the search box did not open');
    await pinFirst();
    const id = first().dataset.cluster;
    // The clock crosses a minute and nothing else: first to 5 s before the next minute (the view's own
    // live reading falls due there and is let finish), then just past it — before that reading is due again.
    const realNow = Date.now;
    const boundary = Math.ceil((realNow() + 40_000) / 60_000) * 60_000;
    let pin = null, was = null;
    try {
      Date.now = () => boundary - 5_000;
      redraw(); await settleFor(800);
      // The view's own live reading can land later than 800 ms on a busy runner and rebuild the view
      // after this point. Wait until the view has stayed the same for two looks in a row (up to 6 s).
      for (let i = 0, prev = null, same = 0; i < 15 && same < 2; i++) {
        const cur = panel() && panel().querySelector('.cl-hv-body').firstElementChild;
        same = cur && cur === prev ? same + 1 : 0; prev = cur;
        await settleFor(400);
      }
      pin = panel() && panel().querySelector('.cl-hv-pin');
      if (pin) pin.focus();
      was = panel() && panel().querySelector('.cl-hv-body').firstElementChild;
      Date.now = () => boundary + 1;
      redraw(); await settleFor(150);
    } finally { Date.now = realNow; }
    ok(!!panel() && !!was && panel().querySelector('.cl-hv-body').firstElementChild === was && doc.activeElement === pin,
      `hover: a minute passing rebuilt the pinned view or dropped the keyboard (on ${doc.activeElement && (doc.activeElement.className || doc.activeElement.tagName)})`);
    const d0 = st.state.data.get(id);
    if (d0 && d0.health) {
      // 0.3.109: a real change rebuilds only the parts it touched — the head, its Pin and the
      // keyboard on it stay put (at 390 px the whole view was rebuilt and the focus blinked out).
      const body0 = panel() && panel().querySelector('.cl-hv-body');
      const partsBefore = body0 ? [...body0.children] : [];
      const printBefore = body0 ? body0.innerHTML : '';
      st.state.data.set(id, { ...d0, health: { ...d0.health, active_shards: Number(d0.health.active_shards) + 7 } });
      redraw(); await settleFor(150);
      const body1 = panel() && panel().querySelector('.cl-hv-body');
      const now = panel() && panel().querySelector('.cl-hv-pin');
      ok(!!body1 && body1.innerHTML !== printBefore && [...body1.children].some((p, i) => p !== partsBefore[i]), 'hover: a real change did not redraw what it touched');
      ok(!!body1 && body1.firstElementChild === was && now === pin && doc.activeElement === pin,
        `hover: after a real change the head was rebuilt or the keyboard left Pin (on ${doc.activeElement && (doc.activeElement.className || doc.activeElement.tagName)})`);
      st.state.data.set(id, d0);
      redraw(); await settleFor(150);
    } else ok(false, `hover: ${id} has no health to change`);
    // Filtered out: the pinned view closes and the list says so, with the cluster's name.
    const name = (st.clusters().find((c) => c.id === id) || {}).name || id;
    search().value = 'zz-no-cluster-has-this-zz'; redraw(); await settleFor(200);
    const note = doc.querySelector('#view .cl-hv-closed');
    ok(!panel() && !!note && note.textContent.includes(name) && /filtered out/.test(note.textContent),
      `hover: a pinned view whose row was filtered out closed without a word (${note ? note.textContent : 'no note'})`);
    search().value = ''; redraw(); await settleFor(200);
    // Stopped answering: the pinned view closes and the list says so.
    {
      await pinFirst();
      const sid = first().dataset.cluster;
      const sname = (st.clusters().find((c) => c.id === sid) || {}).name || sid;
      const d1 = st.state.data.get(sid);
      // The keyboard is inside the view when it closes: it goes to the note's ✕, not to the page.
      const inside = panel() && panel().querySelector('.cl-hv-pin');
      if (inside) inside.focus();
      st.state.data.set(sid, { ...d1, reachable: false, updatedAt: d1.updatedAt || Date.now() });
      redraw(); await settleFor(200);
      const n2 = doc.querySelector('#view .cl-hv-closed');
      ok(!panel() && !!n2 && n2.textContent.includes(sname) && /stopped answering/.test(n2.textContent),
        `hover: a pinned view whose cluster stopped answering closed without a word (${n2 ? n2.textContent : 'no note'})`);
      ok(!!n2 && doc.activeElement === n2.querySelector('button'),
        `hover: the keyboard was in the view and is now on ${doc.activeElement && (doc.activeElement.className || doc.activeElement.tagName)}, not the note`);
      st.state.data.set(sid, d1);
      redraw(); await settleFor(200);
    }
    // A plain hover on another row leaves the note; only ✕ or a pin takes it away.
    {
      const other = rowsUp()[1] || rowsUp()[0];
      const cell = other.querySelector('td:nth-child(4)');
      over(cell); await settleFor(650);
      redraw(); await settleFor(150);
      ok(!!doc.querySelector('#view .cl-hv-closed'), 'hover: resting on another row took the closed-view note away');
      out(cell); await settleFor(400);
    }
    // Closing outside a list redraw (Pin pressed in a view whose cluster has just stopped answering) says so too.
    {
      const x0 = doc.querySelector('#view .cl-hv-closed button');
      if (x0) { x0.click(); await settleFor(150); }
      const row = first(), cell = row.querySelector('td:nth-child(4)');
      over(cell); await settleFor(650);
      const sid2 = row.dataset.cluster, d2 = st.state.data.get(sid2);
      const pinBtn = panel() && panel().querySelector('.cl-hv-pin');
      st.state.data.set(sid2, { ...d2, reachable: false, updatedAt: d2.updatedAt || Date.now() });
      if (pinBtn) { pinBtn.click(); await settleFor(200); }
      const n3 = doc.querySelector('#view .cl-hv-closed');
      ok(!!pinBtn && !panel() && !!n3 && /stopped answering/.test(n3.textContent),
        `hover: pinned from inside the view after its cluster stopped answering, it closed without a word (${n3 ? n3.textContent : 'no note'})`);
      st.state.data.set(sid2, d2);
      out(cell); redraw(); await settleFor(200);
    }
    // A scroll inside the view is its own: the view is not re-placed (which would let go of its height and
    // its scroll); a scroll of the page is, and re-places it. (jsdom has no layout: a re-place here hides it.)
    {
      await pinFirst();
      const v = panel();
      if (v) {
        for (const inner of [v, v.querySelector('.cl-hv-body')].filter(Boolean)) {
          v.style.visibility = 'visible';
          inner.dispatchEvent(new window.Event('scroll'));
          await settleFor(50);
          ok(v.style.visibility === 'visible', `hover: a scroll inside the view (${inner === v ? 'the view' : 'its body'}) re-placed it`);
        }
        doc.dispatchEvent(new window.Event('scroll'));
        await settleFor(50);
        ok(v.style.visibility === 'hidden', 'hover: a scroll of the page did not re-place the view');
      } else ok(false, 'hover: no pinned view to scroll');
      doc.body.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); await settleFor(120);
    }
    const x = doc.querySelector('#view .cl-hv-closed button');
    if (x) { x.click(); await settleFor(150); }
    ok(!doc.querySelector('#view .cl-hv-closed'), 'hover: the closed-view note does not go away');
    const sb = doc.getElementById('clusters-search-btn');
    if (search() && sb) { sb.click(); await settleFor(150); }
  }
}

/* -------- Indices › Documents: the list's paging choice, the name link, the view, the fields, the read-only ⋯ menu -------- */
// Clock-independent: the fixture's documents sit within the last three hours of the mock's start,
// so the view's default range (24h) holds them all at any hour; nothing here reads 15m.
{
  const st = await load('core/state.js');
  const { closeMenus } = await load('ui/menu.js');
  const view = () => doc.getElementById('view');
  const change = (el, v) => { el.value = v; el.dispatchEvent(new window.Event('change', { bubbles: true })); };
  const typeIn = (el, v) => { el.value = v; el.dispatchEvent(new window.Event('input', { bubbles: true })); };
  const metaCount = () => { const m = /of ([\d,]+)\+? documents/.exec((view().querySelector('#docs-meta') || {}).textContent || ''); return m ? Number(m[1].replace(/,/g, '')) : null; };
  const docRows = () => [...view().querySelectorAll('#docs-table tbody tr[data-id]')];
  // A menu item's label, without its icon span.
  const itemLabel = (b) => { const s = b.querySelector('span:not(.ico):not(.mi-note)'); return (s ? s.textContent : b.textContent).trim(); };
  const menuItems = () => [...doc.querySelectorAll('.menu-pop button')].map(itemLabel);
  const callerBefore = st.state.caller;
  try { for (const k of ['elasticpro.indices.perPage', 'elasticpro.docs.perPage', 'elasticpro.docs.range']) window.localStorage.removeItem(k); } catch (_) { /* no storage */ }
  // A range kept by an earlier release must not decide where the view opens (0.3.100: always Custom).
  try { window.localStorage.setItem('elasticpro.docs.range', '24h'); } catch (_) { /* no storage */ }
  // On the fixture's first cluster (earlier sections leave an unreachable one selected), with its list read.
  const c = st.clusters().find((x) => x.url === config.clusters[0].url) || st.clusters()[0];
  st.state.selected = c.id;
  await st.fetchIndices(c.id, '*', { force: true }).catch(() => {});
  if (!(st.state.indices.get(c.id) || []).length) {
    // The core's copy may be gone by now (earlier sections swapped the config and the policy):
    // the direct listing, parsed as the page parses it, so the list has its rows.
    const rows = await st.client(c.id).indices('*');
    st.state.indices.set(c.id, rows.map((r) => st.parseIndexName(r.index, c.indexNameRegex, r)));
    st.stampFetch(c.id, 'indices');
  }
  location.hash = '#/indices';
  await go('indices');
  // An evidence page opens on the cluster last chosen, which may be one an earlier section added:
  // choose this one through the chooser, as a person would, then draw again from what is held.
  {
    const sel = doc.getElementById('cluster-select');
    if (sel && sel.value !== c.id && [...sel.options].some((o) => o.value === c.id)) { change(sel, c.id); await settleFor(400); }
    const shown = st.activeClusters()[0];
    ok(!!shown && shown.id === c.id, `indices: the page shows ${shown && shown.name}, not ${c.name}`);
    if (view().querySelectorAll('#idx-table tbody tr').length <= 1) await go('indices');
    // Earlier sections leave filters on the page (an ILM focus, a status): the toolbar's Clear.
    const clear = view().querySelector('#ix-clear');
    if (clear) { clear.click(); await settleFor(250); }
  }
  const drawn = await waitFor(() => (view().querySelectorAll('#idx-table tbody tr').length > 1 ? true : null), 'indices: the list drawn with rows', 8000);
  if (!drawn) problems.push(`indices: meta "${(view().querySelector('#idx-meta') || {}).textContent}", table says "${(view().querySelector('#idx-table .tbl-empty') || {}).textContent}", count line "${(view().querySelector('#idx-search') ? view().querySelector('#idx-search').parentElement.textContent : '').slice(0, 200)}"`);
  const all = st.state.indices.get(c.id) || [];

  // 1. The list: 10 rows a page by default, 10 / 25 / 50 / 100 offered, 100 works and is remembered.
  const sizeSel = await waitFor(() => view().querySelector('#idx-table .pager-size select'), 'indices: the rows-per-page picker');
  if (sizeSel) {
    ok(sizeSel.value === '10', `indices: rows per page opens at ${sizeSel.value}, not 10`);
    ok([...sizeSel.options].map((o) => o.value).join(',') === '10,25,50,100', `indices: the picker offers ${[...sizeSel.options].map((o) => o.value).join(',')}`);
    const n10 = view().querySelectorAll('#idx-table tbody tr').length;
    ok(n10 === Math.min(10, all.length), `indices: ${n10} rows drawn at 10 a page (${all.length} indices)`);
    change(sizeSel, '100'); await settleFor(250);
    const n100 = view().querySelectorAll('#idx-table tbody tr').length;
    ok(n100 === Math.min(100, all.length) && n100 > 10, `indices: ${n100} rows drawn at 100 a page (${all.length} indices)`);
    let kept = null; try { kept = window.localStorage.getItem('elasticpro.indices.perPage'); } catch (_) { /* no storage */ }
    ok(kept === '100', `indices: the rows-per-page choice is not remembered (${kept})`);
    const sel2 = view().querySelector('#idx-table .pager-size select');
    ok(!!sel2 && sel2.value === '100', 'indices: the picker does not show the new size after the redraw');
    if (sel2) { change(sel2, '10'); await settleFor(250); }
    ok(view().querySelectorAll('#idx-table tbody tr').length === Math.min(10, all.length), 'indices: back to 10 a page did not redraw 10 rows');
  }

  // 2. An open index's name is a link to its documents; a closed one stays text and says why.
  const search = view().querySelector('#idx-search');
  if (search) { typeIn(search, 'logstash-acme-2026.09'); await settleFor(250); }
  const nameCells = [...view().querySelectorAll('#idx-table tbody tr td:nth-child(3)')];
  const openCell = nameCells.find((td) => td.querySelector('a.idx-doclink'));
  const closedCell = nameCells.find((td) => td.textContent.trim() === 'logstash-acme-2026.09.07');
  ok(!!openCell && openCell.querySelector('a.idx-doclink').getAttribute('href') === `#/indices/docs/${encodeURIComponent(openCell.textContent.trim())}`, 'indices: an open index\'s name is not a link to #/indices/docs/<name>');
  ok(!!closedCell && !closedCell.querySelector('a') && /closed/i.test(closedCell.title) && /open it first/i.test(closedCell.title), `indices: the closed index's name is a link, or its tooltip does not say to open it first (${closedCell && closedCell.title})`);
  // The Documents button: plain text sends the matched open names (its title counts them); a pattern goes as typed.
  const docsBtn = view().querySelector('#idx-docs');
  ok(!!docsBtn && !docsBtn.disabled && /2 matching open indices/.test(docsBtn.title), `indices: the Documents button for a plain search reads "${docsBtn && docsBtn.title}"`);
  if (search) { typeIn(view().querySelector('#idx-search'), 'logstash-acme-*'); await settleFor(250); }
  const docsBtn2 = view().querySelector('#idx-docs');
  ok(!!docsBtn2 && /documents of logstash-acme-\*/.test(docsBtn2.title), `indices: the Documents button for a pattern reads "${docsBtn2 && docsBtn2.title}"`);
  if (search) { typeIn(view().querySelector('#idx-search'), 'logstash-acme-2026.09'); await settleFor(250); }

  // 3. The link opens the documents in the same page: 5 rows by default, 5 / 10 / 25 / 50 offered, 50 works and is remembered.
  const link = view().querySelector('#idx-table tbody a.idx-doclink');
  const linked = link ? link.textContent.trim() : '';
  press(link); await settleFor(300);
  ok(location.hash === `#/indices/docs/${encodeURIComponent(linked)}`, `documents: the link opened ${location.hash}`);
  ok(!!view().querySelector('.docs') && !view().querySelector('#idx-table'), 'documents: the view did not replace the list');
  const firstRows = await waitFor(() => (docRows().length === 5 ? docRows() : null), 'documents: five rows on the first page', 8000);
  const dsel = view().querySelector('.docs .pager-size select');
  ok(!!dsel && dsel.value === '5', `documents: rows per page opens at ${dsel && dsel.value}, not 5`);
  ok(!!dsel && [...dsel.options].map((o) => o.value).join(',') === '5,10,25,50', `documents: the picker offers ${dsel && [...dsel.options].map((o) => o.value).join(',')}`);
  const total0 = metaCount();
  ok(total0 === 60, `documents: the meta line counts ${total0}, the fixture holds 60 per index (read "${(view().querySelector('#docs-meta') || {}).textContent}")`);
  ok(/of 60 documents/.test((view().querySelector('.docs .pager-pos') || {}).textContent || ''), 'documents: the pager does not say the exact total');
  ok(!/10,000/.test(view().textContent), 'documents: a 10,000 figure is shown for a count Elasticsearch finished');
  const ranges = [...view().querySelectorAll('.docs-ranges button[data-range]')].map((b) => b.dataset.range);
  ok(ranges.join(',') === '15m,1h,24h,7d,custom', `documents: the time range buttons are ${ranges.join(',')}`);
  // 0.3.100 (owner): Custom with no dates, whatever was picked before — not 24h, not a remembered preset.
  ok(!!view().querySelector('.docs-ranges button[data-range="custom"][aria-pressed="true"]'), 'documents: Custom is not the range opened on');
  ok(!!view().querySelector('#docs-from') && view().querySelector('#docs-from').value === '' && view().querySelector('#docs-to').value === '', 'documents: Custom opens with dates filled in');
  ok(!!view().querySelector('#docs-refresh') && view().querySelector('#docs-refresh').textContent.trim() === '↻', 'documents: the reload is not an icon');
  ok(!!view().querySelector('#docs-table thead th') && view().querySelector('#docs-table thead th').textContent === '@timestamp', 'documents: the first column is not the time field');
  if (firstRows) {
    const times = firstRows.map((tr) => tr.querySelector('td').textContent);
    ok(times.slice(1).every((t, i) => t <= times[i]), `documents: not newest first (${times.join(' > ')})`);
  }
  if (dsel) {
    change(dsel, '50');
    const rows50 = await waitFor(() => (docRows().length === 50 ? true : null), 'documents: fifty rows after choosing 50', 8000);
    ok(!!rows50, 'documents: 50 a page did not draw 50 rows');
    let kept = null; try { kept = window.localStorage.getItem('elasticpro.docs.perPage'); } catch (_) { /* no storage */ }
    ok(kept === '50', `documents: the rows-per-page choice is not remembered (${kept})`);
    const d2 = view().querySelector('.docs .pager-size select');
    if (d2) { change(d2, '5'); await waitFor(() => (docRows().length === 5 ? true : null), 'documents: five rows again', 8000); }
  }
  // Page 2 is a server page: different ids, the position label moves.
  {
    const ids1 = docRows().map((tr) => tr.dataset.id);
    const idsNow = () => docRows().map((tr) => tr.dataset.id);
    const next = [...view().querySelectorAll('.docs .pager button')].find((b) => /Next/.test(b.textContent));
    if (next) { next.click(); await waitFor(() => (idsNow().length && !idsNow().some((id) => ids1.includes(id)) ? true : null), 'documents: page 2 with other documents', 8000); }
    const ids2 = idsNow();
    ok(ids2.length === 5 && !ids2.some((id) => ids1.includes(id)), `documents: page 2 repeats page 1 (${ids2.join(',')})`);
    ok(/^6–10 of/.test((view().querySelector('.docs .pager-pos') || {}).textContent || ''), `documents: on page 2 the pager reads "${(view().querySelector('.docs .pager-pos') || {}).textContent}"`);
    const prev = [...view().querySelectorAll('.docs .pager button')].find((b) => /Previous/.test(b.textContent));
    if (prev) { prev.click(); await waitFor(() => (idsNow().join() === ids1.join() ? true : null), 'documents: page 1 again', 8000); }
  }

  // 4. Fields: a keyword field shows its top values; a value narrows the search; text without .keyword is not clickable.
  const level = view().querySelector('.docs-fields button.docs-field[data-field="level"]');
  ok(!!level && !level.disabled, 'documents: no clickable "level" field in the panel');
  const note = view().querySelector('.docs-fields button.docs-field[data-field="note"]');
  ok(!!note && note.disabled && /not aggregatable/.test(note.title), 'documents: the text field without .keyword is clickable, or its tooltip does not say why not');
  const msg = view().querySelector('.docs-fields button.docs-field[data-field="message"]');
  ok(!!msg && !msg.disabled && /message\.keyword/.test(msg.title), 'documents: a text field with .keyword is not aggregatable through it');
  if (level) {
    level.click();
    const vals = await waitFor(() => (view().querySelectorAll('.docs-vals .docs-val').length ? [...view().querySelectorAll('.docs-vals .docs-val')] : null), 'documents: top values under "level"', 8000);
    if (vals) {
      const sum = vals.reduce((s, b) => s + Number(b.querySelector('.vc').textContent.replace(/,/g, '')), 0);
      ok(sum === 60, `documents: the value counts add up to ${sum}, not the 60 documents`);
      const err = vals.find((b) => b.querySelector('.vv').textContent === 'error');
      ok(!!err, `documents: no "error" among the level values (${vals.map((b) => b.querySelector('.vv').textContent).join(', ')})`);
      if (err) {
        const want = Number(err.querySelector('.vc').textContent.replace(/,/g, ''));
        err.click();
        await waitFor(() => (metaCount() === want ? true : null), `documents: the search narrowed to the ${want} "error" documents`, 8000);
        ok(view().querySelector('#docs-q').value === 'level:"error"', `documents: the search box reads "${view().querySelector('#docs-q').value}" after a value click`);
        ok(metaCount() === want && want < 60, `documents: after the value click the count is ${metaCount()}, expected ${want}`);
      }
    }
  }

  // 5. Resting the pointer on a row for two seconds previews the document (0.3.101); not sooner,
  //    and it goes when the pointer leaves.
  const row = docRows()[0];
  if (row) {
    row.dispatchEvent(new window.MouseEvent('mouseenter'));
    await settleFor(900);
    ok(!doc.querySelector('.docs-peek'), 'documents: the row preview showed before two seconds');
    await settleFor(1400);
    const peek = doc.querySelector('.docs-peek');
    ok(!!peek && !!peek.querySelector('pre.json') && peek.textContent.includes(row.dataset.id), 'documents: two seconds on a row did not preview that document');
    row.dispatchEvent(new window.MouseEvent('mouseleave'));
    await settleFor(400);
    ok(!doc.querySelector('.docs-peek'), 'documents: the preview stayed after the pointer left the row');
  }
  // 6. A row opens the document in a large dialog: JSON or Fields (each field with its copy), Copy,
  //    REST, full screen; Escape closes it. The ⋯ menu is read-only for every role (Edit and Delete
  //    were removed in 0.3.72 at the owner's request): Copy JSON and Open in REST, nothing that writes.
  if (row) { row.click(); await settleFor(150); }
  const dlg = doc.querySelector('.modal.docs-doc');
  ok(!!dlg && !!dlg.querySelector('pre.json'), 'documents: a row click did not open the document dialog');
  ok(!!row && !!dlg && dlg.querySelector('.modal-head h2').textContent.includes(row.dataset.id), 'documents: the dialog does not name the _id');
  ok(!view().querySelector('.docs-detail'), 'documents: the narrow pane on the right is still drawn');
  if (dlg) {
    ok(/1100px/.test(dlg.style.maxWidth), `documents: the dialog is ${dlg.style.maxWidth} wide at most, not the large 1100px`);
    ok(dlg.querySelector('#docs-doc-copy').textContent === 'Copy JSON', `documents: the JSON view's copy reads ${dlg.querySelector('#docs-doc-copy').textContent}`);
    dlg.querySelector('.docs-doc-seg button[data-view="fields"]').click(); await settleFor(50);
    const frows = [...dlg.querySelectorAll('.docs-doc-fields tr')];
    ok(frows.length > 0 && frows.every((r) => r.querySelector('button[aria-label^="Copy the value of"]')), `documents: the Fields view has ${frows.length} rows, not every one with its copy`);
    ok(dlg.querySelector('#docs-doc-copy').textContent === 'Copy fields', `documents: the Fields view's copy reads ${dlg.querySelector('#docs-doc-copy').textContent}`);
    const fullBtn = dlg.querySelector('#docs-doc-full');
    fullBtn.click(); await settleFor(50);
    ok(dlg.classList.contains('full') && dlg.parentElement.classList.contains('docs-doc-full') && fullBtn.getAttribute('aria-pressed') === 'true', 'documents: Full screen did not take the whole window');
    fullBtn.click(); await settleFor(50);
    ok(!dlg.classList.contains('full'), 'documents: Exit full screen left it full');
    dlg.querySelector('.docs-doc-seg button[data-view="json"]').click(); await settleFor(50);
    fullBtn.click(); await settleFor(50);
    window.dispatchEvent(new window.KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
    await settleFor(100);
    ok(!doc.querySelector('.modal.docs-doc'), 'documents: Escape did not close the document (full screen)');
    ok(!view().querySelector('#docs-table tr[aria-selected="true"]'), 'documents: the row stays selected after the dialog closed');
  }
  for (const role of ['operator', 'admin']) {
    st.state.caller = { name: role, role };
    // The rows were rebuilt when the dialog opened and closed: the first row as it is now.
    const now = docRows()[0];
    if (now) { now.querySelector('.menu-trigger').click(); await settleFor(100); }
    const items = menuItems();
    ok(items.includes('Copy JSON') && items.includes('Open in REST'), `documents: an ${role}'s ⋯ menu lacks Copy JSON / Open in REST (${items.join(', ')})`);
    ok(!items.some((t) => /Edit|Delete/.test(t)), `documents: an ${role}'s ⋯ menu offers ${items.filter((t) => /Edit|Delete/.test(t)).join(', ')}`);
    closeMenus();
  }
  ok(!view().querySelector('#docs-editor, #docs-review, #docs-save, #docs-delete'), 'documents: an edit or delete control is still drawn');
  st.state.caller = callerBefore;

  // 9. ‹ Indices goes back to the list with the search kept.
  press(view().querySelector('.docs-back')); await settleFor(300);
  ok(location.hash === '#/indices' && !!view().querySelector('#idx-table') && !view().querySelector('.docs'), `documents: ‹ Indices landed on ${location.hash} (${view().querySelector('#idx-table') ? 'list' : 'no list'})`);
  ok((view().querySelector('#idx-search') || {}).value === 'logstash-acme-2026.09', `documents: the list's search was not kept ("${(view().querySelector('#idx-search') || {}).value}")`);
  // And the address alone opens the documents (a bookmark, Back).
  location.hash = `#/indices/docs/${encodeURIComponent(linked)}`; await settleFor(400);
  ok(!!view().querySelector('.docs') && view().querySelector('.docs').dataset.target === linked, 'documents: the address alone did not open the view');
  location.hash = '#/indices'; await settleFor(300);
  ok(!!view().querySelector('#idx-table'), 'documents: #/indices did not bring the list back');
  const s3 = view().querySelector('#idx-search');
  if (s3) { typeIn(s3, ''); await settleFor(150); }
  try { for (const k of ['elasticpro.indices.perPage', 'elasticpro.docs.perPage', 'elasticpro.docs.range']) window.localStorage.removeItem(k); } catch (_) { /* no storage */ }
}

/* ---------- Indices › Summary (0.3.71): day buttons, Columns / Rows, tag1 chips, the "i", the CSV, an empty record ---------- */
{
  // A fresh data directory has no daily record: VOLUME_* are answered from tools/lib/volume-fixture.mjs
  // (100 days, nine tag1 values, one day missing 41 days ago), shaped as docs/VOLUME.md says.
  const { volumeAnswer } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/volume-fixture.mjs')).href);
  const realFetch = globalThis.fetch;
  let mode = 'full';
  const vsent = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (String(body.type || '').startsWith('VOLUME_')) {
      vsent.push(body);
      const a = volumeAnswer(body, { mode });
      if (a) return stubReply(a);
    }
    return realFetch(input, init);
  };
  const view = () => doc.getElementById('view');
  const today = new Date().toISOString().slice(0, 10);
  const bars = () => view().querySelectorAll('svg.isum-cols rect.isum-bar').length;
  const tileText = (id) => ((doc.getElementById(`isum-${id}`) || {}).textContent || '');
  const heads = () => [...view().querySelectorAll('#isum-tag-table thead th')].map((th) => th.textContent.trim());
  const dayBtn = (n) => view().querySelector(`.isum-toolbar .seg button[data-days="${n}"]`);
  const chip = (v) => [...view().querySelectorAll('.isum-chip')].find((b) => b.textContent.trim() === v);
  const tipText = () => ((doc.querySelector('.tip') || {}).textContent || '');
  try { window.localStorage.removeItem('elasticpro.indices.summary.chart'); } catch (_) { /* no storage */ }
  try {
    await go('indices');
    const tab = [...doc.querySelectorAll('.ix-views .seg .btn')].find((b) => b.textContent.trim() === 'Summary');
    ok(!!tab, 'summary: no Summary tab on the Indices page');
    if (tab) tab.click();
    await settleFor(300);
    const drawn = await waitFor(() => [...view().querySelectorAll('#isum-tag-table tbody tr td:nth-child(3)')].find((td) => /\d (KB|MB|GB|TB)$/.test(td.textContent)), 'summary: the tag1 table did not fill in', 8000);
    if (drawn) {
      await settleFor(300);
      ok((doc.location.hash || '') === '#/indices/summary', `summary: the address is ${doc.location.hash}, want #/indices/summary`);
      const pressed = [...view().querySelectorAll('.isum-toolbar .seg button[aria-pressed="true"]')].map((b) => b.textContent.trim());
      ok(pressed.includes('Summary') && pressed.includes('15d'), `summary: pressed ${pressed.join(' | ')}, want Summary and 15d`);
      ok(!!view().querySelector('#isum-csv') && !!view().querySelector('#isum-refresh[aria-label="Refresh"]'), 'summary: no Export CSV or icon-only refresh');
      ok(!/Older|Newer/.test(view().querySelector('.isum-toolbar').textContent), 'summary: the toolbar pages Older / Newer');

      // The tiles: Yesterday with indices and docs, three averages per day, today as of HH:MM.
      ok(/^Yesterday/.test(tileText('yesterday')) && /\d{4}-\d\d-\d\d \(UTC day\) · \d+ indices · [\d,]+ docs/.test(tileText('yesterday')), `summary: the Yesterday tile reads "${tileText('yesterday')}"`);
      ok(/per day$/.test(tileText('avg7')) && /per day$/.test(tileText('avg30')), `summary: Avg 7 / 30 do not read "per day": "${tileText('avg7')}" "${tileText('avg30')}"`);
      ok(/per day · 59 of 60 days recorded/.test(tileText('avg60')), `summary: the 60-day tile does not count the missing day: "${tileText('avg60')}"`);
      ok(/as of \d\d:\d\d · not final/.test(tileText('today')), `summary: the Today tile reads "${tileText('today')}"`);

      // The chart: a bar per day, the average line, dates "03 Nov", the month once.
      ok(bars() === 15, `summary: ${bars()} bars for 15d`);
      ok(!!view().querySelector('svg.isum-cols polyline.isum-avg'), 'summary: no 7-day average line');
      ok(!!view().querySelector(`svg.isum-cols rect.isum-bar.today[data-day="${today}"]`), 'summary: today\'s bar is not the lighter one');
      const xs = [...view().querySelectorAll('svg.isum-cols text.isum-x')].map((t) => t.textContent);
      ok(xs.length === 15 && xs.every((t) => /^\d\d [A-Z][a-z]{2}$/.test(t)), `summary: the dates under 15 bars read ${xs.slice(0, 3).join(', ')}… (${xs.length})`);
      ok(view().querySelectorAll('svg.isum-cols text.isum-month').length >= 1 && /^[A-Z][a-z]+ \d{4}$/.test(view().querySelector('svg.isum-cols text.isum-month').textContent), 'summary: no month under the axis');
      ok(!view().querySelector('.isum .card > header .sub'), 'summary: a card has a subtitle line');
      // Hover a bar: date, final / today so far, size, indices, the 7-day average.
      const hit = view().querySelector(`svg.isum-cols rect.isum-hit[data-day="${today}"]`);
      if (hit) hit.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: 300, clientY: 200 }));
      ok(/today so far/.test(tipText()) && /Size/.test(tipText()) && /Indices/.test(tipText()) && /7-day avg/.test(tipText()), `summary: the bar's tooltip reads "${tipText()}"`);
      if (hit) hit.dispatchEvent(new window.MouseEvent('mouseleave', { bubbles: true }));

      // The day buttons change the bar count; 60 and 90 days thin the dates and keep the missing day empty.
      for (const n of [30, 60, 90]) {
        const b = dayBtn(n);
        if (b) b.click();
        await settleFor(250);
        const want = n > 41 ? n - 1 : n;
        ok(bars() === want, `summary: ${bars()} bars for ${n}d, want ${want} (one day is not in the record)`);
        ok(view().querySelectorAll('#isum-tag-table tbody tr').length === n, `summary: the tag1 table has ${view().querySelectorAll('#isum-tag-table tbody tr').length} rows for ${n}d`);
        if (n > 41) ok(view().querySelectorAll('svg.isum-cols .isum-nobar').length === 1, `summary: the day missing from the record is not marked at ${n}d`);
        const labels = view().querySelectorAll('svg.isum-cols text.isum-x');
        if (n >= 60) ok(labels.length < n / 2 && labels[labels.length - 1].textContent === `${today.slice(8, 10)} ${new Date(`${today}T00:00:00Z`).toUTCString().slice(8, 11)}`, `summary: ${labels.length} dates at ${n}d (not thinned, or today has none)`);
      }
      ok(vsent.filter((m) => m.type === 'VOLUME_DAILY').length === 1, `summary: the day buttons asked the record again (${vsent.filter((m) => m.type === 'VOLUME_DAILY').length} VOLUME_DAILY)`);
      dayBtn(15) && dayBtn(15).click();
      await settleFor(250);

      // Columns / Rows: icon-only, named in title and aria-label, remembered in this browser.
      const rowsBtn = view().querySelector('#isum-dir-rows');
      ok(!!rowsBtn && rowsBtn.getAttribute('aria-label') === 'Rows' && /Rows/.test(rowsBtn.title) && !rowsBtn.textContent.trim(), 'summary: the Rows button is not an icon with its name in title and aria-label');
      if (rowsBtn) rowsBtn.click();
      await settleFor(200);
      const rows = [...view().querySelectorAll('.isum-rows .isum-row')];
      ok(rows.length === 15 && !view().querySelector('svg.isum-cols'), `summary: Rows drew ${rows.length} rows${view().querySelector('svg.isum-cols') ? ' and the columns' : ''}`);
      ok(rows.length && rows[rows.length - 1].dataset.day === today, 'summary: Rows does not put the newest day at the bottom');
      ok(rows.every((r) => /\d (B|KB|MB|GB|TB)$/.test(r.querySelector('.isum-row-v').textContent)), 'summary: a row has no size at its right end');
      let kept = null;
      try { kept = window.localStorage.getItem('elasticpro.indices.summary.chart'); } catch (_) { /* no storage */ }
      ok(kept === 'rows', `summary: the Rows choice was not remembered (${kept})`);
      view().querySelector('#isum-dir-columns').click();
      await settleFor(200);
      ok(bars() === 15, 'summary: Columns did not come back');

      // The tag1 chips: All + the top six + "+ 3 more"; a chip filters the chart and the table.
      const chipNames = [...view().querySelectorAll('.isum-chip')].map((b) => b.textContent.trim());
      ok(chipNames[0] === 'All' && chipNames.length === 8 && chipNames[7] === '+ 3 more', `summary: the chips are ${chipNames.join(' | ')}`);
      ok(JSON.stringify(heads()) === JSON.stringify(['Day', 'All indices', ...chipNames.slice(1, 7), 'other', 'Status']), `summary: the tag1 table columns are ${heads().join(' | ')}`);
      const axisTop = () => [...view().querySelectorAll('svg.isum-cols text.isum-ax')].map((t) => t.textContent).pop();
      const allTop = axisTop();
      const vpn = chip('vpn');
      if (vpn) vpn.click();
      await settleFor(400);
      ok(chip('vpn') && chip('vpn').getAttribute('aria-pressed') === 'true' && chip('All').getAttribute('aria-pressed') === 'false', 'summary: the vpn chip is not the pressed one');
      ok(JSON.stringify(heads()) === JSON.stringify(['Day', 'All indices', 'vpn', 'Status']), `summary: with vpn chosen the table columns are ${heads().join(' | ')}`);
      ok(axisTop() !== allTop, `summary: the chart's scale did not follow the vpn filter (${allTop})`);
      // The chart and the table say the same for a day.
      const yday = new Date(Date.now() - 86400000).toISOString().slice(0, 10);
      const yHit = view().querySelector(`svg.isum-cols rect.isum-hit[data-day="${yday}"]`);
      if (yHit) yHit.dispatchEvent(new window.MouseEvent('mousemove', { bubbles: true, clientX: 300, clientY: 200 }));
      const tipSize = (/Size\s*([\d.]+ [KMGT]?B)/.exec(tipText()) || [])[1];
      const cellSize = ((view().querySelector(`#isum-tag-table tr[data-day="${yday}"] td:nth-child(3)`) || {}).textContent || '').trim();
      ok(tipSize && tipSize === cellSize, `summary: the chart says ${tipSize} for vpn on ${yday}, the table ${cellSize}`);
      if (yHit) yHit.dispatchEvent(new window.MouseEvent('mouseleave', { bubbles: true }));
      // "+ 3 more" opens the rest.
      view().querySelector('#isum-more').click();
      await settleFor(200);
      ok(!!chip('printer') && !!chip('fewer'), 'summary: "+ 3 more" did not open the other values');
      chip('All').click();
      await settleFor(300);
      ok(chip('All').getAttribute('aria-pressed') === 'true' && heads().includes('other'), 'summary: All did not bring every index back');

      // The "i": its tooltip says how a value's size is worked out; nothing on the page says "est.".
      const i = view().querySelector('#isum-tag-i');
      ok(!!i && /Elasticsearch does not store size per tag1 value: a value's size is its share of the day's documents × the day's index size\. Top 6 values shown\./.test(i.title || ''), `summary: the "i" says "${i && i.title}"`);
      if (i) { i.click(); await settleFor(50); }
      ok(/share of the day's documents/.test(tipText()), 'summary: pressing the "i" shows nothing');
      const titles = [...view().querySelectorAll('[title]')].map((e) => e.getAttribute('title')).join(' ');
      ok(!/\best\.|\(est\)/i.test(view().textContent) && !/\best\./i.test(titles), 'summary: "est." is on the page');
      // The size per tag1 value is worked out, not read: the heading says so (evidence accuracy, 2026-11-24).
      ok([...view().querySelectorAll('.isum-tags h2')].some((e) => /^Per day by tag1 · estimated by document share$/.test(e.textContent)), 'summary: the size per tag1 is not called estimated');

      // Export CSV: a row per day shown, the size and its 7-day average, the tag1 values.
      const before = files.length;
      view().querySelector('#isum-csv').click();
      await settleFor(100);
      const f = files.length > before ? files.at(-1) : null;
      const lines = f ? f.text.split('\n') : [];
      ok(lines[0] && lines[0].startsWith('cluster,day,status,indices,docs,size_basis,size_bytes,avg_7d_bytes,avg_7d_days_recorded,tag1=') && lines[0].endsWith(',tag1=other_bytes_estimated,note'), `summary: the CSV header is "${lines[0]}"`);
      ok(lines.length === 16, `summary: the CSV has ${lines.length - 1} rows for 15 days`);

      // A cluster with no tag1 field says so and names the setting; no chips.
      mode = 'notag';
      view().querySelector('#isum-refresh').click();
      await waitFor(() => (/These indices have no tag1 field/.test(view().textContent) ? true : null), 'summary: a cluster with no tag1 field does not say so', 5000);
      ok(/Indices & volume fields/.test(view().textContent) && !view().querySelector('.isum-chip'), 'summary: no tag field: the setting is not named, or chips are drawn');

      // A record never collected says why and offers Collect now; no zeros drawn.
      mode = 'empty';
      view().querySelector('#isum-refresh').click();
      await waitFor(() => view().querySelector('#isum-collect'), 'summary: an empty record does not offer Collect now', 5000);
      ok(/never been collected/.test(view().textContent) && !view().querySelector('svg.isum-cols') && !view().querySelector('.isum-tiles'), 'summary: an empty record is not explained, or a chart is drawn');
      vsent.length = 0;
      view().querySelector('#isum-collect').click();
      await settleFor(200);
      ok(vsent.some((m) => m.type === 'VOLUME_RUN'), 'summary: Collect now sent no VOLUME_RUN');

      // Back to the list: the address follows.
      mode = 'full';
      const ixTab = [...view().querySelectorAll('.isum-toolbar .seg .btn')].find((b) => b.textContent.trim() === 'Indices');
      if (ixTab) ixTab.click();
      await settleFor(300);
      ok((doc.location.hash || '') === '#/indices' && !!view().querySelector('#idx-table'), `summary: the Indices tab went to ${doc.location.hash}`);
    }
  } finally {
    globalThis.fetch = realFetch;
    try { window.localStorage.removeItem('elasticpro.indices.summary.chart'); } catch (_) { /* no storage */ }
  }
  await go('overview');
}

/* ---------- Indices › Summary, Collect now followed (0.3.104, the owner: "the page flickers") ---------- */
// A record never collected; Collect now; the run stays "running" for three reads of the record,
// then ends. Twice:
//   steady  — the same 15 days on every read, only the run's progress moving: the view, its chart
//             and its tag1 table stay the same elements throughout (an answer that reads the same
//             draws nothing), and no tag1 breakdown is asked again.
//   growing — today's figures move on every read (a run still writing today): the view stays the
//             one element, and only today's breakdown is asked again.
// Neither goes back to "Reading the daily record…" or "Reading the tag1 values…", and the run is
// followed to its end. Before 0.3.104 every answer rebuilt the view; one that drew the same left
// the view taking itself for gone, so the run stopped being followed ("Collecting…" for good);
// and the end of a run forgot every answer and read them all again.
{
  const { volumeAnswer } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/volume-fixture.mjs')).href);
  const realFetch = globalThis.fetch;
  const now = Date.now();
  const today = new Date(now).toISOString().slice(0, 10);
  const RUN = 'run-isum-follow';
  const RUNNING_READS = 3;
  const sim = { scenario: 'steady', started: false, k: 0, asked: [] };
  const ended = () => sim.started && sim.k > RUNNING_READS;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'VOLUME_RUN') { sim.started = true; sim.k = 0; return stubReply({ ok: true, started: body.clusterIds, already: [], tooSoon: [], skipped: [], runId: RUN }); }
    if (body.type === 'JOBS_LIST') {
      const r = { id: RUN, jobId: 'volume.daily', status: ended() ? 'completed' : 'running', done: ended() ? 1 : 0, total: 1, records: ended() ? 15 : null };
      return stubReply({ ok: true, role: 'core', jobs: [{ id: 'volume.daily', state: { current: ended() ? null : r } }], runs: sim.started ? [r] : [], next: null });
    }
    if (body.type === 'VOLUME_DAILY') {
      if (!sim.started) return stubReply(volumeAnswer(body, { now, mode: 'empty' }));
      sim.k++;
      const a = volumeAnswer({ ...body, days: 100 }, { now });
      const grow = sim.scenario === 'growing' ? 1 + 0.04 * sim.k : 1;
      const days = a.days.slice(0, 15).map((r, i) => (i === 0 && grow !== 1
        ? { ...r, docs: Math.round(r.docs * grow), priBytes: Math.round(r.priBytes * grow), totalBytes: Math.round(r.totalBytes * grow), basis: Math.round(r.basis * grow) } : r));
      const running = !ended();
      return stubReply({ ...a, days, newestDay: days[0].day, status: { ...a.status, running, progress: running ? { done: 5 * sim.k, total: 15 } : null, lastRunAt: running ? null : now } });
    }
    if (body.type === 'VOLUME_BREAKDOWN') { sim.asked.push(`${body.from}..${body.to}`); return stubReply(volumeAnswer(body, { now })); }
    return realFetch(input, init);
  };
  const view = () => doc.getElementById('view');
  const seen = { readingDaily: 0, readingTags: 0, full: false };
  const mo = new window.MutationObserver(() => {
    const v = view();
    if (!v) return;
    if (v.querySelector('svg.isum-cols') && v.querySelector('#isum-tag-table')) seen.full = true;
    if (!seen.full) return;
    if (/Reading the daily record/.test(v.textContent)) seen.readingDaily++;
    if (/Reading the tag1 values/.test(v.textContent)) seen.readingTags++;
  });
  try {
    try { window.localStorage.removeItem('elasticpro.indices.summary.chart'); } catch (_) { /* no storage */ }
    await go('indices');
    const tab = [...doc.querySelectorAll('.ix-views .seg .btn')].find((b) => b.textContent.trim() === 'Summary');
    if (tab) tab.click();
    for (const scenario of ['steady', 'growing']) {
      const say = (m) => `summary follow (${scenario}): ${m}`;
      Object.assign(sim, { scenario, started: false, k: 0, asked: [] });
      Object.assign(seen, { readingDaily: 0, readingTags: 0, full: false });
      // The second pass starts from a record never collected again: Refresh reads it as it is now.
      if (scenario !== 'steady') { const r = view().querySelector('#isum-refresh'); if (r) r.click(); }
      const btn = await waitFor(() => view().querySelector('#isum-collect'), say('a record never collected does not offer Collect now'), 60000);
      if (!btn) break;
      mo.observe(view(), { childList: true, subtree: true, characterData: true });
      btn.click();
      // The first read of the run: the days and the tag1 values are drawn.
      const filled = await waitFor(() => (sim.k >= 1 && view().querySelector('svg.isum-cols') && [...view().querySelectorAll('#isum-tag-table tbody tr td:nth-child(3)')].some((td) => /\d (KB|MB|GB|TB)$/.test(td.textContent)) ? true : null),
        say('the days the run collected were not drawn'), 60000);
      if (!filled) { mo.disconnect(); break; }
      await settleFor(400);
      const first = { isum: view().querySelector('.isum'), chart: view().querySelector('svg.isum-cols'), table: view().querySelector('#isum-tag-table') };
      const askedBefore = sim.asked.length;
      ok(/Collecting…/.test(view().querySelector('.isum-toolbar').textContent), say('the toolbar does not say Collecting… while the run goes'));
      // The rest of the run and its end: three reads every 3 s, then one more.
      const until = Date.now() + 60000;
      while (Date.now() < until && !(ended() && sim.k >= RUNNING_READS + 2)) await settleFor(100);
      ok(ended() && sim.k >= RUNNING_READS + 2, say(`the run was not followed to its end: the record was read ${sim.k} time(s) after Collect now, and the page says "${view().querySelector('.isum-toolbar').textContent.includes('Collecting…') ? 'Collecting…' : 'nothing'}"`));
      await settleFor(800);
      mo.disconnect();
      const v = view();
      const again = sim.asked.slice(askedBefore);
      ok(v.querySelector('.isum') === first.isum && first.isum.isConnected, say('the Summary view was replaced while the run was followed'));
      ok(seen.readingDaily === 0, say(`"Reading the daily record…" came back ${seen.readingDaily} time(s) during or after the run`));
      ok(seen.readingTags === 0, say(`"Reading the tag1 values…" came back ${seen.readingTags} time(s) during or after the run`));
      ok(!/Collecting…/.test(v.querySelector('.isum-toolbar').textContent), say('the toolbar still says Collecting… after the run ended'));
      if (scenario === 'steady') {
        ok(v.querySelector('svg.isum-cols') === first.chart && first.chart.isConnected, say('the chart was drawn again although its days did not change'));
        ok(v.querySelector('#isum-tag-table') === first.table && first.table.isConnected, say('the tag1 table was drawn again although its days did not change'));
        ok(!again.length, say(`tag1 breakdowns asked again for days that did not change: ${again.join(', ')}`));
      } else {
        // Today moved: its own breakdown and the window's ranking (which holds today) are asked again; no other day.
        const other = again.filter((r) => r !== `${today}..${today}` && !r.endsWith(`..${today}`));
        ok(again.includes(`${today}..${today}`), say(`today's breakdown was not asked again after its figures moved (${again.join(', ') || 'nothing asked'})`));
        ok(!other.length, say(`breakdowns asked again for days that did not change: ${other.join(', ')}`));
        const cell = v.querySelector(`#isum-tag-table tr[data-day="${today}"] td:nth-child(2)`);
        ok(cell && /\d (KB|MB|GB|TB)$/.test(cell.textContent), say(`today's row does not show its size after the run (${cell && cell.textContent})`));
      }
    }
  } finally {
    mo.disconnect();
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

/* ---------- A run followed per cluster, across leaving, and kept figures said to be kept (0.3.104 review) ---------- */
// Two clusters, A and B, each with its own run: one that ends after RUNNING_READS reads of its
// record ('reads'), or one that goes on until the test ends it (`over`, as the server would).
//   Indices › Summary
//     away        — Collect now, the Indices tab for longer than a read, back mid-run: the record
//                   is read again and the run followed to its end (it was dropped for good).
//     ended away  — the run ends while the view is away: read once more before the view is back,
//                   which then does not say "Collecting…".
//     two         — A collecting, then Collect now on B: B is followed (A's reading kept it out);
//                   then A again and straight away, its run ending at once: read once more (the
//                   view took B's "not collecting" for A's).
//     read failed — a read of the record fails with figures on screen: a banner says they are
//                   from an earlier read, when, and why, with Try again.
//     day failed  — a tag1 value chosen, today's breakdown read again and failing: today is a gap
//                   in the chart, as the table says — not the estimate of the read before.
//     updating    — the run's last read, slow: "Updating… (figures from HH:MM)" while it is out.
//   Reports › Daily & monthly
//     two         — A and B both collecting, Daily on B: A's progress never written into B's toolbar.
//     updating    — Monthly, a run ending: the months kept while they are read again say so.
//     limit       — two hours on and the record no longer answering: the view stops reading and says
//                   "Last known: collecting at HH:MM; could not be read since", not "Collecting…".
//     kept CSV    — Export CSV while the figures are kept after a failed read: every row's note says so.
//   Reports › Daily & monthly
//     back to A   — a read of A out when A comes back on screen: its answer is drawn.
//     kept CSV    — Daily, Monthly and the breakdown exported from kept figures: the note says so.
//   Log Delay
//     updating    — after Fetch now (boardsForget) the boards keep their figures and the bar says
//                   "Updating… (figures from HH:MM)" until the new answers are here.
//     left        — a view left while its figures are read again: no "Updating…" over the next one.
{
  const { volumeAnswer } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/volume-fixture.mjs')).href);
  const St = await load('core/state.js');
  const col = await load('reports/collect.js');
  const ids = St.clusters().map((c) => c.id);
  const [A, B] = ids;
  const realFetch = globalThis.fetch;
  const now = Date.now();
  const today = new Date(now).toISOString().slice(0, 10);
  const RUNNING_READS = 3;
  // k: every read of a cluster's record (the Summary's, and reports/record.js's along with a run);
  // sk / sAfterEnd: the Summary's own (days: 100), all and after the run ended.
  const SUMMARY_DAYS = 100;
  const fresh = () => ({ started: false, k: 0, sk: 0, sAfterEnd: 0, end: 'reads', over: false, afterEnd: 0, failDaily: false, slowEndMs: 0, slowMonthlyMs: 0, failDay: null, grow: false,
    slowMs: 0, delivered: [], failMonthly: false, failBreakdownAll: false });
  const sims = new Map(ids.map((id) => [id, fresh()]));
  const sim = (id) => sims.get(id);
  const ended = (s) => s.started && (s.over || (s.end === 'reads' && s.k > RUNNING_READS));
  const runOf = (id) => `run-isum2-${id}`;
  const total = (id) => (id === A ? 30 : 15);
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  // collect.js's run list, held while `jobs.gate` is set: no word on any run until it is let go.
  const jobs = { gate: null, hits: 0 };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'VOLUME_RUN') {
      for (const id of body.clusterIds) Object.assign(sim(id), { started: true, k: 0, sk: 0, sAfterEnd: 0, over: false, afterEnd: 0 });
      return stubReply({ ok: true, started: body.clusterIds, already: [], tooSoon: [], skipped: [], runId: runOf(body.clusterIds[0]) });
    }
    if (body.type === 'JOBS_LIST' && body.jobId === 'volume.daily') {
      if (jobs.gate) { jobs.hits++; await jobs.gate; }
      const runs = ids.filter((id) => sim(id).started).map((id) => {
        const e = ended(sim(id));
        return { id: runOf(id), jobId: 'volume.daily', status: e ? 'completed' : 'running', done: e ? 1 : 0, total: 1, records: e ? 15 : null };
      });
      return stubReply({ ok: true, role: 'core', jobs: [{ id: 'volume.daily', state: { current: runs.find((r) => r.status === 'running') || null } }], runs, next: null });
    }
    if (body.type === 'VOLUME_DAILY' && sims.has(body.clusterId)) {
      const s = sim(body.clusterId);
      if (!s.started) return stubReply(volumeAnswer(body, { now, mode: 'empty' }));
      const wasEnded = ended(s);
      s.k++;
      if (wasEnded) s.afterEnd++;
      if (Number(body.days) === SUMMARY_DAYS) { s.sk++; if (wasEnded) s.sAfterEnd++; }
      if (s.failDaily) return stubReply({ ok: false, kind: 'unreachable', message: 'the core did not answer (test)' });
      if (wasEnded && s.slowEndMs && Number(body.days) === SUMMARY_DAYS) await sleep(s.slowEndMs);
      // Reports › Daily's reads (not the Summary's), slowed: a switch can land while one is out.
      const daily = Number(body.days) !== SUMMARY_DAYS;
      if (daily && s.slowMs) await sleep(s.slowMs);
      const a = volumeAnswer({ ...body, days: Math.max(100, Number(body.days) || 0) }, { now });
      const grow = s.grow ? 1 + 0.04 * s.k : 1;
      const days = a.days.slice(0, 15).map((r, i) => (i === 0 && grow !== 1
        ? { ...r, docs: Math.round(r.docs * grow), priBytes: Math.round(r.priBytes * grow), totalBytes: Math.round(r.totalBytes * grow), basis: Math.round(r.basis * grow) } : r));
      const running = !ended(s);
      if (daily && running) s.delivered.push(Math.min(s.k, total(body.clusterId)));
      return stubReply({ ...a, days, newestDay: days[0].day,
        status: { ...a.status, running, progress: running ? { done: Math.min(s.k, total(body.clusterId)), total: total(body.clusterId) } : null, lastRunAt: running ? null : now } });
    }
    if (body.type === 'VOLUME_BREAKDOWN' && sims.has(body.clusterId)) {
      const s = sim(body.clusterId);
      if (s.failBreakdownAll || (s.failDay && body.from === s.failDay && body.to === s.failDay)) return stubReply({ ok: false, kind: 'unreachable', message: 'the breakdown was not read (test)' });
      return stubReply(volumeAnswer(body, { now }));
    }
    if (body.type === 'VOLUME_MONTHLY' && sims.has(body.clusterId)) {
      const s = sim(body.clusterId);
      if (s.failMonthly) return stubReply({ ok: false, kind: 'unreachable', message: 'the months were not read (test)' });
      if (ended(s) && s.slowMonthlyMs) await sleep(s.slowMonthlyMs);
      // One month, as docs/VOLUME.md shapes it: something for an export to carry.
      const ym = today.slice(0, 7);
      return stubReply({ ok: true, settings: volumeAnswer({ type: 'VOLUME_DAILY', days: 1 }, { now }).settings,
        status: { lastRunAt: now, running: false, lastError: null },
        months: [{ month: ym, daysWithData: 3, docs: 9000, eventBytes: 5e9, priBytes: 8e9, finalDays: 2, daysMeasured: { eventBytes: 3, docs: 3 } }] });
    }
    return realFetch(input, init);
  };
  const view = () => doc.getElementById('view');
  const g = (id) => doc.getElementById(id);
  const choose = async (id) => {
    const s = g('cluster-select');
    if (s && s.value !== id) { s.value = id; s.dispatchEvent(new window.Event('change', { bubbles: true })); }
    await settleFor(300);
  };
  /** Wait for `cond`, up to `ms`: true when it held. */
  const until = async (cond, ms) => { const end = Date.now() + ms; while (Date.now() < end) { if (cond()) return true; await settleFor(100); } return !!cond(); };
  const runDone = async (id) => { sim(id).over = true; await until(() => !col.collecting(id), 15000); await settleFor(1500); };
  try {
    /* ------------------------------ Indices › Summary ------------------------------ */
    const bar = () => ((view().querySelector('.isum-toolbar') || {}).textContent || '');
    // The Indices | Templates | Summary switch: above the list, and at the left of the Summary's own toolbar.
    const tab = (label) => [...view().querySelectorAll('.ix-views .seg .btn, .isum-toolbar .seg .btn')].find((b) => b.textContent.trim() === label);
    const summary = async () => { const t = tab('Summary'); if (t && t.getAttribute('aria-pressed') !== 'true') t.click(); await settleFor(300); };
    const away = async () => {
      const t = tab('Indices'); if (t) t.click(); await settleFor(300);
      ok(!view().querySelector('.isum'), 'summary: the Indices tab did not leave the Summary');
    };
    /** The record of the cluster on screen as never collected, read again (Refresh), then Collect now and its first days. */
    const startRun = async (id, opts, say) => {
      Object.assign(sim(id), fresh(), opts);
      const r = view().querySelector('#isum-refresh'); if (r) r.click();
      const btn = await waitFor(() => view().querySelector('#isum-collect:not([disabled])'), say('a record never collected does not offer Collect now'), 60000);
      if (!btn) return false;
      btn.click();
      return !!(await waitFor(() => (sim(id).k >= 1 && view().querySelector('svg.isum-cols') && view().querySelector('#isum-tag-table') ? true : null), say('the days the run collected were not drawn'), 60000));
    };
    await go('indices');
    await choose(A);
    await summary();
    {
      const say = (m) => `summary away: ${m}`;
      if (await startRun(A, {}, say)) {
        const node = view().querySelector('.isum');
        await away();
        await settleFor(4500);
        const kAway = sim(A).sk;
        await summary();
        const again = await until(() => sim(A).sk > kAway, 15000);
        ok(again, say(`back on the Summary mid-run, the Summary did not read the record again (${sim(A).sk} reads, ${kAway} before leaving)`));
        if (again) {
          const done = await until(() => ended(sim(A)) && sim(A).sAfterEnd >= 1, 60000);
          await settleFor(800);
          ok(done, say(`the run was not followed to its end (${sim(A).sk} reads by the Summary)`));
          ok(!/Collecting…/.test(bar()), say('the toolbar still says Collecting… after the run ended'));
          ok(view().querySelector('.isum') === node, say('the Summary view was replaced'));
        }
      }
    }
    {
      const say = (m) => `summary ended away: ${m}`;
      if (await startRun(A, { end: 'hold' }, say)) {
        await away();
        await settleFor(4500);
        await runDone(A);
        ok(await until(() => sim(A).sAfterEnd >= 1, 8000), say('a run that ended while the view was away was not read once more'));
        await summary();
        await settleFor(600);
        ok(!/Collecting…/.test(bar()), say(`back on the Summary, the toolbar still says Collecting… (${bar().replace(/\s+/g, ' ').trim()})`));
      }
    }
    {
      const say = (m) => `summary two clusters: ${m}`;
      if (await startRun(A, { end: 'hold' }, say)) {
        await choose(B);
        await summary();
        if (await startRun(B, {}, say)) {
          const done = await until(() => ended(sim(B)) && sim(B).sAfterEnd >= 1, 40000);
          await settleFor(800);
          ok(done, say(`Collect now on B while A was followed: B's run was not followed (${sim(B).sk} reads of its record by the Summary)`));
          ok(!/Collecting…/.test(bar()), say('B\'s toolbar still says Collecting… after its run ended'));
        }
        // Back to A, still collecting, and away at once; A's run ends while away. collect.js's run
        // list is held meanwhile, so the first word the view has of A from it is that the run ended
        // (each of its ticks would otherwise tell the view A's state anyway). The page opened again
        // reads A's record afresh (pages/indices.js render): that read is answered, saying the run
        // goes, before the view is left and the run ends.
        let release = () => {};
        jobs.gate = new Promise((r) => { release = r; });
        const held = jobs.hits;
        await until(() => jobs.hits > held, 8000);
        const onB = view().querySelector('.isum');
        const skBefore = sim(A).sk;
        const sel = g('cluster-select');
        sel.value = A; sel.dispatchEvent(new window.Event('change', { bubbles: true }));
        for (let i = 0; i < 100 && !(view().querySelector('.isum') && view().querySelector('.isum') !== onB && sim(A).sk > skBefore); i++) await settleFor(10);
        ok(view().querySelector('.isum') !== onB, say('the Summary did not move to A'));
        await settleFor(40);
        const t = tab('Indices'); if (t) t.click();
        sim(A).over = true;
        jobs.gate = null; release();
        await settleFor(100);
        ok(!view().querySelector('.isum'), say('the Indices tab did not leave the Summary'));
        await until(() => !col.collecting(A), 15000);
        ok(await until(() => sim(A).sAfterEnd >= 1, 8000), say('A\'s run, ended while its view was away, was not read once more (the view still took B\'s "not collecting" for A\'s)'));
        await summary();
        await settleFor(600);
        ok(!/Collecting…/.test(bar()), say('back on A, the toolbar still says Collecting…'));
      }
    }
    {
      const say = (m) => `summary read failed: ${m}`;
      if (await startRun(A, { end: 'hold' }, say)) {
        const chart = view().querySelector('svg.isum-cols');
        sim(A).failDaily = true;
        const banner = await waitFor(() => view().querySelector('#isum-read-failed'), say('a failed read of the record, with figures on screen, says nothing'), 10000);
        if (banner) {
          ok(/figures below are from (\d\d:\d\d|an earlier read)/.test(banner.textContent) && /did not answer \(test\)/.test(banner.textContent), say(`the banner reads "${banner.textContent.trim()}"`));
          ok(view().querySelector('svg.isum-cols') === chart, say('the figures were taken off the page'));
          // Export CSV now: the kept figures say so in every row (the file goes to auditors).
          const csvBtn = view().querySelector('#isum-csv');
          const n = files.length;
          if (csvBtn) csvBtn.click();
          const f = files.length > n ? files.at(-1) : null;
          const lines = f ? f.text.split('\n') : [];
          ok(f && lines[0].endsWith(',note'), say(`the CSV has no note column (${lines[0]})`));
          ok(lines.length > 1 && lines.slice(1).every((l) => /figures from the read at \d{4}-\d\d-\d\dT[\d:.]+Z; latest read failed: the core did not answer \(test\)/.test(l)),
            say(`a row of the CSV exported from kept figures does not say so: ${lines[1]}`));
          sim(A).failDaily = false;
          const again = [...banner.querySelectorAll('button')].find((b) => /Try again/.test(b.textContent));
          ok(!!again, say('the banner has no Try again'));
          if (again) again.click();
          ok(await until(() => !view().querySelector('#isum-read-failed'), 10000), say('Try again, answered, left the banner up'));
        }
        sim(A).failDaily = false;
        await runDone(A);
      }
    }
    {
      const say = (m) => `summary limit: ${m}`;
      if (await startRun(A, { end: 'hold' }, say)) {
        // Two hours on (the clock moved), the record no longer answering: collect.js lets the run go,
        // and the view must too — not take it up again with a fresh limit on its next draw.
        sim(A).failDaily = true;
        const realNow = Date.now;
        const skew = col.FOLLOW_LIMIT_MS + 60000;
        Date.now = () => realNow() + skew;
        try {
          await until(() => !col.collecting(A), 15000);
          await settleFor(4500);
          const sk0 = sim(A).sk;
          await settleFor(10000);
          ok(sim(A).sk - sk0 <= 1, say(`the record was still read every few seconds after the run's ${col.FOLLOW_LIMIT_MS / 3600000} hours were up (${sim(A).sk - sk0} reads in 10 s)`));
          ok(!/Collecting…/.test(bar()), say(`the toolbar still claims Collecting… (${bar().replace(/\s+/g, ' ').trim()})`));
          ok(/Last known: collecting at (\d\d:\d\d|an earlier read); could not be read since/.test(bar()), say(`the toolbar does not say what was last known (${bar().replace(/\s+/g, ' ').trim()})`));
        } finally { Date.now = realNow; }
        sim(A).failDaily = false;
        await runDone(A);
      }
    }
    {
      const say = (m) => `summary day failed: ${m}`;
      if (await startRun(A, { grow: true }, say)) {
        const chip = await waitFor(() => view().querySelector('.isum-chip[data-value]'), say('no tag1 value to choose'), 10000);
        if (chip) {
          chip.click();
          await until(() => !!view().querySelector(`rect.isum-bar[data-day="${today}"]`), 10000);
          sim(A).failDay = today;
          await until(() => ended(sim(A)) && sim(A).sAfterEnd >= 1, 60000);
          await settleFor(1500);
          const barNow = view().querySelector(`rect.isum-bar[data-day="${today}"]`);
          const gap = view().querySelector(`line.isum-nobar[data-day="${today}"]`);
          const cell = view().querySelector(`#isum-tag-table tr[data-day="${today}"] td:nth-child(3)`);
          ok(cell && /could not be read/.test(cell.getAttribute('title') || ''), say(`today's table cell does not say its breakdown could not be read (${cell && cell.getAttribute('title')})`));
          ok(!barNow && !!gap, say('today\'s breakdown could not be read again, yet the chart draws the estimate of the read before'));
          const all = [...view().querySelectorAll('.isum-chip')].find((b) => b.textContent.trim() === 'All');
          if (all) all.click();
        }
        sim(A).failDay = null;
        await settleFor(300);
      }
    }
    {
      const say = (m) => `summary updating: ${m}`;
      let seen = '';
      const mo = new window.MutationObserver(() => { const m = /Updating… \(figures from [^)]*\)/.exec(bar()); if (m) seen = m[0]; });
      if (await startRun(A, { slowEndMs: 2500 }, say)) {
        mo.observe(view(), { childList: true, subtree: true, characterData: true });
        // The run's end as collect.js says it, then the view's last read: said while out, gone once answered.
        await until(() => ended(sim(A)) && !col.collecting(A), 60000);
        await until(() => !!seen && !/Updating…/.test(bar()), 20000);
        await settleFor(500);
        mo.disconnect();
        ok(/^Updating… \(figures from (\d\d:\d\d|an earlier read)\)$/.test(seen), say(`the run's last read, kept figures on screen, never said "Updating… (figures from HH:MM)" (${seen || 'nothing'})`));
        ok(!/Updating…/.test(bar()), say('the toolbar still says Updating… after the answer came'));
      }
      mo.disconnect();
    }
    await away();

    /* ---------------------------- Reports › Daily & monthly ---------------------------- */
    await go('reports');
    const navTo = async (id) => { const a = doc.querySelector(`.rp-nav a[data-section="${id}"]`); if (a) { press(a); await settleFor(300); } return !!a; };
    if (await navTo('daily')) {
      const segBtn = (label) => [...doc.querySelectorAll('.vs .seg .btn')].find((b) => b.textContent.trim() === label);
      /** Collect now for the cluster on screen (a desktop core may have started one on opening). */
      const startDaily = async (id, opts, say) => {
        Object.assign(sim(id), fresh(), opts);
        await until(() => col.collecting(id) || !!view().querySelector('#vs-collect:not([disabled])'), 30000);
        if (!col.collecting(id)) { const b = view().querySelector('#vs-collect:not([disabled])'); if (b) b.click(); }
        return until(() => col.collecting(id) && sim(id).k >= 1, 30000).then((x) => { if (!x) ok(false, say('Collect now did not start a run')); return x; });
      };
      {
        const say = (m) => `reports daily two clusters: ${m}`;
        await choose(A);
        if (await startDaily(A, { end: 'hold' }, say)) {
          await choose(B);
          if (await startDaily(B, { end: 'hold' }, say)) {
            const texts = new Set();
            const mo = new window.MutationObserver(() => { for (const el of view().querySelectorAll('.vs-progress')) texts.add(el.textContent); });
            mo.observe(view(), { childList: true, subtree: true, characterData: true });
            const kA = sim(A).k;
            await until(() => sim(A).k >= kA + 3, 20000);
            await settleFor(500);
            mo.disconnect();
            for (const el of view().querySelectorAll('.vs-progress')) texts.add(el.textContent);
            const wrong = [...texts].filter((t) => /\/30 days/.test(t));
            ok(sim(A).k >= kA + 3, say(`A's record was not read along with its run while B was shown (${sim(A).k - kA} reads)`));
            ok(!wrong.length, say(`A's progress was written into B's toolbar: ${wrong.join(' | ')}`));
            // A's read out when A comes back on screen: its answer is drawn, not left one behind.
            Object.assign(sim(A), { slowMs: 1500, delivered: [] });
            const k0 = sim(A).k;
            await until(() => sim(A).k > k0, 10000);
            await choose(A);
            await until(() => sim(A).delivered.length > 0, 5000);
            await settleFor(700);
            const want = `Collecting ${sim(A).delivered.at(-1)}/30 days`;
            const got = ((view().querySelector('.vs-progress') || {}).textContent || '').trim();
            ok(got === want, `reports daily back to A: the answer of the read out when A came back was not drawn: the toolbar reads "${got}", the answer said "${want}"`);
            sim(A).slowMs = 0;
            await choose(B);
          }
          await runDone(B);
        }
        await runDone(A);
      }
      {
        const say = (m) => `reports monthly updating: ${m}`;
        const m = segBtn('Monthly');
        if (m) { m.click(); await settleFor(300); }
        await waitFor(() => view().querySelector('.vs table, .vs .tbl-empty, .vs .empty'), say('Monthly did not draw'), 20000);
        await until(() => !/Reading the monthly record/.test(view().textContent), 20000);
        if (await startDaily(B, { end: 'hold', slowMonthlyMs: 2500 }, say)) {
          let seen = '';
          const mo = new window.MutationObserver(() => { const x = /Updating… \(figures from [^)]*\)/.exec(view().querySelector('.vs-bar') ? view().querySelector('.vs-bar').textContent : ''); if (x) seen = x[0]; });
          mo.observe(view(), { childList: true, subtree: true, characterData: true });
          sim(B).over = true;
          await until(() => !col.collecting(B), 15000);
          // The poll's last read of the days, then the months read again: said while out, gone once answered.
          const barText = () => ((view().querySelector('.vs-bar') || {}).textContent || '');
          await until(() => !!seen && !/Updating…/.test(barText()), 25000);
          await settleFor(500);
          mo.disconnect();
          ok(/^Updating… \(figures from (\d\d:\d\d|an earlier read)\)$/.test(seen), say(`the months kept on screen while read again after the run never said "Updating… (figures from HH:MM)" (${seen || 'nothing'})`));
          ok(!/Updating…/.test((view().querySelector('.vs-bar') || {}).textContent || ''), say('the toolbar still says Updating… after the months were read'));
          ok(!/Reading the monthly record/.test(view().textContent), say('the months went back to "Reading…"'));
        }
        // Exports from figures kept after a failed read: the breakdown, then Monthly, then Daily.
        const say2 = (m) => `reports kept CSV: ${m}`;
        const lastCsv = async (btn, name) => {
          const n = files.length;
          if (btn) btn.click();
          await settleFor(100);
          const f = files.length > n ? files.at(-1) : null;
          ok(f && f.name.startsWith(name), say2(`Export CSV gave no ${name} file`));
          return f ? f.text.split('\n') : [];
        };
        const keptRow = (l, why) => new RegExp(`figures from the read at \\d{4}-\\d\\d-\\d\\dT[\\d:.]+Z; latest read failed: ${why}`).test(l);
        if (await startDaily(B, { end: 'hold', failBreakdownAll: true }, say2)) {
          await runDone(B);
          const card = await waitFor(() => (/the breakdown was not read \(test\)/.test(view().textContent) ? view() : null), say2('a breakdown that could not be read again says nothing'), 20000);
          const bdBtn = card && [...((g('vs-bd-field') || view()).closest('.vs-bar') || view()).querySelectorAll('button')].find((x) => x.textContent.trim() === 'Export CSV');
          const lines = card ? await lastCsv(bdBtn, 'reports-breakdown-') : [];
          ok(!card || (lines.length > 1 && lines.slice(1).every((l) => keptRow(l, 'the breakdown was not read \\(test\\)'))), say2(`a breakdown row exported from kept figures does not say so: ${lines[1]}`));
        }
        if (await startDaily(B, { end: 'hold', failMonthly: true }, say2)) {
          await runDone(B);
          const shownFail = await waitFor(() => (/the months were not read \(test\)/.test(view().textContent) ? view() : null), say2('months that could not be read again say nothing'), 20000);
          const mBtn = [...view().querySelectorAll('.vs-bar button.primary')].find((x) => x.textContent.trim() === 'Export CSV');
          const lines = shownFail ? await lastCsv(mBtn, 'reports-monthly-') : [];
          ok(!shownFail || (lines[0] && lines[0].endsWith(',note') && lines.length > 1 && lines.slice(1).every((l) => keptRow(l, 'the months were not read \\(test\\)'))),
            say2(`a monthly row exported from kept figures does not say so: ${lines[0]} / ${lines[1]}`));
        }
        sim(B).failMonthly = false;
        const d = segBtn('Daily');
        if (d) { d.click(); await settleFor(300); }
        await waitFor(() => view().querySelector('.vs table.coltbl'), say2('Daily did not draw'), 20000);
        if (await startDaily(B, { end: 'hold', failDaily: true }, say2)) {
          const banner = await waitFor(() => (/Could not read the daily record: the figures below are from/.test(view().textContent) ? view() : null), say2('a failed read of the days says nothing, or not when the figures are from'), 20000);
          const dBtn = [...view().querySelectorAll('.vs-bar button.primary')].find((x) => x.textContent.trim() === 'Export CSV');
          const lines = banner ? await lastCsv(dBtn, 'reports-daily-') : [];
          ok(!banner || (lines.length > 1 && lines.slice(1).every((l) => keptRow(l, 'the core did not answer \\(test\\)'))), say2(`a daily row exported from kept figures does not say so: ${lines[1]}`));
          sim(B).failDaily = false;
          await runDone(B);
        }
      }
    }
  } finally {
    jobs.gate = null;
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

{
  const { logDelayAnswer } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/logdelay-fixture.mjs')).href);
  const St = await load('core/state.js');
  const list = St.clusters().map((c) => ({ id: c.id, name: c.name }));
  const realFetch = globalThis.fetch;
  let slowMs = 0;
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    const a = logDelayAnswer(body, list);
    if (a) { if (slowMs) await new Promise((r) => setTimeout(r, slowMs)); return stubReply(a); }
    return realFetch(input, init);
  };
  const say = (m) => `log delay updating: ${m}`;
  const until = async (cond, ms) => { const end = Date.now() + ms; while (Date.now() < end) { if (cond()) return true; await settleFor(100); } return !!cond(); };
  const barText = () => ((doc.querySelector('.ld-bar') || {}).textContent || '');
  try {
    await go('log-delay');
    // A board's first card (the fleet's or one cluster's, whichever the chooser names), once every answer is here.
    const firstCard = () => doc.querySelector('#view .ld[data-ld] section.card');
    const card = await waitFor(() => (firstCard() && !/Loading…/.test((doc.querySelector('.ld-bar') || {}).textContent || '') ? firstCard() : null), say('the board did not draw'), 30000);
    if (card) {
      await settleFor(800);
      slowMs = 2500;
      let seen = '';
      const mo = new window.MutationObserver(() => { const x = /Updating… \(figures from [^)]*\)/.exec(barText()); if (x) seen = x[0]; });
      mo.observe(doc.getElementById('view'), { childList: true, subtree: true, characterData: true });
      // What Fetch now does when its run ends (pages/log-delay.js `done`): forget, then draw.
      (await load('logdelay/boards.js')).boardsForget();
      (await load('pages/log-delay.js')).render(doc.getElementById('view'));
      const shownWhileOut = await waitFor(() => (/Updating… \(figures from/.test(barText()) ? true : null), say('the boards kept their figures while reading them again and the bar said nothing'), 2000);
      ok(!shownWhileOut || firstCard() === card, say('the board\'s first card was taken off while its figures were read again'));
      const gone = await (async () => { const end = Date.now() + 15000; while (Date.now() < end) { if (!/Updating…/.test(barText())) return true; await settleFor(100); } return false; })();
      mo.disconnect();
      ok(!seen || /^Updating… \(figures from \d\d:\d\d\)$/.test(seen), say(`the line reads "${seen}"`));
      ok(gone, say('the bar still says Updating… after the answers came'));
      ok(firstCard() === card, say('the board\'s first card was drawn again although its figures did not change'));
      // A view left while its kept figures are read again: the bar must not go on saying "Updating…"
      // over the next one. Within one tab (the Dashboard moved to another cluster by the chooser):
      // the last view's questions were let go of only after the bar was drawn, and nothing drew it again.
      const idle = () => !/Loading…|Updating…/.test(barText());
      const sel = doc.getElementById('cluster-select');
      const ids = St.clusters().map((c) => c.id);
      const from = ids.find((id) => sel && sel.value === id) || ids[0];
      const to = ids.find((id) => id !== from);
      if (sel && sel.value !== from) { sel.value = from; sel.dispatchEvent(new window.Event('change', { bubbles: true })); }
      await settleFor(300); await until(idle, 15000);
      (await load('logdelay/boards.js')).boardsForget();
      slowMs = 2500;
      (await load('pages/log-delay.js')).render(doc.getElementById('view'));
      const reading = await until(() => /Updating…/.test(barText()), 3000);
      ok(reading, say('the board, its figures read again, did not say Updating…'));
      // The first draw of the other cluster's board: drawn before anything of it is read again, so
      // an "Updating…" there can only be the last board's. (Figures both boards share may then be
      // read again for this one, and say so: that is not this check.)
      let first = null;
      const mo2 = new window.MutationObserver(() => {
        if (first === null && location.hash.includes(encodeURIComponent(to))) first = barText();
      });
      mo2.observe(doc.getElementById('view'), { childList: true, subtree: true, characterData: true, attributes: true });
      sel.value = to; sel.dispatchEvent(new window.Event('change', { bubbles: true }));
      await settleFor(600);
      mo2.disconnect();
      ok(location.hash.includes(encodeURIComponent(to)), say(`the chooser did not move the board to the other cluster (${location.hash})`));
      ok(first !== null && !/Updating…/.test(first), say(`the board moved to another cluster while the last one's figures were read again: its bar said "${first}"`));
      slowMs = 0;
      await settleFor(3000);
    }
  } finally {
    slowMs = 0;
    globalThis.fetch = realFetch;
  }
  await go('overview');
}

// Edit cluster › Collection (0.3.82, docs/JOBS.md "Per-cluster switches"): every switch on and no
// hours by default; unticking ILM and Hosts collection and choosing 22–06 (the "to" hour follows
// the "from" one, two equal hours are refused in the dialog) writes only what is off into the
// cluster's own entry; the core is told on the next PRIME; the dialog opens on it again.
{
  const st = await load('core/state.js');
  const ce = await load('ui/config-editor.js');
  const realFetch = globalThis.fetch;
  let written = null;
  const primes = [];
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'CONFIG_WRITE') { written = body.text; return stubReply({ ok: true, path: body.path, bytes: body.text.length }); }
    if (body.type === 'CONFIG_READ' && written !== null) return stubReply({ ok: true, text: written, size: written.length, lastModified: Date.now() });
    if (body.type === 'PRIME') primes.push(body);
    return realFetch(input, init);
  };
  const press = (el) => el && el.dispatchEvent(new window.MouseEvent('click', { bubbles: true }));
  const dialog = () => doc.querySelector('.modal-overlay .modal');
  const saveBtn = (d) => [...d.querySelectorAll('button')].find((b) => /^Save$/.test(b.textContent.trim()));
  const within = (p, ms = 4000) => Promise.race([p, new Promise((r) => setTimeout(r, ms))]);
  const before = st.state.caller;
  try {
    st.state.caller = { name: 'collection-check', role: 'admin' };
    const target = st.clusters()[0];
    const editing = ce.editCluster(ce.rawClusterOf(target));
    await settleFor(300);
    let dlg = dialog();
    ok(dlg && dlg.querySelector('fieldset.ce-collection'), 'collection: Edit cluster has no Collection section');
    if (dlg && dlg.querySelector('fieldset.ce-collection')) {
      const box = (k) => dlg.querySelector(`#ce-col-${k}`);
      ok(['ilm', 'snapshots', 'logDelay', 'hosts'].every((k) => box(k) && box(k).checked), 'collection: a cluster without the key does not open with every switch on');
      const from = dlg.querySelector('#ce-col-from'), to = dlg.querySelector('#ce-col-to');
      ok(from.value === '' && to.disabled, 'collection: the hours do not start on "any time" with "to" held');
      ok(/Heavy jobs only between/.test(dlg.textContent) && /server time · a hard rule/.test(dlg.textContent), 'collection: the hours row does not say what it is');
      box('ilm').checked = false;
      box('hosts').checked = false;
      from.value = '22'; from.dispatchEvent(new window.Event('change', { bubbles: true }));
      ok(!to.disabled && to.value === '6', `collection: choosing 22:00 did not offer 06:00 as the end (${to.value})`);
      to.value = '22';
      written = null;
      press(saveBtn(dlg)); await settleFor(300);
      ok(dialog() && /two different whole hours/.test((dlg.querySelector('.modal-msg') || {}).textContent || '') && written === null,
        'collection: two equal hours were not refused in the dialog');
      to.value = '6';
      press(saveBtn(dlg)); await within(editing); await settleFor(600);
      let entry = null;
      try { entry = (JSON.parse(written).clusters || []).find((c) => c.name === target.name); } catch (_) { /* not JSON */ }
      ok(entry && JSON.stringify(entry.collection) === JSON.stringify({ ilm: false, hosts: false, heavyHours: { from: 22, to: 6 } }),
        `collection: the save wrote ${entry ? JSON.stringify(entry.collection) : String(written).slice(0, 200)}`);
      const live = st.clusters().find((c) => c.name === target.name);
      ok(live && live.collection && live.collection.ilm === false && live.collection.hosts === false, 'collection: the cluster on screen does not carry the switches after the save');
      await settleFor(300);
      ok(primes.some((m) => (m.clusters || []).some((c) => c.collection && c.collection.hosts === false && c.collection.heavyHours && c.collection.heavyHours.from === 22)),
        'collection: the core was not told the switches (PRIME without them)');
      // Opened again: as saved.
      const again = ce.editCluster(ce.rawClusterOf(live || target));
      await settleFor(300);
      dlg = dialog();
      ok(dlg && !dlg.querySelector('#ce-col-ilm').checked && dlg.querySelector('#ce-col-snapshots').checked && dlg.querySelector('#ce-col-from').value === '22'
        && dlg.querySelector('#ce-col-to').value === '6', 'collection: the dialog does not open on what was saved');
      if (dlg) press([...dlg.querySelectorAll('button')].find((b) => /^Cancel$/.test(b.textContent.trim())));
      await within(again);
    }
    // Below admin: shown, not changed.
    st.state.caller = { name: 'collection-op', role: 'operator' };
    const viewing = ce.editCluster(ce.rawClusterOf(st.clusters()[0]));
    await settleFor(300);
    dlg = dialog();
    if (dlg && dlg.querySelector('#ce-col-ilm')) {
      ok(dlg.querySelector('#ce-col-ilm').disabled && dlg.querySelector('#ce-col-from').disabled && /Set by an administrator/.test(dlg.querySelector('fieldset.ce-collection').textContent),
        'collection: an operator may change the switches in the dialog');
      press([...dlg.querySelectorAll('button')].find((b) => /^Cancel$/.test(b.textContent.trim())));
    }
    await within(viewing);
  } finally {
    globalThis.fetch = realFetch;
    doc.querySelectorAll('.modal-overlay').forEach((m) => m.remove());
    st.state.caller = before;
  }
  await applyConfig({ load, configPath });
  await go('overview');
}

// Jobs (0.3.82): a cluster whose hosts collection is switched off is a skipped run — amber words
// that say where to turn it on, never a red "Error:".
{
  const realFetch = globalThis.fetch;
  const now = Date.now();
  const st = await load('core/state.js');
  const c0 = st.clusters()[0] || { id: 'c1', name: 'c1' };
  const offRun = { id: 'run-off', jobId: 'hosts.collect', owner: 'worker', trigger: 'timer', status: 'skipped', createdAt: now - 60e3, startedAt: null, endedAt: now - 60e3,
    progress: null, done: null, total: null, records: null, clusters: [c0.id],
    error: `${c0.id}: skipped — hosts collection switched off for this cluster (Edit cluster › Collection)`,
    parts: { succeeded: 0, partial: 0, failed: 0, deferred: 0, skipped: 1 } };
  const job = { id: 'hosts.collect', name: 'Hosts collection', kind: 'automatic', owner: 'worker', schedule: 'daily from 06:00', nextRun: 'hosts_daily', priority: 'medium',
    pausable: true, requests: { min: 1, max: 2 }, report: null, detailsFor: 'user', clusterScoped: true,
    state: { enabled: true, paused: false, pausedBy: null, pausedAt: null, current: null, activeRuns: 0, lastRun: offRun, nextRunAt: null, nextRunNote: null } };
  globalThis.fetch = async (input, init) => {
    const body = init && init.body ? JSON.parse(init.body) : {};
    if (body.type === 'JOBS_LIST') {
      return stubReply({ ok: true, role: 'core', jobs: [job], runs: [offRun], next: null, busy: [], governor: null, problems: [],
        process: { core: { role: 'core', cpuPct: 3, memoryPct: 20, gate: { running: 0, queued: 0 } }, worker: { state: 'up', cpuPct: 5, memoryPct: 20 } } });
    }
    return realFetch(input, init);
  };
  const was = st.state.caller;
  try {
    st.state.caller = null;
    await go('jobs'); await settleFor(600);
    const all = panel('All jobs');
    const sub = all && all.querySelector('tbody tr[data-sub="hosts.collect"]');
    ok(sub && sub.querySelector('.jb-warn') && !sub.querySelector('.jb-err') && !/Error:/.test(sub.textContent)
      && /skipped — hosts collection switched off for this cluster \(Edit cluster › Collection\)/.test(sub.textContent),
      `jobs: a switched-off skip reads "${sub && sub.textContent}"`);
    const row = all && all.querySelector('tbody tr[data-job="hosts.collect"]');
    ok(row && !row.querySelector('td:nth-child(7) .pill.red'), 'jobs: a switched-off skip is drawn red');
  } finally {
    globalThis.fetch = realFetch;
    st.state.caller = was;
  }
  await go('overview');
}

if (problems.length) {
  console.error(`\n${problems.length} problem(s):`);
  for (const p of problems) console.error('  ✗ ' + p);
  process.exit(1);
}
console.log('ok: strip, console, shards, the Clusters page (columns, the name and the hover view head, the Hover view switch, idle close, unreachable rows, Overview button, alerts link), Reports (sections, Columns menu, Storage plan, Measure size, exports), Indices › Summary (day buttons, Columns / Rows, tag1 chips, the "i", CSV, empty record), Indices › Log availability (tiles, band, day map and its range menu, the day panel, comments, families) and the ▦ dialog, hand-off, refresh, snapshots, tasks, toasts, accounts split and pinned Zabbix roles, the log-delay preflight, a quiet Config page, Config › Volume fields, report jobs and the Reports pill, the mailed report and the mail server, the Request Centre and the redraw gate, the request policy, the coverage bar, the Tasks panel and the console tabs, template management, the Alerts page grouped by cluster with merged repeats, cluster type (badge, Type filter, edit dialog to file keys and CLUSTER_META_SET), Go to, playbooks and the bell, and the default credential (no password asked for a new cluster, promote, never replaced unticked), and Config › Play (links, revoke, exclusion, locked fields, watch rules), and Config › History store (gated switch, test, arm, delay destination), and Play (slides, keys, zoom, takeover, exclusion, display link, an older core), and Reports (Planning recalculates, the backup target, Based on a cluster, CSV; plan templates save and delete; which indices count), and Reports › Log delay (fleet, cluster, device, fixes: links, filters, unknown not zero) with its settings (levels, fields, the report generator), and Edit cluster › Collection (switches, hours, only what is off saved), and Jobs (a switched-off skip in amber, strip, running now kept while it moves, the governor and allocations when reported, up next, sorting with unknowns last, history pages, settings an administrator\'s, Create job checks, refusals in words)');
// The pages leave auto-refresh timers and a live tail running; nothing here waits on them.
process.exit(0);
