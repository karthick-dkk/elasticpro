/**
 * Page — live indices, with a source picker driven by the index naming pattern.
 *
 * "Source" is the tenant inside an index name (logstash-<source>-YYYY.MM.DD). It is NOT
 * a client: in this app a client is a whole cluster with its own Elasticsearch URL, and
 * one cluster holds many sources.
 */

import { h, mount, $, clear } from '../lib/dom.js';
import { tableSort, sortTh } from '../lib/table-sort.js';
import { nodeCache } from '../lib/keyed.js';
import { bytes, num, compact, dt, ago, toCsv, download } from '../lib/fmt.js';
import { state, client, fetchIndices, activeClusters, datasetFreshness, fleetPolicy } from '../core/state.js';
import { pauseFor } from '../core/policy.js';
import { hideAddress, scrubFresh } from '../core/evidence.js';
import { card, keptCard, pill, table, empty, connectionBanner } from './common.js';
import { navigateTo } from '../core/intent.js';
import { syncWrites } from '../core/writes.js';
import {
  openIndices, closeIndices, deleteIndices, moveShardDialog, indexSettingsDialog,
  maintenance, MAINTENANCE_KINDS,
} from '../ui/index-actions.js';
import { rowMenu, ICON, closeMenus } from '../ui/menu.js';
import { findIndexEverywhere } from '../core/snapshot-verify.js';
import { restoreIndicesDialog, restoreSourceOf } from '../ui/snapshot-dialogs.js';
import { pageSlice, pagerBar } from '../lib/pager.js';
import { freshnessBar } from '../lib/freshness.js';
import { templatesView } from '../ui/templates-view.js';
import { takeFocus } from '../core/focus.js';
import { indexQuery } from '../core/index-match.js';
import { sumKnown, notCounted, figureWhy } from '../core/index-figures.js';
import { INDEX_PAGE_SIZES, documentsTarget, docsHash, docsTargetOf } from '../core/documents.js';
import { documentsView, pageSizePref } from '../ui/documents-view.js';
import { indicesSummary, resetIndicesSummary, leaveIndicesSummary } from '../ui/indices-summary.js';
import { availabilityView, resetAvailability } from '../ui/log-availability-view.js';

let host = null;
// `view`: indices | templates | summary | docs — docs is an index's (or a pattern's) documents, drawn
// in place of the list at #/indices/docs/<target> (ui/documents-view.js); `docs.target` names them.
// summary is #/indices/summary (ui/indices-summary.js); availability is #/indices/availability
// (ui/log-availability-view.js, 0.3.103).
const ui = { ilmOnly: false, noPolicy: null, sourceFilter: 'all', text: '', not: false, status: 'all', from: '', to: '', loading: false, error: null, page: 0, view: 'indices', docs: { target: null } };
/** Rows per page on the list: 10 by default, up to 100, remembered per browser (core/documents.js INDEX_PAGE_SIZES). */
const IDX_SIZE = pageSizePref('elasticpro.indices.perPage', INDEX_PAGE_SIZES);
/**
 * The index table's column sort (lib/table-sort.js): largest first until a header says
 * otherwise, and a new column starts high-to-low, as it always has here. Remembered per
 * browser; a sort goes back to the first page. Applied after the filters, before the page.
 */
const IDX_SORT = tableSort('indices', { initial: { key: 'size', dir: -1 }, onChange: () => { ui.page = 0; redrawTable(); } });
const HEALTH_RANK = { red: 3, yellow: 2, green: 1 };
const IDX_COLS = Object.fromEntries([
  ['health', 'number', (r) => (r.health in HEALTH_RANK ? HEALTH_RANK[r.health] : null)],
  ['index', 'text'], ['source', 'text'], ['day', 'date'], ['status', 'text'],
  ['pri', 'number'], ['docs', 'number'], ['deleted', 'number'], ['size', 'bytes'], ['priSize', 'bytes'], ['created', 'date'],
].map(([key, type, value]) => [key, { type, value: value || ((r) => r[key]), start: -1 }]));
/** Index names ticked in the table, for the bulk actions. Cleared when the data reloads. */
const selected = new Set();
/** Volume-analysis UI state: which field, how far back, and whether a run is in flight. */
const va = { field: null, days: 14, topN: 12, running: false, error: null, byTerm: null, selectedTerm: null };
/** The everywhere-search: live indices AND every snapshot, for "does this still exist". */
/**
 * Where to search. `live` filters the table and costs nothing; the other two reach into
 * every snapshot repository, which is a request per repository, so they run on the
 * button rather than as you type.
 */
const SCOPES = [
  { id: 'live', label: 'Live', title: 'Only indices that exist on the cluster now' },
  { id: 'snapshot', label: 'Snapshot', title: 'Only indices held in a snapshot repository' },
  { id: 'both', label: 'Live + Snapshot', title: 'Both at once — where does this index exist, anywhere' },
];
const ev = { scope: 'live', term: '', running: false, result: null, error: null, picked: new Set(), clusterId: null };

/**
 * A search's answer belongs to the cluster it was asked of. On another cluster it is dropped:
 * its Restore buttons would act on the cluster now on screen.
 */
export function evFor(c, e = ev) {
  if (e.clusterId !== null && e.clusterId !== (c && c.id)) {
    Object.assign(e, { result: null, error: null, running: false, clusterId: null });
    e.picked.clear();
  }
  return e;
}

