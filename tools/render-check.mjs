#!/usr/bin/env node
/**
 * Render every UI page against a running dev bridge and fail on the first exception.
 *
 * `check-ui.mjs` resolves imports statically, which cannot see a reference to something
 * that was never imported at all — a stale `workerStatus()` left behind by a refactor
 * looks fine until the page is actually drawn and the operator gets a blank screen.
 * This draws all of them.
 *
 *   cargo run -p elasticpro-core --features bridge --bin elasticpro-bridge -- ui 8765 &
 *   node tools/render-check.mjs --config path/to/config_cluster.json
 *   node tools/render-check.mjs --config path/to/config_cluster.json --direct   # the fallback path
 *
 * Needs jsdom (`npm i jsdom`); it exits 0 with a notice when jsdom is absent — unless CI is
 * set or `--require-jsdom` is passed, and then it fails (a skip has read as a pass before).
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { findJsdom, jsdomMissing, bootApp, applyConfig } from './lib/jsdom-app.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const UI = path.join(ROOT, 'ui');

// jsdom is resolved from the repo, the working directory, or $RENDER_CHECK_MODULES, so it
// can live outside the project and Node stays out of the app's own build.
let JSDOM;
{
  const { entry, paths } = findJsdom([ROOT, process.cwd()]);
  if (!entry) {
    jsdomMissing('render-check', paths);
  }
  ({ JSDOM } = await import(pathToFileURL(entry).href));
}

const arg = (name, fallback) => {
  const i = process.argv.indexOf(name);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
};
const bridgeUrl = arg('--bridge', 'http://127.0.0.1:8765');
const configPath = arg('--config', '');

try {
  const ping = await fetch(`${bridgeUrl}/bridge`, {
    method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"type":"PING"}',
  });
  if (!ping.ok) throw new Error(`HTTP ${ping.status}`);
} catch (e) {
  console.error(`render-check: no dev bridge at ${bridgeUrl} (${e.message})`);
  console.error('  start one with: cargo run -p elasticpro-core --features bridge --bin elasticpro-bridge -- ui 8765');
  process.exit(1);
}

/* ------------------------------- a browser-ish global scope ------------------------------- */

const { window, errors, load, restoreConsole } = await bootApp({ JSDOM, uiRoot: UI, bridgeUrl, fleet: !process.argv.includes('--direct') });

/* ------------------------------------- drive the app -------------------------------------- */

let configured = false;

if (configPath) {
  const { config, fleet } = await applyConfig({ load, configPath });
  configured = config.clusters.length > 0;
  // Run it both ways: without --direct the pages read the core's fleet cache (when the
  // bridge runs its poller); with it, they take the direct path an older core gets.
  console.log(`render-check: data path — ${fleet ? 'fleet cache (FLEET_STATE / CLUSTER_DATASET)' : 'direct (one ES request per figure)'}`);
} else {
  console.log('render-check: no --config given — pages will draw their "no cluster" state only');
}

// play: the wall display (docs/PLAY.md). Drawn against whatever core this is — an older one
// has no PLAY_* messages, and Play must still draw, saying what is missing.
// reports: one page of seven sections (docs/REPORTS.md), each drawn from its own route. Log delay
// moved to the Log Delay page (0.3.60): its Reports entry is a link there, not a section.
const REPORT_SECTIONS = ['overview', 'daily', 'hosts', 'capacity', 'measure', 'planning', 'exports'];
// The Log Delay page (docs/LOGDELAY.md): every view — the fleet, its Summary (every cluster, one cluster), the fixes, one cluster, a device the
// store does not hold (a fresh data directory has none, which must say so rather than draw blank),
// Live (the merged Live Watch and Live logs; its old Live Watch address, and one device named by the address).
const LD_FIRST = configured ? ((await load('core/state.js')).clusters()[0] || null) : null;
const LD_VIEWS = ['log-delay', 'log-delay/summary', 'log-delay/devices', 'log-delay/fixes', 'log-delay/watch', 'log-delay/live',
  ...(LD_FIRST ? [`log-delay/cluster/${encodeURIComponent(LD_FIRST.id)}`, `log-delay/summary/${encodeURIComponent(LD_FIRST.id)}`, `log-delay/device/${encodeURIComponent(LD_FIRST.id)}/no-such-device`,
    `log-delay/live/${encodeURIComponent(LD_FIRST.id)}/fw-core-02`] : [])];
// The old addresses still open the Log Delay page, on the matching view: `#/<old>` → the view it names.
const LD_MOVED = [['reports/log-delay', 'fleet'], ['reports/log-delay/fixes', 'devices'], ['logs', 'live'],
  ...(LD_FIRST ? [[`reports/log-delay/cluster/${encodeURIComponent(LD_FIRST.id)}`, 'cluster']] : [])];