/** Back to an unfiltered list (what the toolbar's Clear does, and a hint from another page starts from). */
function resetFilters() {
  ui.ilmOnly = false; ui.noPolicy = null; ui.sourceFilter = 'all'; ui.text = ''; ui.not = false; ui.status = 'all'; ui.from = ''; ui.to = ''; ui.page = 0;
}

/** The name search as typed, with the Not matching toggle (core/index-match.js — the one reading of it). */
const nameQuery = () => indexQuery(ui.text, { not: ui.not });

export function render(el) {
  host = el;
  el.classList.add('dense');   // long tables: fit more on one screen
  selected.clear();
  // Opened from an alert about ILM errors (core/focus.js): only the indices in an error step.
  const f = takeFocus('indices');
  ui.noPolicy = null;
  // A hint from the Clusters row is the whole question: drop what an earlier visit left set, so the result is not silently intersected with it.
  if (f && (f.noPolicy || f.health)) resetFilters();
  // From the Clusters row: the indices of one health (the Cluster health button), or the log
  // indices that have no ILM policy (the ILM card).
  if (f && (f.health === 'red' || f.health === 'yellow')) { ui.status = f.health; ui.view = 'indices'; ui.page = 0; }
  if (f && Array.isArray(f.noPolicy)) { ui.noPolicy = new Set(f.noPolicy); ui.view = 'indices'; ui.page = 0; }
  if (f && f.ilm) { ui.ilmOnly = true; ui.view = 'indices'; ui.page = 0; if (f.index) ui.text = f.index; }
  // From a day of Log availability (its day panel's Open in Indices): that day's indices of that pattern.
  if (f && f.day) { resetFilters(); ui.from = f.day; ui.to = f.day; ui.text = f.pattern || ''; ui.view = 'indices'; }
  // From the ▦ dialog's "Open in Indices › Log availability".
  if (f && f.availability && location.hash !== '#/indices/availability') {
    try { window.history.replaceState(null, '', '#/indices/availability'); } catch (_) { location.hash = '#/indices/availability'; }
  }
  if (f && f.day && !/^#\/indices\/?$/.test(location.hash)) {
    try { window.history.replaceState(null, '', '#/indices'); } catch (_) { /* sandboxed frame */ }
  }
  // A hint asked for the list: an address left on someone's documents must not win over it.
  if (f && (f.health || f.noPolicy || f.ilm) && docsTargetOf(location.hash)) {
    try { window.history.replaceState(null, '', '#/indices'); } catch (_) { /* sandboxed frame */ }
  }
  syncRoute();
  // Each visit reads the daily record as it is now.
  resetIndicesSummary();
  resetAvailability();
  syncWrites().then(draw).catch(() => {});
  draw();
  load();
}

/**
 * Where the address points: `#/indices/docs/<target>` opens that target's documents, anything
 * else the list (with its search, filters and page as they were). Read on render and on every
 * hash change inside the page (the shell calls onRoute).
 */
function syncRoute() {
  const target = docsTargetOf(location.hash);
  if (target) { ui.view = 'docs'; ui.docs.target = target; }
  else if (SUMMARY_HASH.test(location.hash)) ui.view = 'summary';
  else if (AVAIL_HASH.test(location.hash)) ui.view = 'availability';
  else if (ui.view === 'docs' || ui.view === 'summary' || ui.view === 'availability') ui.view = 'indices';
}
const SUMMARY_HASH = /^#\/indices\/summary\/?$/;
const AVAIL_HASH = /^#\/indices\/availability\/?$/;
/** The views with an address of their own. */
const VIEW_HASH = { summary: '#/indices/summary', availability: '#/indices/availability' };
export function onRoute() { syncRoute(); draw(); }
export function onLeave() { leaveIndicesSummary(); }

/** Open a target's documents here: drawn now, and the address says so (Back and bookmarks). */
function openDocuments(target) {
  ui.view = 'docs'; ui.docs.target = target;
  closeMenus();
  draw();
  if (location.hash !== docsHash(target)) location.hash = docsHash(target);
}
/** "‹ Indices": back to the list as it was left. */
function closeDocuments() {
  ui.view = 'indices';
  draw();
  if (location.hash !== '#/indices') location.hash = '#/indices';
}

export function onData() {
  if (!host || !host.isConnected) return;
  // Resumed (here or anywhere): ask again rather than keep saying it is paused.
  const c = cluster();
  if (ui.paused && c && !ui.loading && !pauseFor(fleetPolicy(), c.id)) { load(true); return; }
  draw();
}

function cluster() { return activeClusters()[0] || null; }

async function load(force) {
  const c = cluster();
  if (!c) return;
  if (!force && state.indices.get(c.id)) { draw(); return; }
  ui.loading = true; ui.error = null; ui.paused = false; draw();
  // `force` asks for the list now; otherwise the core's copy serves while it is fresh.
  try { await fetchIndices(c.id, '*', { force: !!force }); selected.clear(); }
  catch (e) { ui.error = e.message; ui.paused = !!e.paused; }
  ui.loading = false; draw();
}

function rowsFor(c) {
  let rows = state.indices.get(c.id) || [];
  if (ui.sourceFilter === '__none') rows = rows.filter((r) => !r.source);
  else if (ui.sourceFilter !== 'all') rows = rows.filter((r) => r.source === ui.sourceFilter);
  if (ui.noPolicy) rows = rows.filter((r) => ui.noPolicy.has(r.index));
  if (ui.ilmOnly) { const errs = (state.data.get(c.id) || {}).ilmErrors || {}; rows = rows.filter((r) => r.index in errs); }
  if (ui.status !== 'all') rows = rows.filter((r) => (ui.status === 'open' || ui.status === 'close') ? r.status === ui.status : r.health === ui.status);
  if (ui.from) rows = rows.filter((r) => !r.day || r.day >= ui.from);
  if (ui.to) rows = rows.filter((r) => !r.day || r.day <= ui.to);
  const q = nameQuery();
  if (q.active) rows = rows.filter((r) => q.test(r.index));
  return IDX_SORT.apply(rows, IDX_COLS);
}

/**
 * What the last draw put on screen (lib/keyed.js): the page redraws on every push from the
 * core, and the source bar, the tabs and the table card that read the same are left in place —
 * a push that changed nothing here used to rebuild the whole page under the mouse.
 */
const built = nodeCache();

function draw() {
  built.begin();
  try { drawPage(); } finally { built.end(); }
}

/** The documents view on screen, kept for as long as the cluster and the target are the same. */
let docsShown = { key: '', el: null };
function docsPanel(c) {
  const key = `${c.id}|${ui.docs.target}`;
  if (docsShown.key !== key || !docsShown.el) docsShown = { key, el: documentsView(c, ui.docs.target, { onBack: closeDocuments }) };
  return docsShown.el;
}

function drawPage() {
  const c = cluster();
  if (!c) return mount(host, empty('No cluster selected'));
  evFor(c);
  // Documents: the whole page is theirs; the list waits underneath with its state intact.
  if (ui.view === 'docs' && ui.docs.target) return mount(host, docsPanel(c));
  // Summary: its own toolbar, with these tabs at its left.
  // Mounted as it is, like Log availability below: the view is one element that fills itself in
  // place (0.3.104). Through `built`, a view that read the same as the last one was swapped for
  // that one, and the view then took itself for gone and stopped following a Collect now.
  if (ui.view === 'summary') return mount(host, indicesSummary(c, { tabs: viewSeg }));
  // Log availability: its own toolbar too, following the top-bar cluster.
  // Mounted as it is (not through `built`): the view keeps its own node between redraws, and a
  // node swapped for an equal-looking one would no longer be the one it redraws.
  if (ui.view === 'availability') return mount(host, availabilityView(c, { tabs: viewSeg, redraw: draw }));
  const all = state.indices.get(c.id) || [];
  const rows = rowsFor(c);

  mount(host, ...built.sameAll('ix', [
    // The tabs and, on the same row, the list's age and Clear (the From day / To day / Status
    // boxes that stood above them went in 0.3.105: the search box over the table is the one search).
    viewTabs(c),
    // Paused is not a failure: nothing was asked, on purpose. Said as what it is.
    ui.error && ui.paused ? h('div.banner.warn', h('div', h('div.ttl', 'Emergency stop'), h('div', ui.error))) : null,
    ui.error && !ui.paused ? h('div.banner.err', h('div', h('div.ttl', 'Could not list indices'), h('div.mono', hideAddress(ui.error, c)))) : null,
    // The picker is on Summary, so an active filter has to announce itself here — a
    // filtered table with no visible control is a table that looks like it lost rows.
    ui.view === 'indices' && ui.sourceFilter !== 'all'
      ? h('div.muted', { style: { fontSize: '11.5px', marginBottom: '8px' } },
          `Source: ${ui.sourceFilter === '__none' ? '(no source)' : ui.sourceFilter}`,
          h('button.btn.sm.ghost', { style: { marginLeft: '6px' },
            title: 'Show every source again',
            onclick: () => { ui.sourceFilter = 'all'; ui.page = 0; draw(); } }, 'clear'))
      : null,

    // Set only by a link from another page (Clusters' health button, a Log availability day):
    // no box shows them any more, so each says what it keeps out and clears on its own.
    ui.view === 'indices' && ui.status !== 'all'
      ? filterNote('ix-note-status', `Only ${STATUS_WORDS[ui.status] || `status ${ui.status}`} indices`,
          () => { ui.status = 'all'; })
      : null,

    ui.view === 'indices' && (ui.from || ui.to)
      ? filterNote('ix-note-day', `${dayWords(ui.from, ui.to)}, and indices with no day in the name`,
          () => { ui.from = ''; ui.to = ''; })
      : null,

    ui.view === 'indices' && ui.noPolicy
      ? h('div.muted', { style: { fontSize: '11.5px', marginBottom: '8px' } },
          'Only log indices with no ILM policy',
          h('button.btn.sm.ghost', { style: { marginLeft: '6px' }, title: 'Show every index again',
            onclick: () => { ui.noPolicy = null; ui.page = 0; draw(); } }, 'clear'))
      : null,

    ui.view === 'indices' && ui.ilmOnly
      ? h('div.muted', { style: { fontSize: '11.5px', marginBottom: '8px' } },
          'Only indices in an ILM error step',
          h('button.btn.sm.ghost', { style: { marginLeft: '6px' }, title: 'Show every index again',
            onclick: () => { ui.ilmOnly = false; ui.page = 0; draw(); } }, 'clear'))
      : null,

    ui.view === 'templates' ? templatesView(c, { draw }) : null,
    ui.view === 'templates' ? null :
    tableCard(c, rows, all)]));
}

/**
 * Indices / Templates / Summary.
 *
 * "Indices" is the working view — find an index, open it, close it, delete it — and it is
 * what the page opens on. "Templates" is what new indices will be created from —
 * ui/templates-view.js. "Summary" (0.3.71, #/indices/summary) is the index size per day from
 * the daily volume record — ui/indices-summary.js. The line that pointed to Reports › Daily &
 * monthly when the old Summary moved there (0.3.53) is gone: a Summary tab is here again.
 * "Log availability" (0.3.103, #/indices/availability) is which days of logs are live, backed
 * up or missing — ui/log-availability-view.js.
 */