// Config-Management (pages/settings.js): every tab it draws itself, each from its own route; and
// the two app pages it hosts as tabs (Automation, Accounts), drawn inside its frame the way the shell
// draws them (hostedPage). The Request Centre is Jobs › Requests (0.3.71): drawn under the Jobs tab row
// (pages/jobs.js hostedPage), at #/jobs/requests and #/jobs/requests/health. A tab the bridge does not support (Data, Backup) is
// left out of the frame by the page itself, which draws the first tab it does have.
const CONFIG_TABS = ['clusters/clusters', 'clusters/creds', 'clusters/trust', 'zabbix/zabbix', 'alerts/triggers',
  'requests/policy', 'reports/fields', 'reports/mail', 'reports/templates', 'play/play', 'system/defaults', 'system/file', 'system/backup'];
const HOSTED = new Set(['automation', 'accounts']);
// `shards`: Summary (was Nodes & shards), one cluster on one screen (0.3.106: Clusters › Overview merged in); drawn on
// the first cluster, as the shell lends it one, and its address is #/shards/<cluster>.
// `indices/docs/logstash-*`: Indices › Documents, the documents of every open logstash index (0.3.68),
// drawn in place of the list from its own address.
// `indices/summary`: Indices › Summary (0.3.71), the index size per day, its record answered from
// tools/lib/volume-fixture.mjs (a fresh data directory has no daily record).
// `indices/availability`: Indices › Log availability (0.3.103), which days are live, backed up or missing.
const PAGES = ['alerts', 'overview', 'indices', 'indices/docs/logstash-*', 'indices/summary', 'indices/availability', 'shards', ...LD_VIEWS, ...LD_MOVED.map(([old]) => `moved:${old}`), 'console', 'snapshots',
  ...REPORT_SECTIONS.map((s) => `reports/${s}`), 'reports/log-delay-link',
  // Jobs (docs/JOBS.md "Jobs page"): three tabs, each its own route, drawn from the bridge's own JOBS_LIST,
  // and Requests — the Request Centre, its own app page — with its ElasticPro health tab.
  'jobs', 'jobs/history', 'jobs/settings', 'jobs/requests', 'jobs/requests/health', 'jobs/requests/cost',
  'automation', 'accounts', 'settings',
  ...CONFIG_TABS.map((t) => `settings/${t}`), 'play'];
const { ldRoute, ldTab } = await load('core/logdelay-report.js');
const view = window.document.createElement('div');
window.document.body.append(view);