function viewSeg() {
  const tab = (id, label, title) => h('button.btn.sm', {
    'aria-pressed': ui.view === id ? 'true' : 'false',
    title,
    onclick: () => {
      if (ui.view === id) return;
      ui.view = id;
      draw();
      // Summary and Log availability have an address of their own; leaving them puts the list's back.
      const want = VIEW_HASH[id] || '#/indices';
      if (location.hash !== want && (VIEW_HASH[id] || SUMMARY_HASH.test(location.hash) || AVAIL_HASH.test(location.hash))) location.hash = want;
    },
  }, label);
  return h('div.seg', { role: 'group', 'aria-label': 'Indices view' },
    tab('indices', 'Indices', 'The index list, and the actions that manage it'),
    tab('templates', 'Templates', 'Index, component and legacy templates — view, edit, simulate, compare across clusters'),
    tab('summary', 'Summary', 'Index size per day: yesterday, the averages, today so far, and per tag1 value'),
    tab('availability', 'Log availability', 'Which days of logs are live, backed up in successful snapshots, or missing — from the date in the index names'));
}
/** The tabs, then at the row's right end the list's age and Clear: one row, no band of its own. */
function viewTabs(c) {
  return h('div.ix-views', viewSeg(),
    h('div.ix-list-bar', { style: { marginLeft: 'auto', display: 'flex', gap: '10px', alignItems: 'center' } },
      // This list's own age, not the last global refresh — the page serves what was
      // already fetched, so how old that is decides whether it is still true.
      freshnessBar(scrubFresh(datasetFreshness(c.id, 'indices'), c), () => load(true), { label: 'Indices', busy: ui.loading }),
      h('button#ix-clear.btn.sm', { type: 'button', title: 'Clear every filter on the list', onclick: () => { resetFilters(); draw(); } }, 'Clear')));
}

/** A health or state filter (`ui.status`) in words. */
const STATUS_WORDS = { red: 'red', yellow: 'yellow', green: 'green', open: 'open', close: 'closed' };

/** The day filter (`ui.from`/`ui.to`, YYYY-MM-DD as the Day column shows it) in words. */
function dayWords(from, to) {
  if (from && to) return from === to ? `Day ${from}` : `Days ${from} to ${to}`;
  return from ? `Days from ${from}` : `Days up to ${to}`;
}

/** A filter no box shows: said above the list, with its own clear. */
function filterNote(id, text, clear) {
  return h(`div.muted#${id}`, { style: { fontSize: '11.5px', marginBottom: '8px' } }, text,
    h('button.btn.sm.ghost', { type: 'button', style: { marginLeft: '6px' }, title: 'Show every index again',
      onclick: () => { clear(); ui.page = 0; draw(); } }, 'clear'));
}

/** A column head that sorts (lib/table-sort.js): its id keeps keyboard focus across the redraw a sort causes. */
const th = (label, key, numeric) => sortTh(IDX_SORT, key, label, { num: !!numeric });

function redrawTable() {
  const c = cluster(); if (!c) return;
  const holder = $('#idx-table');
  if (!holder) return draw();
  const rows = rowsFor(c);
  const slice = pageSlice(rows, ui.page, perPage());
  // Write the clamped page back: a filter that shrank the list below the current page
  // would otherwise leave ui.page pointing past the end, and the next Previous click
  // would appear to do nothing while it walked back through pages that do not exist.
  ui.page = slice.page;
  const meta = $('#idx-meta');
  if (meta) meta.textContent = !state.indices.has(c.id) ? '' : `${num(slice.first)}–${num(slice.last)} of ${num(rows.length)} matching`;
  mount(holder, buildTable(c, slice.rows, rows), idxPager(slice));
}


/** Rows per page on the list: the viewer's choice in this browser, 10 until one is made (the owner, 2026-11-16). */
function perPage() { return IDX_SIZE.get(); }

/** The list's pager, with the rows-per-page picker; a new size starts from the first page. */
const idxPager = (slice) => pagerBar(slice, goToPage, {
  label: 'indices', sizes: INDEX_PAGE_SIZES, perPage: perPage(),
  onSize: (n) => { IDX_SIZE.set(n); ui.page = 0; redrawTable(); },
});

function goToPage(p) {
  ui.page = p;
  redrawTable();
  // The table can be taller than the viewport, so a page change that leaves the scroll
  // position where it was drops the operator into the middle of the new page.
  const holder = $('#idx-table');
  if (holder && holder.scrollIntoView) holder.scrollIntoView({ block: 'start' });
}

/** Reload after an action changed the cluster, keeping the operator's filters. */
async function afterChange(c) {
  selected.clear();
  await load(true);
}

/** The bar that appears once indices are ticked. Everything on it is an operator action. */
function bulkBar(c, rows) {
  const names = [...selected];
  const chosen = rows.filter((r) => selected.has(r.index));
  const total = sumKnown(chosen, 'size');
  const size = total.sum;
  const anyClosed = chosen.some((r) => r.status !== 'open');
  const anyOpen = chosen.some((r) => r.status === 'open');
  const refresh = { onChanged: () => afterChange(c) };

  if (!names.length) {
    return h('div.muted', { style: { fontSize: '11.5px' } },
      'Tick indices to open, close, delete or reconfigure them.');
  }

  return h('div', { style: { display: 'flex', gap: '6px', alignItems: 'center', flexWrap: 'wrap' } },
    h('span', { style: { fontWeight: 640, fontSize: '12px' } },
      `${num(names.length)} selected`, size !== null && chosen.length ? h('span.muted', { style: { fontWeight: 400 }, title: notCounted(total) || null },
        ` · ${bytes(size)}${total.missing ? ` · ${total.missing} without a size` : ''}`) : null),
    h('button.btn.sm', { disabled: !anyClosed, title: anyClosed ? 'Open the selected indices' : 'All selected indices are already open',
      onclick: () => openIndices(c, chosen.filter((r) => r.status !== 'open').map((r) => r.index), refresh) }, 'Open'),
    h('button.btn.sm', { disabled: !anyOpen, title: anyOpen ? 'Close the selected indices' : 'All selected indices are already closed',
      onclick: () => closeIndices(c, chosen.filter((r) => r.status === 'open').map((r) => r.index), refresh) }, 'Close'),
    rowMenu([
      { label: 'Settings…', icon: ICON.settings, onClick: () => indexSettingsDialog(c, names, refresh) },
      { sep: true },
      ...MAINTENANCE_KINDS.map(([k, label]) => ({
        label, icon: ICON.refresh, onClick: () => maintenance(c, names, k, refresh),
      })),
      { sep: true },
      { label: `Delete ${num(names.length)} indices…`, icon: ICON.delete, danger: true,
        onClick: () => deleteIndices(c, names, refresh) },
    ], { label: '⋮ Actions', title: 'Actions for the selection', hover: true }),
    h('button.btn.sm.ghost', { onclick: () => { selected.clear(); redrawTable(); } }, 'Clear selection'));
}

/** A figure Elasticsearch did not report is said so, never 0 (the row's tooltip names why). */
const figure = (r, v, fmt) => (v === null || v === undefined ? h('span.muted', 'not reported') : fmt(v));