const VOLUME_FIXTURE = pathToFileURL(path.join(ROOT, 'tools/lib/volume-fixture.mjs')).href;
let restoreFetch = () => {};
for (const name of PAGES) {
  const before = errors.length;
  try {
    // `moved:<old>`: an old address, drawn by the page it now opens (the shell resolves it the same way).
    const moved = name.startsWith('moved:') ? name.slice(6) : null;
    // `reports/log-delay-link`: the Reports page asked for its Log delay section, which is a link now.
    const linkOnly = name === 'reports/log-delay-link';
    const path = moved ? 'log-delay' : linkOnly ? 'reports/log-delay' : name;
    const [page, section, tab] = path.split('/');
    // Jobs › Requests: the Request Centre (pages/requests.js) under the Jobs tab row, as the shell draws it.
    const jobsHosted = page === 'jobs' && section === 'requests';
    const own = await load(`pages/${jobsHosted ? 'requests' : page}.js`);
    // A page that lives in Config-Management is drawn inside its frame, as the shell does.
    const mod = jobsHosted ? (await load('pages/jobs.js')).hostedPage(own)
      : HOSTED.has(page) ? (await load('pages/settings.js')).hostedPage(page, own) : own;
    while (view.firstChild) view.removeChild(view.firstChild);
    window.history.replaceState(null, '', `#/${moved || name}`);
    if (linkOnly) (await load('core/intent.js')).intent.reports = { section: 'log-delay' };
    // Indices › Summary: the daily record from the fixture, everything else from the bridge.
    if (name === 'indices/summary') {
      const { volumeAnswer } = await import(VOLUME_FIXTURE);
      const real = globalThis.fetch;
      restoreFetch = () => { globalThis.fetch = real; };
      globalThis.fetch = async (input, init) => {
        const body = init && init.body ? JSON.parse(init.body) : {};
        const a = String(body.type || '').startsWith('VOLUME_') ? volumeAnswer(body) : null;
        if (a) { const t = JSON.stringify(a); return { ok: true, status: 200, headers: { get: () => null }, text: async () => t, json: async () => a }; }
        return real(input, init);
      };
    }
    // Log availability shows one cluster, as the shell hands the Indices page one (on All clusters it asks for one).
    let unselect = null;
    if ((name === 'indices/availability' || name === 'shards') && configured) {
      const st = await load('core/state.js');
      if (st.state.selected === 'all' && st.clusters()[0]) { unselect = () => { st.state.selected = 'all'; }; st.state.selected = st.clusters()[0].id; }
    }
    mod.render(view);
    await new Promise((r) => setTimeout(r, section || name === 'shards' ? (name === 'indices/availability' ? 2500 : 900) : 350));
    if (mod.onData) mod.onData();
    await new Promise((r) => setTimeout(r, 150));
    // Summary (was Nodes & shards; board 2A): the board in two regions (0.3.114: the nodes on top, the
    // shards below), the three tabs, the one ↻ for the top bar; the address names the cluster.
    if (name === 'shards' && configured) {
      if (!view.querySelector('.ns-board')) errors.push(`${name}: the board is not drawn`);
      const tabs = [...view.querySelectorAll('.ns-tabs [data-tab]')].map((b) => b.dataset.tab).join(',');
      if (tabs !== 'nodes,indices,tasks') errors.push(`${name}: the tabs read ${tabs || 'nothing'}, not nodes,indices,tasks`);
      if (!view.querySelector('.ns-board > .ns-top') || !view.querySelector('.ns-board > .ns-sbox .ns-shards')) errors.push(`${name}: the board is not the two regions (nodes on top, shards below)`);
      if (!mod.barTools || !mod.barTools().querySelector('#ns-refresh')) errors.push(`${name}: no ↻ for the top bar`);
      if (!/^#\/shards\/./.test(window.location.hash)) errors.push(`${name}: the address ${window.location.hash} does not name the cluster`);
      for (const k of ['cluster', 'nodes', 'indices', 'watermark', 'search', 'devices', 'slm', 'ilm']) if (!view.querySelector(`[data-card="${k}"]`)) errors.push(`${name}: no ${k} card`);
    }
    if (name === 'shards' && mod.onLeave) mod.onLeave();
    // The bottom status strip was removed; no page may bring it back.
    if (window.document.querySelector('#side-foot, .status-strip')) errors.push(`${name}: a bottom status strip is on the page`);
    // Requests › ElasticPro health (docs/HEALTH.md): drawn from the bridge's own SYSTEM_HEALTH.
    if (jobsHosted) {
      const jt = view.querySelector('nav.jb-tabs button[aria-current="page"]');
      if (!jt || jt.dataset.tab !== 'requests') errors.push(`${name}: the Jobs tab row does not mark Requests`);
      const rt = view.querySelector('nav.rq-tabs button[aria-current="page"]');
      if (tab === 'health') {
        if (!rt || rt.dataset.tab !== 'health') errors.push(`${name}: the tab bar does not mark ElasticPro health as the one shown`);
        if (!view.querySelector('.hl-strip .hl-chip[data-part="core"]')) errors.push(`${name}: no status strip with the core`);
        if (!view.querySelector('tr[data-check="core.memory"]')) errors.push(`${name}: no memory check`);
      } else if (tab === 'cost') {
        if (!rt || rt.dataset.tab !== 'cost') errors.push(`${name}: the tab bar does not mark Cost as the one shown`);
      } else if (!rt || rt.dataset.tab !== 'log') errors.push(`${name}: the Request Centre's tab bar does not mark Requests`);
    } else if (page === 'jobs') {
      // Jobs: the tab bar marks the tab shown, the strip is there, and the Jobs tab lists every job.
      const cur = view.querySelector('nav.jb-tabs button[aria-current="page"]');
      if (!cur || cur.dataset.tab !== (section || 'jobs')) errors.push(`${name}: the tab bar does not mark ${section || 'jobs'}`);
      // The strip on History and Settings; on the Jobs tab the graphical view (0.3.77) says it: Now, Health, Runs.
      if (section && !view.querySelector('.jb-strip .jb-chip[data-chip="runs"]')) errors.push(`${name}: no load strip`);
      if (!section && !(view.querySelector('[data-tile="running"]') && view.querySelector('[data-card="health"]') && view.querySelector('[data-card="runs"]'))) {
        errors.push(`${name}: the graphical view (Now, Health, Runs) is not drawn`);
      }
      if (!section && view.querySelectorAll('tr[data-job]').length < 10) errors.push(`${name}: All jobs lists ${view.querySelectorAll('tr[data-job]').length} rows (the registry has 13 jobs)`);
    } else if (page === 'settings' && section) {
      // Config-Management: the menu marks the page, the tab row (when there is one) the tab.
      const item = view.querySelector('.cm-nav .cm-item[aria-current="page"]');
      if (!item || item.dataset.cmPage !== section) errors.push(`${name}: the Config-Management menu does not mark ${section}`);
      const row = view.querySelector('nav.cm-tabs');
      const cur = row && row.querySelector('button[aria-current="page"]');
      if (row && (!cur || cur.dataset.cmTab !== tab)) errors.push(`${name}: the tab row does not mark ${tab}`);
      if (!view.querySelector('.cm-about #cm-version')) errors.push(`${name}: no About card with the version`);
    } else if (page === 'log-delay') {
      // The Log Delay page: the tab of the view the address names is marked, and that view is drawn.
      const r = ldRoute(window.location.hash);
      const want = moved ? LD_MOVED.find(([o]) => o === moved)[1] : r.view;
      if (r.view !== want) errors.push(`${name}: the address opened the ${r.view} view, not ${want}`);
      const on = view.querySelector('.ld-tabs a[aria-current="page"]');
      if (!on || on.dataset.tab !== ldTab(want)) errors.push(`${name}: the tabs do not mark ${ldTab(want)}`);
      const drawn = view.querySelector('.ld[data-ld]');
      if (!drawn || drawn.dataset.ld !== want) errors.push(`${name}: drew ${drawn ? drawn.dataset.ld : 'no view'}, not ${want}`);
      // zone and tag1 are columns of every device and log table the view drew.
      for (const t of view.querySelectorAll('table.tbl')) {
        const heads = [...t.querySelectorAll('thead th')].map((th) => th.textContent.toLowerCase());
        const devices = t.id === 'ld-devices' || t.id === 'ld-cluster-devices' || t.id === 'ld-fix-devices' || t.id === 'ld-watch-devices';
        if (devices && !(heads.some((x) => x.startsWith('zone')) && heads.some((x) => x.startsWith('tag1')))) errors.push(`${name}: table ${t.id} has no zone or tag1 column`);
        // Live's documents: the approved columns (Arrived, Event time, the device and address fields, tag1, Delay, Message).
        if (t.id === 'ld-live-logs' && !heads.some((x) => x.startsWith('tag1'))) errors.push(`${name}: table ${t.id} has no tag1 column`);
      }
    } else if (page === 'indices' && section === 'docs') {
      // Documents inside Indices: the view, its fields panel (from _mapping), rows of hits with
      // the exact total, the rows-per-page picker at its default of 5, and no list underneath.
      const docs = view.querySelector('.docs');
      if (!docs) errors.push(`${name}: the documents view is not drawn`);
      if (view.querySelector('#idx-table')) errors.push(`${name}: the index list is drawn under the documents`);
      if (configured) {
        if (!view.querySelector('.docs-fields button.docs-field')) errors.push(`${name}: the fields panel is empty`);
        const rows = view.querySelectorAll('#docs-table tbody tr[data-id]').length;
        if (rows !== 5) errors.push(`${name}: ${rows} document rows drawn, expected the default page of 5`);
        const sel = view.querySelector('.docs .pager-size select');
        if (!sel || sel.value !== '5') errors.push(`${name}: the documents rows-per-page picker reads ${sel && sel.value}, expected 5`);
        if (!/of [\d,]+ documents/.test((view.querySelector('#docs-meta') || {}).textContent || '')) errors.push(`${name}: no exact total in the meta line`);
      }
    } else if (page === 'indices' && section === 'summary') {
      // Indices › Summary: the tab marked, five tiles, a bar per day of the default 15, the tag1
      // chips and a table row per day. No subtitle line and no "est." anywhere.
      const on = [...view.querySelectorAll('.isum .seg button[aria-pressed="true"]')].map((b) => b.textContent.trim());
      if (!on.includes('Summary') || !on.includes('15d')) errors.push(`${name}: the pressed buttons are ${on.join(' | ')}, want Summary and 15d`);
      if (configured) {
        const tiles = view.querySelectorAll('.isum-tiles .stat').length;
        if (tiles !== 5) errors.push(`${name}: ${tiles} tiles, want 5`);
        const bars = view.querySelectorAll('svg.isum-cols rect.isum-bar').length;
        if (bars !== 15) errors.push(`${name}: ${bars} bars, want 15`);
        if (!view.querySelector('svg.isum-cols polyline.isum-avg')) errors.push(`${name}: no 7-day average line`);
        if (view.querySelectorAll('.isum-chip').length < 7) errors.push(`${name}: the tag1 chips are not drawn`);
        const rows = view.querySelectorAll('#isum-tag-table tbody tr').length;
        if (rows !== 15) errors.push(`${name}: the tag1 table has ${rows} rows, want 15`);
        if (/\best\./.test(view.textContent)) errors.push(`${name}: "est." is on the page`);
        if (view.querySelector('.isum .card > header .sub')) errors.push(`${name}: a card has a subtitle line`);
      }
    } else if (page === 'indices' && section === 'availability') {
      // Indices › Log availability: the tab marked, logstash-* by default, five tiles, a band of
      // periods, six months of days, the periods table, and no warning banner (owner).
      const on = [...view.querySelectorAll('.la-bar .seg button[aria-pressed="true"]')].map((b) => b.textContent.trim());
      if (!on.includes('Log availability')) errors.push(`${name}: the pressed tab is ${on.join(' | ')}, want Log availability`);
      if (configured) {
        const sel = view.querySelector('#la-pattern');
        if (!sel || sel.value !== 'logstash-*') errors.push(`${name}: the pattern reads ${sel && sel.value}, want logstash-*`);
        if (view.querySelectorAll('.la-tiles .la-tile').length !== 5) errors.push(`${name}: ${view.querySelectorAll('.la-tiles .la-tile').length} tiles, want 5`);
        if (!view.querySelector('.la-band .la-seg')) errors.push(`${name}: the timeline band has no period`);
        if (view.querySelectorAll('#la-map .la-mrow[data-ym]').length !== 6) errors.push(`${name}: the day map has ${view.querySelectorAll('#la-map .la-mrow[data-ym]').length} months, want 6`);
        if (!view.querySelector('#la-periods tbody tr')) errors.push(`${name}: the periods table is empty`);
        if (!view.querySelector('#la-missing')) errors.push(`${name}: no Missing days card`);
        if (view.querySelector('#la-page .banner')) errors.push(`${name}: a banner is on the page (the owner wants none)`);
      }
    } else if (linkOnly) {
      const a = view.querySelector('.rp-nav a[data-section="log-delay"]');
      if (!a || a.getAttribute('href') !== '#/log-delay') errors.push(`${name}: the Reports entry for Log delay is not a link to #/log-delay`);
      if (!view.querySelector('#rp-ld-moved[href="#/log-delay"]')) errors.push(`${name}: the Log delay section does not link to the Log Delay page`);
    } else if (section) {
      const on = view.querySelector('.rp-nav a[aria-current="page"]');
      if (!on || on.dataset.section !== section) errors.push(`${name}: the section nav does not mark ${section} as the one shown`);
    }
    // Indices: Indices | Templates | Summary (0.3.71) | Log availability (0.3.103); the line that pointed to Reports is gone.
    if (page === 'indices' && !section && configured) {
      const tabs = [...view.querySelectorAll('.ix-views .seg button')].map((b) => b.textContent.trim());
      if (tabs.join(' | ') !== 'Indices | Templates | Summary | Log availability') errors.push(`indices: the view tabs are ${tabs.join(' | ')}`);
      if (/summary is now in/.test(view.textContent)) errors.push('indices: the old "summary is now in Reports" line is still there');
    }
    if (HOSTED.has(page) && !view.querySelector('.cm-side')) errors.push(`${name}: not drawn inside Config-Management`);
    // Leave the page the way the app does, so a page that re-reads on a timer stops.
    if (mod.onLeave) mod.onLeave();
    restoreFetch(); restoreFetch = () => {};
    if (unselect) unselect();
    const nodes = view.querySelectorAll('*').length;
    const failed = errors.length > before;
    // Without a config the pages correctly draw a single "No cluster selected" node, so
    // the blank-page check only means anything once there is something to render.
    if (!failed && configured && nodes < 3) {
      errors.push(`${name}: rendered only ${nodes} node(s) — the page is effectively blank`);
    }
    console.log(`${errors.length > before ? '✗' : '✓'} ${name.padEnd(17)} ${String(nodes).padStart(5)} nodes`);
  } catch (e) {
    restoreFetch(); restoreFetch = () => {};
    console.log(`✗ ${name.padEnd(10)} THREW: ${e.message}`);
    errors.push(`${name}: ${e.message}`);
  }
}

restoreConsole();
if (errors.length) {
  console.error(`\n${errors.length} problem(s):`);
  for (const e of errors) console.error('  - ' + e);
  process.exit(1);
}
console.log(`\nok: all ${PAGES.length} pages rendered without error`);
// Done: the pages' own pollers (the report-jobs poll Reports › Exports starts, say) would keep
// Node alive until they are stopped, which is not what a check should wait for.
process.exit(0);