function buildTable(c, rows, allRows = rows) {
  // `rows` is the current page; `allRows` is everything the filters matched. Counts and
  // the bulk bar speak about the filtered set, the tbody only about the page.
  const shown = rows;
  const refresh = { onChanged: () => afterChange(c) };
  const q = nameQuery();

  const tick = (r) => h('input', {
    type: 'checkbox', checked: selected.has(r.index), style: { cursor: 'pointer' },
    onclick: (e) => e.stopPropagation(),
    onchange: (e) => { if (e.target.checked) selected.add(r.index); else selected.delete(r.index); paintSelection(c); },
  });

  const trs = shown.map((r) => h('tr',
    h('td', tick(r)),
    h('td', pill(r.health || '?', r.health)),
    // An open index's name opens its documents here; a closed one cannot be searched, so it stays text.
    h('td.mono', { style: { maxWidth: '340px', overflow: 'hidden', textOverflow: 'ellipsis' }, title: r.status === 'open' ? r.index : `${r.index} — closed: open it first to browse its documents` },
      r.status === 'open'
        ? h('a.idx-doclink', { href: docsHash(r.index), title: `Browse the documents of ${r.index}`,
            onclick: (e) => { e.preventDefault(); openDocuments(r.index); } }, r.index)
        : r.index),
    h('td', r.source ? h('button.btn.sm.ghost', { onclick: () => { ui.sourceFilter = r.source; ui.page = 0; draw(); } }, r.source) : h('span.muted', '–')),
    h('td.mono', r.day || '–'),
    h('td', r.status === 'open' ? h('span.pill.green', h('i.dot'), 'open') : h('span.pill.grey', h('i.dot'), r.status || '?')),
    h('td.num', `${r.pri}/${r.rep}`),
    h('td.num', { title: figureWhy(r) || num(r.docs) }, figure(r, r.docs, compact)),
    h('td.num.muted', { title: figureWhy(r) || null }, figure(r, r.deleted, compact)),
    h('td.num', { title: figureWhy(r) || null }, figure(r, r.size, bytes)),
    h('td.num.muted', { title: figureWhy(r) || null }, figure(r, r.priSize, bytes)),
    h('td.muted', { style: { fontSize: '11.5px' } }, r.created ? dt(r.created).slice(0, 12) : '–'),
    h('td', h('div', { style: { display: 'flex', gap: '3px', justifyContent: 'flex-end' } },
      // Only the reversible action stays in the row; the rest need the menu.
      r.status === 'open'
        ? h('button.btn.sm', { title: 'Close this index — the data stays on disk', onclick: () => closeIndices(c, [r.index], refresh) }, 'Close')
        : h('button.btn.sm', { title: 'Open this index again', onclick: () => openIndices(c, [r.index], refresh) }, 'Open'),
      rowMenu([
        { label: 'Open in REST console', icon: ICON.console,
          onClick: () => navigateTo('console', { method: 'GET', path: `/${r.index}/_settings`, body: '' }) },
        { label: 'Settings…', icon: ICON.settings, title: 'Replicas, refresh interval, allocation',
          onClick: () => indexSettingsDialog(c, [r.index], refresh) },
        { label: 'Move a shard…', icon: ICON.move, disabled: r.status !== 'open',
          title: r.status === 'open' ? 'Relocate a shard to another node' : 'The index must be open to move a shard',
          onClick: () => moveShardDialog(c, r.index, refresh) },
        { sep: true },
        ...MAINTENANCE_KINDS.map(([k, label]) => ({
          label, icon: ICON.refresh, onClick: () => maintenance(c, [r.index], k, refresh),
        })),
        { sep: true },
        { label: 'Delete index…', icon: ICON.delete, danger: true,
          onClick: () => deleteIndices(c, [r.index], refresh) },
      ], { title: `Actions for ${r.index}` })))));

  // The head tick works on every index the filters match — on every page, not only the rows
  // on screen — and says how many are ticked; half-ticked while only some are (paintSelection).
  const selectAll = h('input#idx-all', {
    type: 'checkbox', style: { cursor: 'pointer' },
    'aria-label': 'Select every index the filters match',
    // Read the matching set at the click, not at the draw: a kept table may be older than the data.
    onchange: (e) => {
      rowsFor(c).forEach((r) => { if (e.target.checked) selected.add(r.index); else selected.delete(r.index); });
      redrawTable();
    },
  });
  const selCount = h('span#idx-selcount.muted', { style: { fontWeight: 400, textTransform: 'none' } });
  paintHead(selectAll, selCount, allRows);

  const t = h('div.tbl-wrap', h('table.tbl',
    h('thead', h('tr',
      h('th', { style: { whiteSpace: 'nowrap' } }, h('span', { style: { display: 'inline-flex', alignItems: 'center', gap: '5px' } }, selectAll, selCount)),
      th('H', 'health'), th('Index', 'index'), th('Source', 'source'), th('Day', 'day'), th('State', 'status'),
      th('P/R', 'pri', true), th('Docs', 'docs', true), th('Deleted', 'deleted', true),
      th('Size', 'size', true), th('Primary', 'priSize', true), th('Created', 'created'), h('th', ''))),
    h('tbody', ...(trs.length ? trs : [h('tr', h('td', { colspan: 13 }, empty(state.indices.has(c.id) ? 'No indices match the filter' : notReadText(c))))]))));

  // The one search box, where the rows are (the owner, 2026-11-15: one search only). The box and
  // its row are the same elements from one draw to the next (searchBar): typing redraws the table
  // under it, never the box under the cursor.
  const { row: barRow, input: box } = searchBar();
  if (box.value !== ui.text) box.value = ui.text;
  mount(barRow,
      box,
      // The same as a leading "!": the indices the search does NOT match.
      h('button#idx-not.btn.sm', { type: 'button', 'aria-pressed': ui.not ? 'true' : 'false',
        title: 'Show the indices the search does not match (the same as starting it with !)',
        onclick: () => { ui.not = !ui.not; ui.page = 0; draw(); const b = $('#idx-not'); if (b) b.focus(); } }, 'Not matching'),
      // The documents of every index the search matches, in one view (core/documents.js
      // documentsTarget: a plain pattern goes as typed, anything else the matched open names).
      (() => {
        const narrowed = ui.sourceFilter !== 'all' || ui.status !== 'all' || !!ui.from || !!ui.to || !!ui.noPolicy || ui.ilmOnly;
        const open = allRows.filter((r) => r.status === 'open').map((r) => r.index);
        const t = documentsTarget(ui.text, { not: ui.not, narrowed, names: open });
        return h('button#idx-docs.btn.sm', { type: 'button', disabled: !t.target,
          title: t.target ? `Browse the documents of ${t.asTyped ? t.target : `the ${num(open.length)} matching open ${open.length === 1 ? 'index' : 'indices'}`}` : t.reason,
          onclick: () => { if (t.target) openDocuments(t.target); } }, 'Documents');
      })(),
      // One result set, three ways of reading it. findIndexEverywhere always answers
      // "live, in a snapshot, or both"; the scope decides which part of that answer is
      // shown, rather than which question gets asked — asking a narrower question would
      // mean re-running it when the operator widens the scope.
      h('div.seg', { style: { flexShrink: '0' }, role: 'group', 'aria-label': 'Where to search' },
        ...SCOPES.map((sc) => h('button.btn.sm', {
          'aria-pressed': ev.scope === sc.id ? 'true' : 'false',
          title: sc.title,
          onclick: () => { if (ev.scope !== sc.id) { ev.scope = sc.id; draw(); } },
        }, sc.label))),
      ev.scope === 'live' ? null : h('button.btn.sm', {
        class: 'btn sm primary',
        disabled: ev.running || !ui.text.trim(),
        title: ui.text.trim() ? 'Look inside every snapshot repository' : 'Type an index name first',
        onclick: () => searchEverywhere(c),
      }, ev.running ? 'Searching…' : 'Search'),
      h('span.muted', { style: { fontSize: '11.5px', whiteSpace: 'nowrap' } },
        state.indices.has(c.id) ? `${num(allRows.length)} of ${num((state.indices.get(c.id) || []).length)} indices${q.active ? ` · ${q.label}` : ''}` : 'index list not read'),
      ui.text || ui.not || ui.sourceFilter !== 'all' || ui.status !== 'all' || ui.from || ui.to
        ? h('button.btn.sm.ghost', { onclick: () => {
            ui.text = ''; ui.not = false; ui.sourceFilter = 'all'; ui.status = 'all'; ui.from = ''; ui.to = ''; ui.page = 0; draw();
          } }, 'Clear filters')
        : null);
  return [barRow,
    (ev.result || ev.error) ? h('div', { style: { padding: '0 0 9px' } }, everywherePanel(c)) : null,
    h('div#idx-bulk', { style: { padding: '0 0 9px' } }, bulkBar(c, allRows)),
    t];
}

/** The search row and its box, made once and kept: the same elements in every draw. */
let bar = null;
function searchBar() {
  if (bar) return bar;
  const input = h('input#idx-search', { type: 'search', value: ui.text, placeholder: 'name, logs-*, !tmp-* — or search live + snapshots…',
    title: 'Part of a name, or a pattern with * and ?; several separated by commas; ! in front for the ones that do not match',
    style: { flex: '1', minWidth: '220px' },
    oninput: (e) => { ui.text = e.target.value; ui.page = 0; redrawTable(); },
    // The cluster on screen when Enter is pressed (the box outlives a draw).
    onkeydown: (e) => { const c = cluster(); if (e.key === 'Enter' && c && evFor(c).scope !== 'live' && ui.text.trim()) searchEverywhere(c); } });
  bar = { row: h('div.idx-searchrow', { style: { display: 'flex', gap: '8px', alignItems: 'center', padding: '0 0 8px', flexWrap: 'wrap' } }), input };
  return bar;
}

/** The table's holder (#idx-table), kept: the search row in it stays where it is while the page redraws. */
let holderEl = null;
const idxHolder = () => holderEl || (holderEl = h('div#idx-table'));

/** The head tick and its "N selected" for the matching `rows`: all ticked, some (half-ticked), or none. */
function paintHead(box, count, rows) {
  const all = rows.length > 0 && rows.every((r) => selected.has(r.index));
  box.checked = all;
  box.indeterminate = !all && rows.some((r) => selected.has(r.index));
  box.title = all ? 'Clear the selection' : `Select every index the filters match (${num(rows.length)}, on every page)`;
  count.textContent = selected.size ? `${num(selected.size)} selected` : '';
}

/** A row ticked by hand: the head and the bulk bar follow, the rows stay where they are (and the keyboard on the box). */
function paintSelection(c) {
  const rows = rowsFor(c);
  const box = $('#idx-all'), count = $('#idx-selcount'), bulk = $('#idx-bulk');
  if (box && count) paintHead(box, count, rows);
  if (bulk) mount(bulk, bulkBar(c, rows));
}

/** The index list was not read: why, when the cluster said. */
function notReadText(c) {
  if (ui.loading) return 'Reading the index list…';
  const cl = client(c.id);
  const le = (cl && cl.state !== 'online' && cl.state !== 'unknown' && cl.lastError) || null;
  return `Index list not read${le ? `: ${hideAddress(le.message || le.kind || cl.state, c)}` : ui.error ? `: ${hideAddress(ui.error, c)}` : ''}`;
}

function tableCard(c, rows, all) {
  const slice = pageSlice(rows, ui.page, perPage());
  const read = state.indices.has(c.id);
  const sums = sumKnown(rows, 'size');
  // Kept between draws (keptCard, and the holder and search row in it): a poll that changed the
  // rows redraws them, not the search box someone is typing in.
  const holder = mount(idxHolder(), buildTable(c, slice.rows, rows), idxPager(slice));
  const shell = keptCard(built, 'ix-table', `Indices on ${c.name}`, !read ? notReadText(c)
    : `${num(rows.length)} matching of ${num(all.length)} listed · hidden (.) indices not listed${sums.missing ? ` · ${num(sums.missing)} without a size` : ''}`,
    holder,
    [h('span#idx-meta.muted', { style: { fontSize: '11.5px' } },
       read ? `${num(slice.first)}–${num(slice.last)} of ${num(rows.length)} matching` : ''),
     h('button.btn.sm', { onclick: () => { const cc = cluster(); if (cc) download(`indices-${cc.id}-${new Date().toISOString().slice(0, 10)}.csv`,
        // the rows matching now, of the cluster on screen: the button is kept between redraws while it reads the same
        toCsv(rowsFor(cc).map((r) => ({ index: r.index, source: r.source || '', day: r.day || '', health: r.health, status: r.status,
          pri: r.pri, rep: r.rep, docs: r.docs, deleted: r.deleted, size_bytes: r.size, primary_bytes: r.priSize,
          // Empty figures above are not reported; this says why.
          figures: figureWhy(r),
          created: r.created ? new Date(r.created).toISOString() : '' }))), 'text/csv'); }, disabled: !read }, 'Export CSV')]);
  const subEl = shell.firstChild.children[1];
  const subTitle = read ? [`Size of the matching indices: ${sums.sum === null ? 'not reported' : bytes(sums.sum)}`, notCounted(sums)].filter(Boolean).join('; ') : '';
  if (subEl.title !== subTitle) subEl.title = subTitle;
  return shell;
}

/* ------------------------- live + snapshot search ------------------------- */

let searches = 0;
async function searchEverywhere(c) {
  const term = ui.text.trim();
  if (!term) return;
  const asked = { clusterId: c.id, n: (searches += 1) };
  ev.running = true; ev.error = null; ev.result = null; ev.clusterId = c.id; ev.term = ui.not ? `not ${term}` : term; ev.picked.clear(); draw();
  let result = null, error = null;
  try { result = await findIndexEverywhere(c, term, { not: ui.not }); }
  catch (e) { error = e.message || String(e); }
  // The page moved to another cluster, or asked again, while this ran: not this answer's place.
  const now = cluster();
  if (asked.n !== searches || ev.clusterId !== asked.clusterId || !now || now.id !== asked.clusterId) return;
  ev.result = result; ev.error = error; ev.running = false;
  draw();
}

/**
 * Where an index exists: live on the cluster, held in a snapshot, or both. Answers the
 * question "was it deleted, and can it come back" in one place.
 */
function everywherePanel(c) {
  if (ev.error) return h('div.banner.err', { style: { margin: 0 } }, h('div', h('div.ttl', 'Search failed'), h('div.mono', ev.error)));
  const r = ev.result;
  const liveOnly = r.live.filter((x) => !r.snapshotted.some((s) => s.index === x.index));
  const gone = r.snapshotted.filter((s) => !s.alsoLive);
  const both = r.snapshotted.filter((s) => s.alsoLive);

  const canRestore = (s) => !!restoreSourceOf(s);
  // "In no snapshot" is said only of listings read whole, and of a search that was not cut.
  const proven = !r.unverified.length && !r.truncated;
  const listed = [...gone, ...both].slice(0, 200);
  const pickable = listed.filter(canRestore);
  for (const k of [...ev.picked]) if (!pickable.some((s) => s.index === k)) ev.picked.delete(k);
  const redraw = () => draw();
  const restore = (items) => restoreIndicesDialog(c, items, { onChanged: () => { ev.picked.clear(); return searchEverywhere(c); } });

  const snapRow = (s) => h('tr',
    h('td', { style: { width: '28px' } }, h('input', {
      type: 'checkbox', disabled: !canRestore(s), checked: ev.picked.has(s.index),
      title: canRestore(s) ? 'Select to restore' : 'No successful snapshot holds this index',
      'aria-label': `Select ${s.index}`,
      onchange: (e) => { if (e.target.checked) ev.picked.add(s.index); else ev.picked.delete(s.index); redraw(); },
    })),
    h('td.mono', { style: { fontSize: '11.5px', whiteSpace: 'nowrap' } }, s.index),
    h('td', s.alsoLive ? pill('live + snapshot', 'green') : r.liveRead === false ? pill('snapshot', 'grey') : pill('snapshot only', 'yellow')),
    h('td.num', String(s.snapshots.length)),
    h('td', s.successful ? pill(`${s.successful} successful`, 'green') : pill('none successful', 'red')),
    h('td.mono.muted', { style: { fontSize: '11px' } },
      s.snapshots[0] ? `${s.snapshots[0].repo} / ${s.snapshots[0].snapshot} (${s.snapshots[0].state})` : '–'),
    h('td', { style: { textAlign: 'right' } }, canRestore(s)
      ? h('button.btn.sm', { onclick: () => restore([s]), title: `Restore from ${restoreSourceOf(s).snapshot}` }, 'Restore')
      : null));

  const allPicked = pickable.length > 0 && pickable.every((s) => ev.picked.has(s.index));
  const selectAll = h('input', {
    type: 'checkbox', checked: allPicked, disabled: !pickable.length, 'aria-label': 'Select every restorable index',
    onchange: (e) => { ev.picked.clear(); if (e.target.checked) pickable.forEach((s) => ev.picked.add(s.index)); redraw(); },
  });
  const picked = listed.filter((s) => ev.picked.has(s.index));
  const restoreBar = pickable.length
    ? h('div', { style: { display: 'flex', alignItems: 'center', gap: '10px', flexWrap: 'wrap' } },
        h('span.muted', { style: { fontSize: '12px' } },
          picked.length ? `${picked.length} selected` : `Tick indices to restore them — ${pickable.length} can be restored`),
        picked.length ? h('button.btn.sm.primary', { onclick: () => restore(picked) }, `Restore ${picked.length} selected…`) : null,
        picked.length ? h('button.btn.sm.ghost', { onclick: () => { ev.picked.clear(); redraw(); } }, 'Clear selection') : null)
    : null;

  // Snapshot scope hides the live-only list: the operator asked what is in the
  // repositories, and answering with cluster indices as well is answering a question
  // they did not ask. The counts stay complete so the scope narrows what is shown,
  // never what was measured.
  const showLive = ev.scope !== 'snapshot';
  return card(
    `"${ev.term}" — ${ev.scope === 'snapshot' ? 'in snapshots' : ev.scope === 'live' ? 'live' : 'live and in snapshots'}`,
    r.liveRead === false ? `live indices not read · ${r.snapshotted.length}${r.truncated ? ' or more' : ''} in snapshots`
      : `${r.live.length} live · ${r.snapshotted.length}${r.truncated ? ' or more' : ''} in snapshots · ${gone.length} only in snapshots`,
    h('div', { style: { display: 'grid', gap: '8px' } },
      r.unverified.length
        ? h('div.banner.warn', { style: { margin: 0 } }, h('div', `Not read in full: ${hideAddress(r.unverified.join('; '), c)}`))
        : null,
      r.truncated
        ? h('div.banner.warn', { style: { margin: 0 } }, h('div', `More than ${r.max} names match in the snapshots: only ${r.max} were looked at. Narrow the search.`))
        : null,
      liveOnly.length && showLive
        ? h('div', { style: { fontSize: '12px' } },
            h('b', proven ? `${liveOnly.length} live only` : `${liveOnly.length} live, not seen in a snapshot`),
            h('span.muted', proven ? ' — on the cluster, in no snapshot: ' : ' — the snapshots were not all read, so they may be in one: '),
            h('span.mono', liveOnly.slice(0, 8).map((x) => x.index).join(', ')), liveOnly.length > 8 ? ` …+${liveOnly.length - 8}` : '')
        : null,
      r.snapshotted.length
        ? h('div', { style: { display: 'grid', gap: '8px' } }, restoreBar,
            table([{ label: selectAll, width: '28px' }, 'Index', 'Where', { label: 'Snapshots', num: true }, 'Good copies', 'Newest', ''],
              listed.map(snapRow)))
        : empty(!proven ? 'Nothing matching in the snapshots that were read.'
          : r.live.length || r.liveRead === false ? 'Nothing matching is held in any snapshot.' : 'Nothing matching, live or in snapshots.')),
    [h('button.btn.sm.ghost', { onclick: () => { ev.result = null; draw(); } }, 'Clear')]);
}
