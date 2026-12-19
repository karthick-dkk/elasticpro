/**
 * Page — Clusters: the list of every cluster (or the one chosen in the top bar), one row each, and
 * each row's details in the expanded row under it: press the row, its ▸ or its name (0.3.114; the
 * hover view of 0.3.106–0.3.113 is gone). Clusters › Overview, the page's other section until 0.3.106, is part of Nodes & shards.
 */

import { h, svg, mount, reconcile } from '../lib/dom.js';
import { nodeCache, objId } from '../lib/keyed.js';
import { bytes, num, pct, ago, dt, toCsv, download } from '../lib/fmt.js';
import { ringGauge } from '../lib/charts.js';
import { state, clusters, activeClusters, client, healthState, refreshAll, openAlertsNow, requestsFor, requestLoad, jvmSummary, clusterRev, askForPage, keepFresh, fleetMode, datasetFreshness } from '../core/state.js';
import { card, table, diskCell, lastSnapshotOf, snapshotCellFor, empty, usageBar, HEAP_TITLE, clusterDiskOf, diskFigureText, diskOf } from './common.js';
import { diskPctText } from '../core/alert-tuning.js';
import { refreshButton } from '../lib/freshness.js';
import { CLUSTER_TYPES, clusterKind, clusterKindRev } from '../core/cluster-kind.js';
import { isSnapshotMode } from '../core/snapshot.js';
import { navigateTo, canOpenPage } from '../core/intent.js';
import { getRepoSizes } from '../core/repo-size.js';
import { compareNames } from '../lib/cluster-order.js';
import { compareSortValues, ariaSort as ariaSortOf, sortArrow } from '../core/sort.js';
import { tableSort } from '../lib/table-sort.js';
import { readPrefs, writePrefs, resolveColumns, visibleColumns, setColumnShown, moveColumn, moveColumnBy,
         renameColumn, resetColumns, MAX_NAME, detailItems, detailShown, setDetailShown } from '../core/cluster-view.js';
import { nodeRoles, roleKind, taskSummary, slmForRepo,
         healthCounts, shardAllocation } from '../core/cluster-detail.js';
import { privilegeHint } from '../core/es-tasks.js';
import { restoreSnapshotDialog } from '../ui/snapshot-dialogs.js';
import { popover, ICON, toast } from '../ui/menu.js';
import { roleMayWrite, roleMayManageClusters } from '../core/writes.js';
import { editCluster, editClusterKind, editZabbixCluster, rawClusterOf } from '../ui/config-editor.js';
import { credentialsKeptOnServer } from '../core/server-credentials.js';
import { takeFocus, revealFocus, setFocus } from '../core/focus.js';
import { openClusterAlerts } from '../core/alert-goto.js';
import { pageLabel } from '../core/page-labels.js';
import { offText } from '../core/collection.js';
import { diskAgainstWatermarks } from '../core/disk-balance.js';
// Why a cluster cannot be reached: one definition, shared with the Alerts page's unreachable lines.
import { unreachableReason } from '../core/alert-groups.js';
import { ilmErrorsOf, slmErrorsOf, ilmErrorTitle, slmErrorTitle, lifecycleView, logPatternOf, NOT_KNOWN } from '../core/lifecycle-errors.js';
import { nodeFreeBytes, isDataNode, roleChips, nodesSummary, problemIndices, problemButtonText,
         unassignedByIndex, unassignedText, explainLine, reasonFor, donutSegments, shardCard, ilmCard, slmCard } from '../core/cluster-boxes.js';
import { sumKnown } from '../core/index-figures.js';
import { repoOverview, spanTitle } from '../core/snapshot-evidence.js';
import { leftOutShort, repoSizeOf, repoMeasureText, repoNoFigureText, repoMeasureLeft, repoMeasuredText, REPO_SIZE_INFO } from '../core/volume.js';
import { logMapButton } from '../ui/log-map.js';
import { zabbixListText } from '../core/config.js';
import { repoListing, cutText, spanText, reposRead, noRepository } from '../core/snapshot-restorable.js';
import { nodeRates, pressureState, takeReading, nextReadingAt } from '../core/node-rates.js';
import { diskRing, usageLevel } from '../core/nodes-shards.js';
import { rateText as rateFig, busiestFirst } from '../core/cluster-overview.js';

/** Where a repository size not measured yet gets measured. */
const MEASURE_HINT = 'Press Measure on Snapshots › Backup disk.';

let host = null;
/** The list shows every cluster when it is opened from the menu, whichever one is chosen for the other pages (app.js resolveSelection); one chosen in the top bar narrows it. */
export const opensOnAll = () => true;
/** A link that names a cluster (Alerts, a Zabbix problem): its row in view and its details open, on the next draw. */
let wantedRow = null;
export function reveal(id) { wantedRow = id || null; }

/**
 * Sort keys, each pulling one comparable value out of a {c, d, cl} row. `null` is "not
 * known" — never read, or not reported — and sorts after every known value whichever way
 * the column is sorted: unknown is not zero, and is not the smallest figure either.
 * Every summary column's id is one of these keys (core/cluster-view.js SUMMARY_COLUMNS).
 */
export const SORTS = {
  name:     { label: 'Cluster name',  get: (r) => r.c.name },
  size:     { label: 'Cluster size',  get: (r) => known(clusterSize(r)) },
  health:   { label: 'Health',        get: (r) => healthRank(r) },
  // The figure the Size % shows and the row is coloured by (common.js clusterDiskOf: the fullest data node), so the order and the colours agree.
  disk:     { label: 'Disk used % (fullest node)', get: (r) => clusterDiskOf(r.c, r.d).pct },
  diskFree: { label: 'Disk free',     get: (r) => (r.d.disk && isFinite(r.d.disk.total) ? (r.d.disk.total || 0) - (r.d.disk.used || 0) : null) },
  nodes:    { label: 'Nodes',         get: (r) => (r.d.health && isFinite(r.d.health.number_of_nodes) ? r.d.health.number_of_nodes : null) },
  // The one shard split (core/cluster-detail.js shardAllocation): every shard, as the cards count them.
  shards:   { label: 'Shards',        get: (r) => { const a = shardAllocation(r.d.health); return a ? a.total : null; } },
  unassign: { label: 'Unassigned',    get: (r) => { const a = shardAllocation(r.d.health); return a ? a.unassigned : null; } },
  version:  { label: 'Version',       get: (r) => versionKey(r) },
  jdk:      { label: 'JDK',           get: (r) => { const j = jvmSummary(r.d.nodes).text; return j === 'unknown' ? null : j; } },
  snapshot: { label: 'Last snapshot', get: (r) => { const s = lastSnapshotOf(r.d); return s ? s.start : null; } },
  alerts:   { label: 'Open alerts',   get: (r) => (alertCounts || alertsByCluster()).get(r.c.id) || 0 },
  ilm:      { label: 'ILM',           get: (r) => lifecycleSortKey(lifecycleView('ILM', r.d, logPattern(r), r.c), ilmErrorsOf(r.d, logPattern(r)).count) },
  slm:      { label: 'SLM',           get: (r) => lifecycleSortKey(lifecycleView('SLM', r.d, logPattern(r), r.c), slmErrorsOf(r.d, logPattern(r)).count) },
  repo:     { label: 'Repository',    get: (r) => (Array.isArray(r.d.repos) ? r.d.repos.map((x) => x.name).join(', ') : null) },
  reqs:     { label: 'Our reqs/5m',   get: (r) => ((requestLoad.clusters[r.c.id] || {}).last5m || 0) },
};
/** The cluster's own log index pattern (logstash-* unless it says otherwise). */
export const logPattern = (r) => logPatternOf(r.c, state.defaults);
/** The pill's word, then red (not looking after the logs) ahead of green, then errors ahead of clean. */
const lifecycleSortKey = (v, errs) => (v.word === NOT_KNOWN ? null : `${v.word}|${v.tone === 'red' ? 0 : v.tone === 'grey' ? 1 : 2}|${errs ? 0 : 1}`);
const known = (v) => (typeof v === 'number' && v >= 0 ? v : null);
/** The sort keys that still mean something for a cluster that is not answering. */
const DOWN_KEEPS = new Set(['name', 'health', 'alerts']);
/** Reachable was answered as "no". */
const isDown = (r) => healthState(r.d) === 'unreachable';

/**
 * Rows in `key` order (`dir` 1 ascending, -1 descending). Numbers compare as numbers and
 * text in the one cluster-name order (lib/cluster-order.js), so "es-node-10" and "8.13"
 * land where a person expects. Ties, and the unknowns at the end, go A–Z by name.
 */
export function sortRows(rows, key, dir = 1) {
  const own = (SORTS[key] || SORTS.name).get;
  // An unreachable cluster has no figures to sort on — whatever its last answer said is not a
  // measurement now — so they sort as unknown, after the rest, A–Z. Its name, its health
  // (the worst there is) and the alerts raised for it are still true.
  const get = (r) => (isDown(r) && !DOWN_KEEPS.has(key) ? null : own(r));
  const byName = (a, b) => compareNames(a.r.c.name, b.r.c.name);
  // Within one health state the fullest disk comes first: that is the row to look at.
  // Unreachable clusters have no disk figure now, so among themselves they go A–Z.
  const diskOf = (x) => (isDown(x.r) ? null : SORTS.disk.get(x.r));
  const byDisk = (a, b) => {
    const ad = diskOf(a), bd = diskOf(b);
    if (ad === null && bd === null) return 0;
    if (ad === null) return 1;
    if (bd === null) return -1;
    return bd - ad;
  };
  const tie = key === 'health' ? (a, b) => byDisk(a, b) || byName(a, b) : byName;
  // core/sort.js: unknown last whichever way it runs, numbers as numbers, text natural.
  const unknown = (v) => v === null || v === undefined || (typeof v === 'number' && Number.isNaN(v));
  return rows.map((r) => ({ r, v: get(r) })).sort((a, b) => {
    if (unknown(a.v) && unknown(b.v)) return byName(a, b);
    return compareSortValues(unknown(a.v) ? null : a.v, unknown(b.v) ? null : b.v, dir) || tie(a, b);
  }).map((x) => x.r);
}

/**
 * How much data the cluster actually holds — the store size of its indices, which is
 * what "size" means to an operator. Disk usage is a different question (it counts
 * everything on the filesystem) and has its own sort.
 */
function clusterSize(r) {
  const d = r.d;
  if (d.disk && d.disk.indicesBytes) return d.disk.indicesBytes;
  // Before allocation data arrives, fall back to the index list if that page has run.
  const idx = state.indices.get(r.c.id);
  const s = idx && idx.length ? sumKnown(idx, 'size').sum : null;
  return s === null ? -1 : s;
}

// The search, sort and health filter live behind the 🔍 beside the title; `search` is whether
// that box is open. A filter that is set keeps it open: a filtered list must say so.
/**
 * The order the page opens in: worst health first (unreachable, red, yellow, then green),
 * the fullest disk first within a state (sortRows's tie-break) — the clusters to look at
 * are at the top. Until the operator says otherwise.
 */
export const DEFAULT_SORT = { key: 'health', dir: -1 };
// `type`: CI / DI / On-Prem, or 'all' (core/cluster-kind.js).
const ui = { text: '', sort: DEFAULT_SORT.key, dir: DEFAULT_SORT.dir, only: 'all', type: 'all', search: false };
/**
 * Whether the list is narrowed: search text, a health or a type filter. The order is not a
 * filter — it is remembered per browser, and a list in another order still shows every
 * cluster — so a sort alone neither keeps the search box open nor shows Clear.
 */
export const isFiltered = (u) => !!(u.text || u.only !== 'all' || u.type !== 'all');
const filtered = () => isFiltered(ui);
/** The filters only: what closing the 🔍 box drops. */
const clearFilters = () => { ui.text = ''; ui.only = 'all'; ui.type = 'all'; };
/** Clear, pressed: the filters and the order back to the page's own. */
const resetFilter = () => { clearFilters(); ui.sort = DEFAULT_SORT.key; ui.dir = DEFAULT_SORT.dir; };

/**
 * The summary's order, remembered per browser (lib/table-sort.js). `ui.sort`/`ui.dir` are the
 * working copy every control (headers, the Sort select, its direction button, Clear) changes;
 * the first draw reads the remembered one, and every draw after writes it back if it changed.
 */
const CL_SORT = tableSort('overview.clusters', { initial: DEFAULT_SORT });
let orderRead = false;
function rememberOrder() {
  const s = CL_SORT.sort;
  if (!orderRead) {
    orderRead = true;
    if (s && SORTS[s.key]) { ui.sort = s.key; ui.dir = s.dir; }
    return;
  }
  if (!s || s.key !== ui.sort || s.dir !== ui.dir) CL_SORT.set({ key: ui.sort, dir: ui.dir });
}

/** offline worst, then red > yellow > green — so "sort by health" surfaces trouble. */
function healthRank(r) {
  if (!r.d.updatedAt) return 1;
  if (!r.d.reachable) return 4;
  return { red: 3, yellow: 2, green: 0 }[(r.d.health && r.d.health.status)] ?? 1;
}

/** "8.13.4" -> 8.000013.000004, so 8.9 sorts below 8.13. Not known: null. */
function versionKey(r) {
  const v = versionOf(r.d);
  if (!v) return null;
  const p = v.split('.').map((x) => parseInt(x, 10) || 0);
  return (p[0] || 0) * 1e12 + (p[1] || 0) * 1e6 + (p[2] || 0);
}
const versionOf = (d) => (d.info && d.info.version && d.info.version.number) || '';

/** Per-cluster alert counts for the draw in progress — one walk, not one per comparison. */
let alertCounts = null;
function alertsByCluster() {
  const m = new Map();
  openAlertsNow().forEach((a) => { if (a.cluster) m.set(a.cluster.id, (m.get(a.cluster.id) || 0) + 1); });
  return m;
}

/** What a row's Health says: loading, the health colour, or why it cannot be reached. */
function stateLabel(r) {
  const { d, cl } = r;
  if (!d.updatedAt) return 'loading';
  if (d.reachable) return (d.health && d.health.status) || 'unknown';
  return unreachableReason(cl).label.toLowerCase();
}

/**
 * The datasets this page is drawn from: health and nodes for the tiles and disk, ILM errors
 * for the alert headline, policies for ILM/SLM and repositories, the ILM assignment for
 * whether ILM looks after the log indices (the ILM pill's colour), snapshots for the last
 * backup. What "read" means in the coverage line, and what Read all asks for.
 */
const DATASETS = ['health', 'nodes', 'ilm_errors', 'policies', 'ilm_assign', 'snapshots'];
// The "Showing cached data … Read all" line this page used to open with is gone (board of
// 2026-10-25): the page asks for what is missing when it opens (askOnOpen), Refresh reads
// every cluster on screen again, and the Alerts page keeps the coverage bar and Read all.

/**
 * Under a policy that fetches nothing on its own, opening the page is the ask: one message
 * per dataset for every cluster on screen that has none or an old one. Throttled, because
 * every push redraws the page and lands here too; demandDataset does not ask twice in 30 s.
 */
let askedOpenAt = 0;
function askOnOpen() {
  if (Date.now() - askedOpenAt < 1000) return;
  askedOpenAt = Date.now();
  askForPage(activeClusters().map((c) => c.id), DATASETS).catch(() => {});
}

export function render(el) {
  host = el; el.classList.add('dense'); trackHeadHeight();
  sizeStores.clear();   // a Measure pressed elsewhere since: its figure, read again
  wireProblemPops();
  // "Go to" from an unreachable alert (core/alert-goto.js): that cluster's row, in view.
  const f = takeFocus('overview');
  focusDown = f && f.section === 'unreachable' ? { cluster: f.cluster || null, prepared: false } : null;
  if (wantedRow) {
    currentPrefs();
    if (!focusDown) focusDown = { cluster: wantedRow, prepared: false };
    openRow(wantedRow);
    wantedRow = null;
  }
  askOnOpen();
  draw();
  // The Refresh badge counts minutes, and health and node figures are kept at most 2 min old
  // while the page is open (the owner, 0.3.80: it opened on hour-old figures). Without
  // anybody on it, the core keeps them at most 5 min old (fleet::scheduler KEEP_FRESH).
  keepListFresh();
  if (!ageTimer) ageTimer = setInterval(() => { if (host && host.isConnected) { paintAges(); keepListFresh(); } else onLeave(); }, 30000);
}
export function onData() {
  if (host && host.isConnected) { askOnOpen(); draw(); }
}
/** The page's own timers stop with it: the badge tick and the open rows' live readings. */
export function onLeave() {
  unwireProblemPops();
  // The page's element is gone: nothing late (a reading, a timer, a refill) draws into it.
  host = null;
  wantedRow = null;
  if (ageTimer) { clearInterval(ageTimer); ageTimer = null; }
  for (const L of live.values()) if (L.timer) { clearTimeout(L.timer); L.timer = null; }
}
let ageTimer = null;
/** What the list shows that changes minute to minute, and how old it may be while it is open. */
export const LIST_FRESH_DATASETS = ['health', 'nodes'];
export const LIST_FRESH_MS = 2 * 60_000;
function keepListFresh() {
  if (isSnapshotMode()) return;
  keepFresh(activeClusters().map((c) => c.id), LIST_FRESH_DATASETS, LIST_FRESH_MS).catch(() => {});
}

/* ------------------------------ per-user layout ------------------------------ */

/**
 * The signed-in person's layout (core/cluster-view.js): columns, their order and names.
 * Read again when somebody else signs in on this tab.
 */
let prefs = null;
let prefsUser = null;
const who = () => (state.caller && state.caller.name) || 'local';
function store() { try { return window.localStorage; } catch (_) { return null; } }
function currentPrefs() {
  if (!prefs || prefsUser !== who()) { prefsUser = who(); prefs = readPrefs(store(), prefsUser); }
  return prefs;
}
/** Whether the last save stuck — a private window may refuse; the Columns panel says so. */
let prefsSaved = true;
function savePrefs(next) {
  prefs = next;
  prefsSaved = writePrefs(store(), who(), next);
}

/* ---------------------------------- the page ---------------------------------- */

/** Search and sort are applied to the table and charts alike, so they stay in step. */
function visibleRows(all) {
  let rows = all;

  const t = ui.text.trim().toLowerCase();
  if (t) {
    rows = rows.filter(({ c, d }) => {
      const version = versionOf(d);
      const repos = (d.repos || []).map((r) => r.name).join(' ');
      const hay = `${c.name} ${c.url} ${(c.tags || []).join(' ')} ${c.via || ''} ${version} ${repos} ${clusterKind(c).label}`;
      return hay.toLowerCase().includes(t);
    });
  }

  // One health state, as the Health column classifies it (core/state.js healthState).
  if (ui.only !== 'all') rows = rows.filter((r) => healthState(r.d) === ui.only);
  // One cluster type, as the badge beside the name says it.
  if (ui.type !== 'all') rows = rows.filter((r) => clusterKind(r.c).type === ui.type);

  rememberOrder();
  return sortRows(rows, ui.sort, ui.dir);
}

/**
 * Search, sort and the health filter, behind a 🔍 beside the card's title: the list is read
 * far more often than it is searched, so the controls take no room until they are wanted.
 * Opening the box puts the caret in the search field. A filter that is set keeps the box
 * open and the button lit, so a shortened list never looks like the whole fleet.
 */
let focusSearch = false;
function searchBox(all, shown) {
  const open = ui.search || filtered();
  const counts = healthCounts(all, (r) => healthState(r.d));
  const btn = h(`button#clusters-search-btn.btn.sm.ghost.cl-search-btn${open ? '.on' : ''}`, {
    type: 'button', 'aria-expanded': open ? 'true' : 'false', 'aria-controls': 'clusters-search-box',
    'aria-label': 'Search, sort and filter clusters', title: 'Search / sort / filter',
    onclick: () => {
      if (open && filtered()) { clearFilters(); ui.search = false; }
      else { ui.search = !ui.search; focusSearch = ui.search; }
      draw();
    },
  }, svg('svg', { width: 14, height: 14, viewBox: '0 0 16 16', fill: 'none', stroke: 'currentColor', 'stroke-width': 1.8, 'stroke-linecap': 'round', 'aria-hidden': 'true' },
    svg('circle', { cx: 7, cy: 7, r: 4.5 }), svg('path', { d: 'M10.5 10.5 14 14' })));
  if (!open) return h('span.cl-searchbox', btn);

  const sortSel = h('select#clusters-sort', { 'aria-label': 'Sort by', onchange: (e) => { ui.sort = e.target.value; draw(); } },
    ...Object.entries(SORTS).map(([k, v]) => h('option', { value: k }, v.label)));
  sortSel.value = ui.sort;
  const n = (k) => counts[k] || 0;
  const onlySel = h('select#clusters-only', { 'aria-label': 'Health', onchange: (e) => { ui.only = e.target.value; draw(); } },
    h('option', { value: 'all' }, `All health (${all.length})`),
    h('option', { value: 'green' }, `Green (${n('green')})`),
    h('option', { value: 'yellow' }, `Yellow (${n('yellow')})`),
    h('option', { value: 'red' }, `Red (${n('red')})`),
    n('unreachable') ? h('option', { value: 'unreachable' }, `Unreachable (${n('unreachable')})`) : null);
  onlySel.value = ui.only;
  const byType = new Map();
  for (const r of all) { const t = clusterKind(r.c).type; byType.set(t, (byType.get(t) || 0) + 1); }
  const typeSel = h('select#clusters-type', { 'aria-label': 'Cluster type', onchange: (e) => { ui.type = e.target.value; draw(); } },
    h('option', { value: 'all' }, `All types (${all.length})`),
    ...CLUSTER_TYPES.map((t) => h('option', { value: t.id }, `${t.label} (${byType.get(t.id) || 0})`)));
  typeSel.value = ui.type;
  return h('span.cl-searchbox', btn,
    h('span#clusters-search-box.cl-search', { role: 'group', 'aria-label': 'Search, sort and filter' },
      h('input#clusters-search', { type: 'search', value: ui.text, 'aria-label': 'Search clusters',
        placeholder: 'name, URL, tag, jump host, version, repository',
        oninput: (e) => { ui.text = e.target.value; draw(); } }),
      sortSel,
      h('button.btn.sm', { type: 'button', style: { minWidth: '72px' },
        title: ui.sort === 'health' ? (ui.dir === -1 ? 'Worst first \u2014 click for best first' : 'Best first \u2014 click for worst first')
          : ui.dir === 1 ? 'Ascending \u2014 click for descending' : 'Descending \u2014 click for ascending',
        onclick: () => { ui.dir = -ui.dir; draw(); } }, ui.sort === 'health' ? (ui.dir === -1 ? '\u25bc worst first' : '\u25b2 best first') : ui.dir === 1 ? '\u25b2 asc' : '\u25bc desc'),
      onlySel,
      typeSel,
      h('span.muted.cl-shown', { style: { fontSize: '11.5px', whiteSpace: 'nowrap' } }, shownText(all, shown)),
      h('button.btn.sm.ghost.cl-clear', { type: 'button', title: 'Clear the search, sort and filter', hidden: !filtered(),
        onclick: () => { resetFilter(); draw(); } }, 'Clear')));
}

const shownText = (all, shown) => (shown.length === all.length ? `${all.length} cluster${all.length === 1 ? '' : 's'}` : `${shown.length} of ${all.length} shown`);

/**
 * What typing changes in the box — the count shown and whether Clear is offered — changed in
 * place. The box itself is rebuilt only with the controls' own choices: rebuilt on the first
 * character typed (the box was keyed on the text and the count), it took the field being typed
 * into with it, and the rest of the search went to the page.
 */
function paintSearchBox(box, all, shown) {
  const t = box.querySelector('.cl-shown');
  const text = shownText(all, shown);
  if (t && t.textContent !== text) t.textContent = text;
  const clear = box.querySelector('.cl-clear');
  if (clear && clear.hidden !== !filtered()) clear.hidden = !filtered();
}

/**
 * What this page built last time, kept by signature (lib/keyed.js). The page redraws on
 * every push from the core; a row, chart or card whose cluster did not change is the same
 * element as before, and mount() leaves it where it is.
 */
const built = nodeCache();
/** Anything showing "5 min ago" is rebuilt at least once a minute. */
const minute = () => Math.floor(Date.now() / 60000);
/** The rows on screen, in table order: what Export CSV writes. */
let lastRows = [];

/** Everything a cluster's row is drawn from. */
function rowSig(r) {
  const q = requestsFor(r.c.id);
  return [clusterRev(r.c.id), objId(r.d), objId(r.cl), r.cl && r.cl.state, objId(r.c),
    (alertCounts && alertCounts.get(r.c.id)) || 0, q.last5m, q.perMinute.toFixed(1), minute(), objId(state.defaults),
    objId(state.indices.get(r.c.id)), clusterKindRev()].join('|');
}

/** Reachable was answered as "no": the one definition: the rows marked red, the pointer line above the table. */
export function unreachableRows(rows) {
  return rows.filter((r) => healthState(r.d) === 'unreachable');
}

/* ------------------------------ focus from an alert ------------------------------ */

/**
 * The cluster an unreachable alert's "Go to" asked for, until it has been shown. Kept across
 * draws: the page may open before the cluster's state has arrived.
 */
let focusDown = null;
const cssId = (id) => String(id).replace(/["\\]/g, '\\$&');

/**
 * Make the asked-for cluster visible before drawing: a search or "Show" filter that would
 * hide its row is cleared. Done once; if the cluster is not loaded yet, the next draw tries.
 */
function prepareFocus(all) {
  if (!focusDown || focusDown.prepared) return;
  const id = focusDown.cluster;
  const row = id ? all.find((r) => r.c.id === id) : null;
  if (id && !row) return;   // not loaded yet: try again on the next draw
  focusDown.prepared = true;
  if (!visibleRows(all).some((r) => !id || r.c.id === id)) { ui.text = ''; ui.only = 'all'; }
}

/** After the draw: scroll to its row (or the pointer line) and flash it, then forget the hint. */
function revealFocused() {
  if (!focusDown || !focusDown.prepared) return;
  const id = focusDown.cluster;
  const sel = id ? `tr[data-cluster="${cssId(id)}"]` : '.cl-down-note';
  if (revealFocus(host, sel)) focusDown = null;
}

function draw() {
  if (!host) return;
  alertCounts = alertsByCluster();
  currentPrefs();
  const list = activeClusters();
  const all = list.map((c) => ({ c, d: state.data.get(c.id) || {}, cl: client(c.id) }));
  prepareFocus(all);
  const rows = visibleRows(all);
  lastRows = rows;
  for (const r of all) r.sig = rowSig(r);
  // A row is rebuilt when what it reads changes; the keyboard on its ▸ (or its name) stays there.
  const act = document.activeElement;
  const keepChevron = act && host.contains(act) && act.matches('button.cl-chev') ? act.closest('tr').dataset.cluster : null;
  built.begin();

  mount(host,
    zabbixNote(),
    downNote(unreachableRows(rows).length),
    summaryCard(rows, all),
  );
  built.end();
  paintOpenMarks();
  stopLiveForClosed();
  scheduleHeadSync();
  revealFocused();
  if (keepChevron && !act.isConnected) {
    const again = host.querySelector(`tr[data-cluster="${cssId(keepChevron)}"] button.cl-chev`);
    if (again) again.focus({ preventScroll: true });
  }
  if (focusSearch) {
    focusSearch = false;
    const i = document.getElementById('clusters-search');
    if (i) i.focus({ preventScroll: true });
  }
}

/**
 * The Zabbix cluster list could not be read (0.3.109, config.js zabbixListText): a cluster that
 * comes from Zabbix is missing, and the page says so and why — never a list that just got shorter.
 */
function zabbixNote() {
  const t = zabbixListText(state.zabbixList);
  if (!t) return null;
  return h('div.banner.warn.cl-zbx-note', { role: 'note', dataset: { zbx: state.zabbixList.neverRead ? 'empty' : 'stale' } },
    h('div', h('div.ttl', t.title), h('div', t.body)));
}

/**
 * One line above the table when any cluster in it is unreachable. They are rows like any
 * other, in their A–Z place; what is wrong with each, Retry and Diagnose are on the Alerts
 * page, and this says so and links there.
 */
function downNote(n) {
  if (!n) return null;
  const link = canOpenPage('alerts')
    ? h('a.cl-alink', { href: '#/alerts', onclick: (e) => { e.preventDefault(); navigateTo('alerts'); } }, 'Alerts \u2192')
    : 'Alerts';
  return h('div.cl-down-note', { role: 'note' },
    h('i.cl-dot', { 'aria-hidden': 'true' }),
    h('span', h('b', `${n} unreachable`), `: listed in the table${ui.sort === 'name' && ui.dir === 1 ? ' in A\u2013Z order' : ''}. Reasons, Retry and Diagnose are at the top of `, link));
}

/* ------------------------------- editing a cluster ------------------------------- */

/**
 * Who may add or change a cluster here: an operator or an admin, the rule the core
 * enforces (writes.js, CLUSTER_SAVE). Removing one and its credential stay on the Config
 * page, an admin's.
 */
const mayEdit = () => roleMayManageClusters() && !isSnapshotMode();
/** …and this one: it must be in the config file, not a Zabbix host (edited there). */
const mayEditCluster = (c) => mayEdit() && c.source !== 'zabbix' && !!rawClusterOf(c);

async function openEditor(c) {
  const raw = rawClusterOf(c);
  if (raw && await editCluster(raw)) draw();
}

/* -------------------------------- the name -------------------------------- */

/**
 * A cluster's name opens its details, as the row and its ▸ do (0.3.114: the expanded row; the hover
 * view it opened in 0.3.112 is gone). Edit and the cluster's pages are in the details' head
 * (detailActions). No caret: it is not a menu.
 */
function nameButton(c) {
  return h('button.cl-name', { type: 'button',
    title: `${c.url}${c.tags && c.tags.length ? '\n' + c.tags.join(', ') : ''}\nOpen or close its details: Edit, ${pageLabel('shards')}, ${pageLabel('snapshots')}, Live logs`,
    onclick: (e) => { e.stopPropagation(); toggleRow(c.id); } }, h('span.cl-name-t', c.name));
}

/**
 * CI / DI / On-Prem beside the name (core/cluster-kind.js — the one definition the alert
 * rules read too): what the cluster is, and so whether "no snapshot" means anything.
 */
function typeBadge(c) {
  const k = clusterKind(c);
  const how = k.slmExpected ? 'SLM snapshots expected' : 'no SLM snapshots expected';
  const ulm = k.ulm.enabled ? `ULM archives its logs to S3${k.ulm.bucket ? ` (${k.ulm.bucket})` : ''}` : 'no ULM archive';
  return h(`span.cl-type.cl-type-${k.type}`, { title: `${k.label} cluster · ${ulm} · ${how}${k.set.type ? '' : ' (type not set: On-Prem defaults)'}` }, k.label);
}

/* ------------------------------- the summary table ------------------------------- */

/**
 * Normal is quiet, a problem is loud. A state that is as it should be is plain text; one
 * that is not is coloured text with a dot in front, so it is never told by hue alone.
 * `kind`: 'warn' (amber) or 'bad' (red). Health is the one state that keeps its dot all the
 * time (healthFlag); everything else gets it only when something is wrong.
 */
function flag(text, kind, title) {
  return h(`span.q.${kind}`, title ? { title } : null, h('i.qdot', { 'aria-hidden': 'true' }), text);
}

/**
 * A row's Health: a pill in the state's own colour (green, yellow, red; grey while loading),
 * the state as its word. The reason — unassigned shards, why it cannot be reached — is on
 * hover and read out, not in the cell: the list reads at a glance, the detail when asked.
 */
const HEALTH_PILL = { green: 'green', yellow: 'yellow', red: 'red', unreachable: 'red', loading: 'grey' };
function healthFlag(r) {
  const { d } = r;
  const st = healthState(d);
  let title = '';
  if (st === 'unreachable') {
    const why = unreachableReason(r.cl).label;
    const err = (r.cl && r.cl.lastError && r.cl.lastError.message) || '';
    title = `${err ? `${why}: ${err}` : why} \u2014 see Alerts`;
  } else if (st === 'yellow' || st === 'red') {
    const a = shardAllocation(d.health);
    const un = a ? a.unassigned : null;
    title = un > 0 ? `${un} unassigned shard${un === 1 ? '' : 's'}` : '';
  }
  const word = st === 'loading' ? 'loading' : st === 'unreachable' ? 'Unreachable' : st[0].toUpperCase() + st.slice(1);
  return h(`span.pill.${HEALTH_PILL[st]}.cl-health`, { title: title || null, 'aria-label': title ? `${word}: ${title}` : null },
    h('i.dot'), word);
}

/**
 * One function per column id, drawing that column's cell. The header, the CSV and the
 * Columns panel all come from the same column list, so a column cannot be on screen and
 * missing from the file, or the other way round.
 */
const CELLS = {
  name: (r) => h('td.cl-name-td', nameButton(r.c), typeBadge(r.c)),
  version: (r) => h('td.mono', versionOf(r.d) || '–'),
  // The JVM the nodes run on. A cluster mid-upgrade has more than one, and saying "mixed"
  // with the breakdown on hover beats picking whichever node answered first.
  jdk: (r) => {
    const j = jvmSummary(r.d.nodes);
    return h('td.mono', { title: j.detail, style: { fontSize: '11.5px' } },
      j.text === 'unknown' ? h('span.muted', 'unknown') : j.mixed ? flag(j.text, 'warn') : j.text);
  },
  health: (r) => {
    const { d } = r;
    const via = d.fromZabbix && d.fromZabbix.parts.includes('health')
      // Where the figure came from, when it is Zabbix's measurement rather than this tab's.
      ? h('div.muted', { style: { fontSize: '10.5px' }, title: 'Measured by Zabbix, not by this app \u2014 so Elasticsearch is not asked again' },
          `via Zabbix \u00b7 ${d.fromZabbix.healthAge === null ? 'age unknown' : `${Math.round(d.fromZabbix.healthAge)}s ago`}`)
      : null;
    return h('td', healthFlag(r), via);
  },
  // Centred, and every cell below clips to its column (.cl-clip): nothing overlaps its neighbour.
  nodes: (r) => h('td.num', h('span.cl-clip', r.d.health ? `${r.d.health.number_of_nodes} (${r.d.health.number_of_data_nodes} data)` : '–')),
  // The disk used % large — the cluster's disk figure (common.js clusterDiskOf: its fullest data
  // node), coloured by its disk level like the bar beside it and the alert (0.3.114: it was the
  // cluster average against the cluster's own watermarks, so 90 % could be green) — the index size small after it.
  size: (r) => {
    const sz = clusterSize(r), k = clusterDiskOf(r.c, r.d);
    const pct = k.pct === null ? null : h(`span.cl-size-pct${k.tone ? `.${k.tone}` : ''}`, diskPctText(k.pct));
    const idx = sz >= 0 ? h('span.cl-size-idx', bytes(sz)) : null;
    return h('td.num', { title: `${pct ? `${diskFigureText(k)} ` : ''}${sz >= 0 ? `Index size ${bytes(sz)} (store size of the indices on this cluster).` : 'Index size not known.'}` },
      h('span.cl-clip', pct || idx ? [pct, idx] : h('span.muted', '–')));
  },
  disk: (r) => h('td.cl-disk-td', isDown(r)
    // Not answering: what the disk held at the last answer is not what it holds now. No bar,
    // no tick, no threshold colour — and it says why.
    ? h('span.muted', { title: 'The cluster is not answering, so its disk use is not known now.' }, 'unknown while unreachable')
    : h('span.cl-clip', diskCell(r.d.disk, r.d.clusterSettings, { dataNodes: true, compact: true, disk: clusterDiskOf(r.c, r.d) }))),
  // A button, as in 0.3.2: Running in green only when it looks after the log indices, red
  // otherwise (0.3.44), a red dot beside it when a log index is in an ILM error step
  // (lifecycle-errors.js — the one definition). Click opens the row.
  ilm: (r) => {
    const { d } = r;
    return h('td', d.ilm || (d.switchedOff && d.switchedOff.ilm)
      ? lifecycleButton(r, 'ILM', lifecycleView('ILM', d, logPattern(r), r.c), ilmErrorsOf(d, logPattern(r)), ilmErrorTitle)
      : h('span.muted', '\u2013'));
  },
  slm: (r) => {
    const { d } = r;
    if (!d.slmStatus) return h('td', h('span.muted', d.slmSupported === false ? 'n/a' : '\u2013'));
    return h('td', lifecycleButton(r, 'SLM', lifecycleView('SLM', d, logPattern(r), r.c), slmErrorsOf(d, logPattern(r)), slmErrorTitle));
  },
  repo: (r) => {
    const names = (r.d.repos || []).map((x) => x.name);
    return h('td', names.length
      ? h('div', { style: { display: 'grid', gap: '2px' } }, ...names.slice(0, 3).map((n) => h('span.mono', { style: { fontSize: '11.5px' } }, n)),
          names.length > 3 ? h('span.muted', { style: { fontSize: '11px' } }, `+${names.length - 3} more`) : null)
      : h('span.muted', Array.isArray(r.d.repos) ? 'none' : '–'));
  },
  snapshot: (r) => h('td', snapshotCellFor(r.c, r.d, state.defaults.snapshotStaleHours)),
  // A link to that cluster's alerts, not a button that opens all of them; nothing to open, no link.
  alerts: (r, byCluster) => {
    const n = byCluster.get(r.c.id) || 0;
    if (!n) return h('td.num', h('span.muted', { 'aria-label': 'no open alerts' }, '\u2014'));
    const label = `${n} open alert${n === 1 ? '' : 's'} for ${r.c.name}`;
    return h('td.num', canOpenPage('alerts')
      ? h('a.cl-alink', { href: '#/alerts', title: `Open the Alerts page, showing ${r.c.name} only`, 'aria-label': label,
          onclick: (e) => { e.preventDefault(); openClusterAlerts(r.c.id); } }, `${n} \u2192`)
      : h('span', { title: label }, String(n)));
  },
  // Requests THIS app sent to the cluster — its share of the cluster's load.
  reqs: (r) => {
    const q = requestsFor(r.c.id);
    return h('td.num', { title: `${q.perMinute.toFixed(1)} per minute · ${q.perSecond.toFixed(2)} per second, over the last ${Math.round(requestLoad.windowSec / 60)} minutes` },
      h('span', { style: { fontVariantNumeric: 'tabular-nums' } }, String(q.last5m)),
      h('span.muted', { style: { fontSize: '10.5px' } }, ` · ${q.perMinute.toFixed(1)}/min`));
  },
};

/**
 * The ILM/SLM button: the pill lifecycleView decides (Running green / red, Stopped red,
 * Running ? grey), why in its tooltip; a red dot (never a count) when `errs` has any.
 */
export function lifecycleButton(r, label, view, errs, titleOf) {
  const title = [view.why, errs.count ? titleOf(errs) : '', 'Click for the cluster\u2019s details.'].filter(Boolean).join('\n\n');
  return h('span.cl-lc', h(`button.pill.cl-pillbtn.${view.tone}`, {
    type: 'button', title, 'aria-label': `${label} ${view.word}${view.covered === false ? ', not looking after the log indices' : ''}${errs.count ? ', has errors' : ''} \u2014 open details for ${r.c.name}`,
    // Opens the row's details (never closes them: the pill asks to see them).
    onclick: (e) => { e.stopPropagation(); if (!isOpen(r.c.id)) toggleRow(r.c.id); },
  }, view.word), errs.count ? h('i.cl-errdot', { title: titleOf(errs), role: 'img', 'aria-label': 'errors' }) : null);
}

/** One summary cell, as the list draws it (CELLS): for tools/unit, which checks the disk colours. */
export const summaryCell = (id, r) => CELLS[id](r);

/** The CSV's yes / no / empty (unknown) for "looks after the log indices". */
const coveredCsv = (v) => (v.covered === true ? 'yes' : v.covered === false ? 'no' : v.covered === 'part' ? 'part' : '');

/**
 * The CSV's fields per column: [suffix, value]. The header is the column's name as this
 * person sees it, with the suffix in brackets for a column that exports more than one
 * figure. Raw values — bytes, ISO dates, plain counts — and empty for "not known".
 */
const CSV = {
  name: [['', (r) => r.c.name], ['URL', (r) => r.c.url]],
  version: [['', (r) => versionOf(r.d)]],
  jdk: [['', (r) => jvmSummary(r.d.nodes).text], ['detail', (r) => jvmSummary(r.d.nodes).detail]],
  health: [['', (r) => stateLabel(r)]],
  nodes: [['', (r) => (r.d.health ? r.d.health.number_of_nodes : '')], ['data', (r) => (r.d.health ? r.d.health.number_of_data_nodes : '')]],
  size: [['bytes', (r) => (clusterSize(r) >= 0 ? clusterSize(r) : '')]],
  disk: [['%', (r) => (r.d.disk && isFinite(r.d.disk.percent) ? r.d.disk.percent.toFixed(2) : '')],
    // The figure the row is coloured and sorted by (clusterDiskOf), and its level: what the Size % shows.
    ['fullest node %', (r) => { const k = clusterDiskOf(r.c, r.d); return k.of === 'node' ? k.pct.toFixed(2) : ''; }],
    ['level', (r) => { const k = clusterDiskOf(r.c, r.d); return k.pct === null ? '' : k.level || 'ok'; }],
    ['used bytes', (r) => (r.d.disk && isFinite(r.d.disk.used) ? r.d.disk.used : '')],
    ['total bytes', (r) => (r.d.disk && isFinite(r.d.disk.total) ? r.d.disk.total : '')],
    // Where it stands against the cluster's own watermarks: the same answer as the bar.
    ['watermark', (r) => diskAgainstWatermarks(r.d.disk, r.d.clusterSettings).label],
    ['high watermark %', (r) => { const w = diskAgainstWatermarks(r.d.disk, r.d.clusterSettings); return w.known ? w.high : ''; }]],
  ilm: [['', (r) => (r.d.ilm && r.d.ilm.operation_mode) || ''],
    ['covers log indices', (r) => coveredCsv(lifecycleView('ILM', r.d, logPattern(r)))],
    ['log indices in error', (r) => { const e = ilmErrorsOf(r.d, logPattern(r)); return e.known ? e.count : ''; }]],
  slm: [['', (r) => (r.d.slmStatus && r.d.slmStatus.operation_mode) || (r.d.slmSupported === false ? 'n/a' : '')],
    ['covers log indices', (r) => (r.d.slmStatus ? coveredCsv(lifecycleView('SLM', r.d, logPattern(r), r.c)) : '')],
    ['policies failing', (r) => { const e = slmErrorsOf(r.d, logPattern(r)); return e.known ? e.count : ''; }]],
  repo: [['', (r) => (r.d.repos || []).map((x) => x.name).join('|')], ['locations', (r) => (r.d.repos || []).map((x) => x.location).join('|')]],
  snapshot: [['', (r) => { const s = lastSnapshotOf(r.d); return s ? s.id : ''; }],
    ['status', (r) => { const s = lastSnapshotOf(r.d); return s ? s.status : ''; }],
    ['at', (r) => { const s = lastSnapshotOf(r.d); return s ? new Date(s.start).toISOString() : ''; }]],
  alerts: [['', (r) => (alertCounts || alertsByCluster()).get(r.c.id) || 0]],
  reqs: [['', (r) => requestsFor(r.c.id).last5m]],
};

/**
 * The CSV for `rows` under `cols` (visible columns, in order, with their names): the
 * headers, and one object per row keyed by them. Two columns renamed alike stay two.
 */
export function csvTable(rows, cols) {
  const headers = [], getters = [];
  // A cluster that is not answering has no figures now: blank, as on screen, and its state said.
  const withState = cols.some((c) => c.id === 'health') ? cols : [...cols, { id: 'health', name: 'State' }];
  for (const col of rows.some(isDown) ? withState : cols) {
    for (const [suffix, get] of CSV[col.id] || []) {
      const base = suffix ? `${col.name} (${suffix})` : col.name;
      let name = base;
      for (let n = 2; headers.includes(name); n++) name = `${base} ${n}`;
      headers.push(name); getters.push((r) => (isDown(r) && !DOWN_KEEPS.has(col.id) ? '' : get(r)));
    }
  }
  return { headers, data: rows.map((r) => Object.fromEntries(headers.map((k, i) => [k, getters[i](r)]))) };
}

function exportSummary() {
  const { headers, data } = csvTable(lastRows, visibleColumns(prefs));
  download(`es-cluster-summary-${new Date().toISOString().slice(0, 10)}.csv`, toCsv(data, headers), 'text/csv');
}

function summaryCard(rows, all) {
  const cols = visibleColumns(prefs);
  const colSig = cols.map((c) => `${c.id}:${c.name}`).join(',');
  const onSort = (key) => { ui.dir = ui.sort === key ? -ui.dir : 1; ui.sort = key; draw(); };
  const byCluster = alertCounts || alertsByCluster();
  const trs = [];
  openShown = new Set();
  rows.forEach((r) => {
    trs.push(...built.get(`row:${r.c.id}`, `${r.sig || rowSig(r)}|${colSig}|${mayEdit()}`, () => rowNodes(r, byCluster, cols)));
    // Its details under it, when open (the expanded row): the same element every draw.
    if (isOpen(r.c.id)) { openShown.add(r.c.id); trs.push(detailRow(r, cols.length + 1)); }
  });

  const total = all.length;
  // Unknown is not reachable: a cluster whose health was never read (Client basis, before
  // the page's ask is answered) is counted apart rather than passed off as fine.
  const unread = rows.filter((r) => !isDown(r) && (!r.d || r.d.healthUnknown || !r.d.updatedAt)).length;
  const end = rows.length === 0 ? '' : `End of the list \u00b7 ${rows.length} cluster${rows.length === 1 ? '' : 's'}`
    + (unread ? ` \u00b7 ${unread} not read yet` : '');
  const emptyText = !total ? 'No clusters configured' : 'No cluster matches the search';

  // The card and its buttons are kept for as long as the page is open: the Columns panel is
  // anchored to its button, and a button replaced under an open panel would leave it
  // anchored to nothing. The table inside (heads and scroll box) is rebuilt with the sort,
  // the columns or the row count; the rows are put into its kept <tbody> as they are.
  // …and with who is looking: "+ Add cluster" is in the shell, and only for a role that may.
  const shell = built.get('summary', `${isSnapshotMode()}|${mayEdit()}`, () => buildCard());
  const counts = healthCounts(all, (r) => healthState(r.d));
  const box = built.get('searchbox', [ui.search || filtered(), ui.sort, ui.dir, ui.only, ui.type, clusterKindRev(), all.map((r) => clusterKind(r.c).type).join(','), all.length,
    counts.green, counts.yellow, counts.red, counts.unreachable].join('|'), () => searchBox(all, rows));
  paintSearchBox(box, all, rows);
  const boxAt = shell.querySelector('.cl-searchbox');
  if (boxAt !== box) boxAt.replaceWith(box);
  paintAges();
  let fresh = false;
  const block = built.get('summary-table', [ui.sort, ui.dir, colSig, rows.length === 0, emptyText].join('|'), () => {
    fresh = true;
    return buildTable(cols, trs, { sort: ui.sort, dir: ui.dir, onSort, emptyText });
  });
  const holder = shell.querySelector('.cl-tbl-holder');
  if (holder.firstChild !== block) { holder.replaceChildren(block); watchHeads(block); }
  if (!fresh && rows.length) reconcile(block.querySelector('tbody'), trs);
  const endEl = shell.querySelector('.cl-end');
  if (endEl && endEl.textContent !== end) endEl.textContent = end;
  if (endEl) endEl.hidden = !end;
  return shell;
}

/**
 * The card: the title, the search box beside it, and at the right the table's tools —
 * Columns, Export CSV, Refresh with its minutes badge. The tools stay out of sight until
 * the pointer is over that corner or the keyboard reaches them (app.css .cl-tools): read
 * a hundred times for every time a column is hidden.
 */
function buildCard() {
  const shell = h('section.card.cl-summary',
    h('header',
      h('h2', 'Cluster summary'),
      h('span.cl-searchbox'),
      h('div.cl-tools', { title: 'Table options' },
        // Adding a cluster is an operator's job as much as an admin's (core: CLUSTER_SAVE);
        // the Config page, where an admin also adds one, is not offered to operators.
        mayEdit() ? h('button#cl-add.btn.sm', { type: 'button', title: 'Add a cluster to the config',
          onclick: async () => { if (await editCluster(null)) draw(); } }, '+ Add cluster') : null,
        h('button#cl-columns.btn.sm', { type: 'button', 'aria-haspopup': 'dialog', 'aria-expanded': 'false',
          title: 'Show or hide the columns, the tiles and the sections of an open row', onclick: (e) => openColumns(e.currentTarget) }, 'Columns \u25be'),
        h('button.btn.sm', { type: 'button', onclick: exportSummary, title: 'The rows on screen, in the columns on screen' }, 'Export CSV'),
        isSnapshotMode() ? null : refreshButton(() => { sizeStores.clear(); return refreshAll({ force: true, selected: true }); }, { title: 'read every cluster on screen again', id: 'cl-refresh' }))),
    h('div.body', h('div.cl-tbl-holder'), h('div.cl-end')));
  return shell;
}

/** The refresh button names how old the data is in its tooltip and label (the icon carries no text). */
function paintAges() {
  const btn = host && host.querySelector('.cl-tools .refresh-btn');
  if (!btn) return;
  btn.setAttribute('aria-label', state.lastRefresh ? `Refresh \u2014 last refreshed ${ago(state.lastRefresh)}` : 'Refresh');
  btn.title = state.lastRefresh ? `Refresh \u00b7 last refreshed ${dt(state.lastRefresh)}` : 'Refresh';
}

/**
 * The summary table.
 *
 * The table is part of the page: every row is in it and the page scrolls, with no box of
 * its own. Its column heads stay pinned under the top bar while the page scrolls. Two
 * things fight over that: a table wider than the window needs a horizontal scroll box, and
 * any box that scrolls (overflow-x: auto) is where position: sticky sticks — so a sticky
 * <th> inside it pins to the box, which does not scroll vertically, and never pins at all.
 *
 * So the heads people see are a strip OUTSIDE the scroll box, sticky to the page, and the
 * table keeps its real <thead> for meaning (scope, aria-sort, what a screen reader reads
 * and the column widths) but folded to no height. The strip copies the real heads' widths
 * whenever they change (ResizeObserver) and follows the box's horizontal scroll, so it
 * lines up with its columns at any width; a sideways wheel over the strip scrolls the box.
 */
function buildTable(cols, trs, { sort, dir, onSort, emptyText }) {
  // The arrow and aria-sort every sortable head uses (core/sort.js); this strip is its own
  // shape only because it is pinned outside the scroll box.
  const st = { key: sort, dir };
  const arrow = (col) => (sortArrow(st, col.id) ? ` ${sortArrow(st, col.id)}` : null);
  const ariaSort = (col) => ariaSortOf(st, col.id);
  // The first column is the details ▸: no name, nothing to sort by.
  const thead = h('thead.cl-thead', h('tr',
    h('th.cl-xth', { 'aria-label': 'Details' }, h('span.cl-th-in', '')),
    ...cols.map((col) => h(`th.sortable${col.num ? '.num' : ''}`, {
      scope: 'col', 'data-col': col.id, 'aria-sort': ariaSort(col),
      // No tab stop — the strip above is what the keyboard uses — but a screen reader's
      // own "click" on a head still sorts.
      onclick: () => onSort(col.id),
    }, h('span.cl-th-in', col.name, arrow(col))))));
  const tbody = h('tbody');
  if (!trs.length) tbody.append(h('tr', h('td', { colspan: cols.length + 1 }, empty(emptyText))));
  trs.forEach((r) => tbody.append(r));
  const tbl = h('table.tbl.cl-tbl', thead, tbody);
  const scroller = h('div.tbl-wrap.cl-scroll', tbl);

  const strip = h('div.cl-head', { role: 'group', 'aria-label': 'Sort the cluster summary' },
    h('div.cl-head-row',
      h('span.cl-hcell.cl-hcell-x', { 'aria-hidden': 'true' }),
      ...cols.map((col) => h(`button.cl-hcell${col.num ? '.num' : ''}`, {
        type: 'button', 'data-col': col.id, 'aria-sort': ariaSort(col),
        'aria-label': `Sort by ${col.name}${sort === col.id ? `, sorted ${ariaSort(col)}` : ''}`,
        title: sort === col.id ? `Sorted by ${col.name} — click to reverse` : `Sort by ${col.name}`,
        onclick: () => onSort(col.id),
      }, h('span.cl-th-in', col.name, arrow(col))))));
  scroller.addEventListener('scroll', () => followScroll(strip, scroller), { passive: true });
  strip.addEventListener('wheel', (e) => {
    if (Math.abs(e.deltaX) <= Math.abs(e.deltaY) || scroller.scrollWidth <= scroller.clientWidth) return;
    scroller.scrollLeft += e.deltaX;
    e.preventDefault();
  }, { passive: false });

  return h('div.cl-tbl-block', strip, scroller);
}

/* ------------------------- keeping the pinned heads in line ------------------------- */

function followScroll(strip, scroller) {
  const row = strip.firstChild;
  if (row) row.style.transform = scroller.scrollLeft ? `translateX(${-scroller.scrollLeft}px)` : '';
}

/** Copy the real heads' widths onto the strip. Reads first, then writes: one layout. */
function syncHeads(shell) {
  const tbl = shell.querySelector('table.cl-tbl');
  const strip = shell.querySelector('.cl-head');
  if (!tbl || !strip || !tbl.tHead) return;
  const ths = [...tbl.tHead.rows[0].cells];
  const tw = tbl.getBoundingClientRect().width;
  if (!tw) return;
  const ws = ths.map((th) => th.getBoundingClientRect().width);
  const row = strip.firstChild;
  row.style.width = `${tw}px`;
  [...row.children].forEach((cell, i) => { if (ws[i] !== undefined) cell.style.width = `${ws[i]}px`; });
  const scroller = shell.querySelector('.cl-scroll');
  // How much of the table is in view: an open details row is held to it (app.css .cl-detail),
  // so a table wider than the window scrolls its columns and never the details.
  if (scroller && scroller.clientWidth) shell.style.setProperty('--cl-view-w', `${scroller.clientWidth}px`);
  followScroll(strip, scroller);
}

let headsRO = null;
let headsShell = null;
function watchHeads(shell) {
  headsShell = shell;
  if (typeof ResizeObserver !== 'function') return;
  if (!headsRO) headsRO = new ResizeObserver(() => { if (headsShell && headsShell.isConnected) syncHeads(headsShell); });
  headsRO.disconnect();
  const tbl = shell.querySelector('table.cl-tbl');
  headsRO.observe(tbl);
  for (const th of tbl.tHead.rows[0].cells) headsRO.observe(th);
}

let headSyncQueued = false;
function scheduleHeadSync() {
  if (headSyncQueued || typeof requestAnimationFrame !== 'function') return;
  headSyncQueued = true;
  requestAnimationFrame(() => { headSyncQueued = false; if (headsShell && headsShell.isConnected) syncHeads(headsShell); });
}

/**
 * The top bar's height, as --head-fix-h on the root, for the strip's `top`. The bar wraps
 * onto a second line in a narrow window or a Zabbix frame, so it is measured, not assumed.
 */
let headWatch = null;
function trackHeadHeight() {
  const head = document.querySelector('.head-fix');
  if (!head || typeof ResizeObserver !== 'function' || (headWatch && headWatch.el === head)) return;
  if (headWatch) headWatch.ro.disconnect();
  const ro = new ResizeObserver(() => {
    document.documentElement.style.setProperty('--head-fix-h', `${head.getBoundingClientRect().height}px`);
  });
  ro.observe(head);
  headWatch = { el: head, ro };
}

/* ---------------------------------- the rows ---------------------------------- */

/**
 * One cluster's row. Its details open in a row of their own just under it — the expanded row
 * (0.3.114, the owner: "Remove Hover view completely. Only Expanded view"; the hover view of
 * 0.3.106–0.3.113 is gone): a click on any plain cell of the row, its ▸ (or Enter on it) or its
 * name opens them, and the same again closes them. Several may be open at once. A cluster that is
 * not answering opens too: its details are the head — Edit and the cluster's pages — and a line
 * that says where to see what is wrong (Alerts).
 */
function rowNodes(r, byCluster, cols) {
  const { c } = r;
  const down = isDown(r);
  const cell = (col) => (!down || col.id === 'name' || DOWN_KEEPS.has(col.id) || col.id === 'disk'
    ? CELLS[col.id](r, byCluster)
    : h(`td${col.num ? '.num' : ''}`, h('span.muted', { 'aria-label': 'not known' }, '—')));
  // Drawn closed; which rows are open is marked in place (paintOpenMarks), so opening one never
  // rebuilds the row under the pointer.
  const chevron = h('td.cl-xtd', h('button.cl-chev', {
    type: 'button', 'aria-expanded': 'false',
    'aria-label': `Details of ${c.name}`,
    title: down ? `Details of ${c.name}: Edit, and where to see why it is not answering`
      : `Details of ${c.name}: Edit, nodes, disk, repositories`,
    onclick: (e) => { e.stopPropagation(); toggleRow(c.id); },
  }, h('span', { 'aria-hidden': 'true' }, '▸')));
  // The whole row is the handle: a click on any plain cell opens or closes its details. Its own
  // controls — the name, the alerts link, the ILM/SLM pills, the ▸ — keep their meaning.
  return [h(`tr${down ? '.cl-row-down' : '.cl-row'}`, { 'data-cluster': c.id,
    onclick: (e) => {
      const t = e.target instanceof Element ? e.target : null;
      if (t && t.closest('button, a, input, select, label, .menu-pop')) return;
      toggleRow(c.id);
    } }, chevron, ...cols.map(cell))];
}

/* ------------------------------ the expanded row ------------------------------ */

/**
 * The open rows, by cluster id: the details <tr> under each, kept across draws (a redraw puts the
 * same element back, it does not build a new one), and what it was last filled from (fillDetail).
 * Kept while the page is left and opened again, as the rows the operator opened.
 */
const opened = new Map();
let detailSeq = 0;
const isOpen = (id) => opened.has(id);
/** The open rows drawn in the last draw: an open row filtered out of the list reads nothing live. */
let openShown = new Set();

function openRow(id) {
  if (!opened.has(id)) opened.set(id, { tr: null, td: null, body: null, domId: `cl-detail-${++detailSeq}`, sig: '', print: '', prints: null });
}
/** Open or close a row's details, and draw. The row itself is not rebuilt, so the keyboard stays on what was pressed. */
function toggleRow(id) {
  if (opened.has(id)) opened.delete(id); else openRow(id);
  draw();
}

/** The ▸ and the row of each open cluster are marked; every other row is not. In place, nothing rebuilt. */
function paintOpenMarks() {
  if (!host) return;
  for (const tr of host.querySelectorAll('tr.cl-row, tr.cl-row-down')) {
    const o = opened.get(tr.dataset.cluster);
    const on = !!o;
    tr.classList.toggle('open', on);
    const b = tr.querySelector('button.cl-chev');
    if (!b) continue;
    if (b.getAttribute('aria-expanded') !== String(on)) {
      b.setAttribute('aria-expanded', String(on));
      b.firstChild.textContent = on ? '▾' : '▸';
    }
    if (on) { if (b.getAttribute('aria-controls') !== o.domId) b.setAttribute('aria-controls', o.domId); }
    else if (b.hasAttribute('aria-controls')) b.removeAttribute('aria-controls');
  }
}

/**
 * The details row of an open cluster: the kept <tr>, its cell spanning every column, filled again
 * only when what it shows changed (fillDetail).
 */
function detailRow(r, span) {
  const o = opened.get(r.c.id);
  if (!o.tr) {
    o.body = h('div.cl-detail', { id: o.domId, role: 'region' });
    o.td = h('td', { colSpan: span }, o.body);
    o.tr = h('tr.cl-detail-row', { 'data-detail': r.c.id }, o.td);
  }
  if (o.td.colSpan !== span) o.td.colSpan = span;
  fillDetail(r, o);
  return o.tr;
}

/**
 * The texts in the details that move with the clock alone ("read 2 min ago", "… · 3 h ago", a run's
 * time that becomes its date at midnight), and the plain texts whose tooltip says an age (a backup
 * size, exact or "not measured", "measured 7 min ago"; rates "between the last two readings, 57 s
 * apart"): said in place, so a minute passing does not rebuild the details. Only on text-only
 * elements: their text is blanked for the comparison and put back as one string.
 */
const AGES = '.cl-dt-age, .cl-ago';
const agesIn = (kids) => kids.flatMap((k) => (k && k.nodeType === 1 ? [...(k.matches(AGES) ? [k] : []), ...k.querySelectorAll(AGES)] : []));
/** The ages of the `fresh` nodes said in the kept ones, one for one (the same print has the same ages in the same order). */
function agesInPlace(keptRoots, fresh) {
  const now = keptRoots.flatMap((k) => [...(k.matches && k.matches(AGES) ? [k] : []), ...k.querySelectorAll(AGES)]);
  agesIn(fresh).forEach((f, i) => {
    const age = now[i];
    if (!age) return;
    if (age.textContent !== f.textContent) age.textContent = f.textContent;
    const t = f.getAttribute('title');
    if (t) age.setAttribute('title', t); else age.removeAttribute('title');
  });
}
/**
 * What a part of the details shows, as text to compare: its markup with the ages left out, so a
 * minute passing is not a change. Pure over the nodes given; they are left as they were.
 */
export function partPrint(kids) {
  const ages = agesIn(kids);
  const kept = ages.map((a) => [a.textContent, a.getAttribute('title')]);
  ages.forEach((a) => { a.textContent = ''; a.removeAttribute('title'); });
  const print = kids.map((k) => (k && k.nodeType === 1 ? k.outerHTML : String((k && k.textContent) || ''))).join('\u0000');
  ages.forEach((a, i) => { a.textContent = kept[i][0]; if (kept[i][1] !== null) a.setAttribute('title', kept[i][1]); });
  return print;
}
const FOCUSABLE = 'a[href], button, input, select, textarea, [tabindex]:not([tabindex="-1"])';
const focusKey = (el) => `${el.tagName}|${el.className}|${el.getAttribute('aria-label') || ''}|${el.textContent.trim().slice(0, 60)}`;
/** Where the keyboard is inside `box`, as something to find again in a rebuilt one; null when not in it. */
export function focusMark(box) {
  const a = document.activeElement;
  if (!box || !a || a === box || !box.contains(a)) return null;
  return { at: [...box.querySelectorAll(FOCUSABLE)].indexOf(a), key: focusKey(a) };
}
/** The keyboard back on the same control in a rebuilt `box`: the one that looks the same nearest its old place, else the one there. */
export function refocus(box, mark, fallback = null) {
  if (!mark || !box) return;
  const all = [...box.querySelectorAll(FOCUSABLE)];
  const same = all.filter((el) => focusKey(el) === mark.key);
  const near = (el) => Math.abs(all.indexOf(el) - mark.at);
  const to = same.length ? same.reduce((b, el) => (near(el) < near(b) ? el : b)) : all[mark.at] || fallback;
  if (to) to.focus({ preventScroll: true });
}

/**
 * The details' content, again only when what they show changed: the signature says when to look
 * (it moves every minute, with each read, each live reading and the repository sizes), the print
 * says whether anything did. One print per part (the head, each box strip, the cards, each
 * section): a change rebuilds only the parts it touched, so the head — its Edit, and the keyboard
 * on it — stays put when Query pressure goes from "Measuring…" to a figure. Only the ages moved:
 * they are said in place and nothing is rebuilt. Rebuilt: the keyboard goes back to the same control.
 */
function fillDetail(r, o) {
  const { c } = r;
  const L = live.get(c.id);
  const sig = [r.sig || rowSig(r), L ? L.at : 0, objId(prefs && prefs.details), (sizeStores.get(c.id) || {}).rev || 0, mayEdit(), isDown(r)].join('|');
  if (sig === o.sig && o.body.firstChild) return;
  o.sig = sig;
  o.body.setAttribute('aria-label', `Details of ${c.name}`);
  const kids = detailContent(r).filter(Boolean);
  const prints = kids.map((k) => partPrint([k]));
  const print = prints.join('\u0001');
  if (print === o.print && o.body.firstChild) { agesInPlace([o.body], kids); return; }
  const parts = [...o.body.childNodes];
  const sameShape = o.prints && parts.length === kids.length && o.prints.length === kids.length;
  o.print = print;
  const mark = focusMark(o.body);
  if (sameShape) {
    kids.forEach((k, i) => { if (prints[i] !== o.prints[i]) parts[i].replaceWith(k); else agesInPlace([parts[i]], [k]); });
    const a = document.activeElement;
    if (mark && !(a && a.isConnected && o.body.contains(a))) refocus(o.body, mark);
  } else {
    mount(o.body, ...kids);
    refocus(o.body, mark);
  }
  o.prints = prints;
}

/**
 * Edit: a Zabbix cluster (hosted) is edited here, all but its address; one from Zabbix otherwise
 * is managed there; one not in the config file cannot be; and a role that may not change clusters
 * sees none.
 */
function editButton(c) {
  if (!mayEdit()) return null;
  const btn = (label, attrs) => h('button.btn.sm.cl-dt-edit', { type: 'button', ...attrs }, h('span', { 'aria-hidden': 'true' }, ICON.edit), ` ${label}`);
  // The cluster as it is when pressed, not as it was when the head was built: the head is kept while
  // it reads the same (fillDetail), so after a save it would open the dialog on the values before it.
  const run = (fn) => async () => { await fn(latest(c)); };
  if (c.source === 'zabbix' && credentialsKeptOnServer()) {
    return btn('Edit', { title: `Edit the cluster settings · from Zabbix, host ${(c.zabbix && c.zabbix.host) || ''}; the address stays Zabbix's`,
      onclick: run(async (now) => { if (await editZabbixCluster(now)) draw(); }) });
  }
  if (c.source === 'zabbix') return btn('Managed in Zabbix', { disabled: true, title: `Managed in Zabbix — host ${(c.zabbix && c.zabbix.host) || ''}` });
  if (!rawClusterOf(c)) return btn('Edit', { disabled: true, title: 'Not in the config file' });
  return btn('Edit', { title: 'Edit the cluster settings', onclick: run((now) => openEditor(now)) });
}

/** The listed cluster with `c`'s id now (a config read or a save replaces the object), else `c`. */
const latest = (c) => clusters().find((x) => x.id === c.id) || c;

/** The head's actions: Edit, and the cluster's pages with it already chosen — each only where the role may go. */
function detailActions(c) {
  return [editButton(c),
    pageLink(pageLabel('shards'), 'shards', null, c, { title: `${c.name} on one screen: nodes, shards, indices, tasks` }),
    pageLink(pageLabel('snapshots'), 'snapshots', { view: 'summary' }, c, { title: `${c.name}'s repositories and snapshots` }),
    pageLink('Live logs', 'log-delay', { view: 'live', cluster: c.id }, c, { title: `Log Delay › Live logs for ${c.name}` })];
}

function detailContent(r) {
  const { c, d } = r;
  const shown = new Set(detailShown(prefs, 'tiles').map((x) => x.id));
  const sections = new Set(detailShown(prefs, 'sections').map((x) => x.id));
  const read = datasetFreshness(c.id, 'health').ts;
  // One line: the actions (0.3.112: they were the name's menu; 0.3.114: the head of the expanded row), then the age.
  const head = h('div.cl-dt-h',
    h('span.cl-dt-acts', ...detailActions(c)),
    h('span.cl-dt-sp'),
    h('span.muted.cl-dt-age', { title: read ? dt(read) : null }, read ? `read ${ago(read)}` : 'not read yet'));
  // Not answering: nothing below the head is known; what is wrong, Retry and Diagnose are on Alerts.
  if (isDown(r)) {
    return [head, h('div.cl-dt-down', { role: 'note' }, h('i.cl-dot', { 'aria-hidden': 'true' }),
      h('span', `${c.name} is not answering, so its nodes, disk and repositories are not known. Reasons, Retry and Diagnose are on `),
      canOpenPage('alerts') ? h('a.cl-lnk', { href: '#/alerts', onclick: (e) => { e.preventDefault(); openClusterAlerts(c.id); } }, 'Alerts ›') : h('span', 'Alerts'))];
  }

  const L = shown.has('tasks') || shown.has('rate') ? ensureLive(c) : null;
  const boxes = [];
  if (shown.has('health')) boxes.push(healthBox(r));
  if (shown.has('url')) boxes.push(endpointBox(c, d));
  if (shown.has('jump')) {
    boxes.push(box('jump', 'Jump host', c.via ? h('span.mono', { title: jumpTitle(c) }, c.via)
      : h('span.muted', { title: 'Reached directly, no SSH tunnel' }, 'None (direct)')));
  }
  if (shown.has('bucket')) boxes.push(bucketBox(c));

  const cards = [];
  if (shown.has('shards')) cards.push(shardsCard(d));
  if (shown.has('disk')) cards.push(diskCard(d));
  if (shown.has('tasks') || shown.has('rate')) cards.push(pressureCard(c, L, shown));
  if (shown.has('ilm')) cards.push(ilmCardOf(r));
  if (shown.has('slm')) cards.push(backupsCard(r));

  return [head,
    boxes.length ? h('div.cl-strip', ...boxes) : null,
    cards.length ? h('div.cl-cards', ...cards) : null,
    sections.has('repo') ? repoSection(c, d) : null,
    sections.has('nodes') ? nodesSection(c, d) : null].filter(Boolean);
}

/* ------------------------------- the Columns panel ------------------------------- */

/** The column whose name is being edited in the panel, if any. */
let renaming = null;
/** The column being dragged. */
let dragging = null;

function openColumns(btn) {
  renaming = null;
  popover(btn, (ctx) => columnsPanel(ctx), {
    title: 'Show / hide', sub: 'applies to every cluster row \u00b7 saved for you', cls: 'cl-cols',
    onClose: () => {
      renaming = null; dragging = null;
      // Escape from inside the panel leaves the keyboard on its button, not on the page.
      if (!document.activeElement || document.activeElement === document.body) btn.focus({ preventScroll: true });
    },
  });
}

function columnsPanel(ctx) {
  const cols = resolveColumns(prefs);
  const movable = cols.filter((c) => !c.fixed);
  const apply = (next, focusId) => {
    savePrefs(next);
    draw();
    ctx.rebuild();
    const f = focusId && document.getElementById(focusId);
    if (f && !f.disabled) f.focus();
  };

  const rowFor = (col) => {
    const at = movable.findIndex((m) => m.id === col.id);
    const label = renaming === col.id
      ? h(`input#cl-colname-${col.id}.cl-col-input`, {
          type: 'text', value: col.renamed ? col.name : '', placeholder: col.label, maxLength: MAX_NAME,
          'aria-label': `New name for ${col.label} (empty for the default)`, 'data-own-escape': '',
          onkeydown: (e) => {
            if (e.key === 'Enter') { e.preventDefault(); e.currentTarget.dataset.done = '1'; renaming = null; apply(renameColumn(prefs, col.id, e.currentTarget.value), `cl-colnm-${col.id}`); }
            if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); e.currentTarget.dataset.done = '1'; renaming = null; ctx.rebuild(); const b = document.getElementById(`cl-colnm-${col.id}`); if (b) b.focus(); }
          },
          onblur: (e) => { if (e.currentTarget.dataset.done) return; renaming = null; apply(renameColumn(prefs, col.id, e.currentTarget.value)); },
        })
      : h(`button#cl-colnm-${col.id}.cl-col-name`, {
          type: 'button', title: 'Click to rename', 'aria-label': `Rename ${col.name}`,
          onclick: () => {
            renaming = col.id; ctx.rebuild();
            const i = document.getElementById(`cl-colname-${col.id}`);
            if (i) { i.focus(); i.select(); }
          },
        }, col.name);
    const note = col.fixed ? 'always shown' : col.renamed ? `was ${col.label}` : col.visible ? '' : 'hidden';
    const li = h(`li.cl-col${col.visible ? '' : '.off'}`, { 'data-col': col.id, draggable: col.fixed ? null : 'true' },
      h('span.cl-grip', { 'aria-hidden': 'true' }, col.fixed ? '' : '⠿'),
      h(`input#cl-colvis-${col.id}`, {
        type: 'checkbox', checked: col.visible, disabled: col.fixed,
        'aria-label': col.fixed ? `${col.name} is always shown` : `Show ${col.name}`,
        onchange: (e) => apply(setColumnShown(prefs, col.id, e.currentTarget.checked), `cl-colvis-${col.id}`),
      }),
      label,
      h('span.cl-col-note', note),
      col.fixed ? h('span.cl-col-mv') : h('span.cl-col-mv',
        h(`button#cl-colup-${col.id}.btn.sm.ghost`, { type: 'button', disabled: at <= 0, 'aria-label': `Move ${col.name} up`, title: 'Move up',
          onclick: () => apply(moveColumnBy(prefs, col.id, -1), at - 1 <= 0 ? `cl-coldn-${col.id}` : `cl-colup-${col.id}`) }, '↑'),
        h(`button#cl-coldn-${col.id}.btn.sm.ghost`, { type: 'button', disabled: at >= movable.length - 1, 'aria-label': `Move ${col.name} down`, title: 'Move down',
          onclick: () => apply(moveColumnBy(prefs, col.id, 1), at + 1 >= movable.length - 1 ? `cl-colup-${col.id}` : `cl-coldn-${col.id}`) }, '↓')));
    if (!col.fixed) {
      li.addEventListener('dragstart', (e) => {
        if (renaming) { e.preventDefault(); return; }
        dragging = col.id;
        try { e.dataTransfer.setData('text/plain', col.id); e.dataTransfer.effectAllowed = 'move'; } catch (_) { /* jsdom */ }
        li.classList.add('dragging');
      });
      li.addEventListener('dragend', () => { dragging = null; li.classList.remove('dragging'); });
    }
    // Every row, the fixed one included, is somewhere to drop: on its top half "before
    // this", on its bottom half "after this".
    li.addEventListener('dragover', (e) => {
      if (!dragging) return;
      e.preventDefault();
      const r = li.getBoundingClientRect();
      const after = col.fixed || e.clientY > r.top + r.height / 2;
      li.classList.toggle('drop-before', !after);
      li.classList.toggle('drop-after', after);
    });
    li.addEventListener('dragleave', () => li.classList.remove('drop-before', 'drop-after'));
    li.addEventListener('drop', (e) => {
      if (!dragging) return;
      e.preventDefault();
      const after = li.classList.contains('drop-after');
      li.classList.remove('drop-before', 'drop-after');
      const ids = movable.map((m) => m.id).filter((id) => id !== dragging);
      const target = col.fixed ? 0 : ids.indexOf(col.id) + (after ? 1 : 0);
      const moved = dragging;
      dragging = null;
      apply(moveColumn(prefs, moved, Math.max(0, target)));
    });
    return li;
  };

  // The three other groups are plain show/hide: what an open row carries across the top,
  // which sections it has, and the columns of each section's table.
  const group = (g, title) => h('fieldset.cl-cols-group',
    h('legend', title),
    ...detailItems(prefs, g).map((it) => h(`label.cl-col-ck${it.fixed ? '.fixed' : ''}`,
      h(`input#cl-dvis-${g}-${it.id}`, { type: 'checkbox', checked: it.visible, disabled: it.fixed,
        'aria-label': it.fixed ? `${it.label} is always shown` : `Show ${it.label}`,
        onchange: (e) => apply(setDetailShown(prefs, g, it.id, e.currentTarget.checked), `cl-dvis-${g}-${it.id}`) }),
      it.label, it.fixed ? h('span.cl-col-note', 'always') : null)));
  const sections = detailItems(prefs, 'sections');
  return h('div.cl-cols-panel',
    h('div.cl-cols-grid',
      h('fieldset.cl-cols-group', h('legend', 'Cluster table'),
        h('ul.cl-cols-list', { 'aria-label': 'Columns, in order' }, ...cols.map(rowFor)),
        h('div.muted.cl-cols-hint', 'drag to reorder \u00b7 click a name to rename')),
      h('fieldset.cl-cols-group', h('legend', 'Cluster details'),
        ...detailItems(prefs, 'tiles').map((it) => h('label.cl-col-ck',
          h(`input#cl-dvis-tiles-${it.id}`, { type: 'checkbox', checked: it.visible, 'aria-label': `Show ${it.label}`,
            onchange: (e) => apply(setDetailShown(prefs, 'tiles', it.id, e.currentTarget.checked), `cl-dvis-tiles-${it.id}`) }), it.label)),
        h('div.cl-cols-rule'),
        ...sections.map((it) => h('label.cl-col-ck.strong',
          h(`input#cl-dvis-sections-${it.id}`, { type: 'checkbox', checked: it.visible, 'aria-label': `Show the ${it.label}`,
            onchange: (e) => apply(setDetailShown(prefs, 'sections', it.id, e.currentTarget.checked), `cl-dvis-sections-${it.id}`) }), it.label))),
      group('repo', 'Repository / Snapshot'),
      group('nodes', 'Nodes')),
    h('div.cl-cols-foot',
      h('span.muted', { style: { fontSize: '11.5px' } }, 'Changes apply to every cluster row.'),
      h('span.cl-sp'),
      h('button#cl-cols-reset.btn.sm', { type: 'button', onclick: () => apply(resetColumns(prefs), 'cl-cols-reset') }, 'Reset to default'),
      h('span.muted', { style: { fontSize: '11.5px' } }, prefsSaved ? 'saved for you' : 'not saved \u2014 this browser keeps no storage')));
}

/* ---------------------------------- details ---------------------------------- */

/**
 * The live readings an open row makes for itself: how many tasks the cluster is running (the
 * slow ones) and a `_nodes/stats` reading for core/node-rates.js — the one definition of the search
 * time and rates, the one Nodes & shards reads. Not part of the refresh: only once the row has
 * been opened, the tasks again every 30 s while it stays open. A rate reading is asked only
 * once the core would read the cluster again (its minimum gap after the reading held, 60 s unless
 * changed; node-rates.js nextReadingAt): asked inside the gap, the core hands the last reading back,
 * and taken as new it made the rates swing between 0 and two or three times the true figure
 * (0.3.109). `L.at` is when the row last asked; the readings carry when the cluster gave them.
 * A closed row, one filtered out of the list and a left page stop them.
 */
const live = new Map();
const LIVE_EVERY = 30000, LIVE_SECOND = 10000;
function ensureLive(c) {
  let L = live.get(c.id);
  if (!L) { L = { tasks: null, tasksError: null, rateError: null, at: 0, due: 0, busy: false, timer: null }; live.set(c.id, L); }
  const cl = client(c.id);
  if (!cl || L.busy || Date.now() < L.due) return L;
  L.busy = true;
  const refill = () => { if (host && host.isConnected && openShown.has(c.id)) draw(); };
  const rate = typeof cl.nodesRates !== 'function' ? Promise.reject(new Error('no rate reading'))
    : Date.now() >= nextReadingAt(c.id) ? takeReading(c.id, cl) : Promise.resolve(null);
  Promise.allSettled([cl.taskCounts(), rate]).then(([t, s]) => {
    L.busy = false; L.at = Date.now();
    if (t.status === 'fulfilled') { L.tasks = taskSummary(t.value); L.tasksError = null; }
    else L.tasksError = privilegeHint(t.reason && t.reason.res && t.reason.res.status, 'list') || (t.reason && t.reason.message) || 'not readable';
    if (s.status === 'fulfilled') { if (s.value) L.rateError = null; }
    else L.rateError = (s.reason && s.reason.message) || 'not readable';
    // The tasks every LIVE_EVERY; the next rate reading when the gap is over, if that is sooner —
    // never sooner than LIVE_SECOND. A rate read that failed waits the full LIVE_EVERY: a held
    // reading would otherwise make the gap look over and ask again every LIVE_SECOND.
    L.due = s.status === 'rejected' ? L.at + LIVE_EVERY
      : Math.min(L.at + LIVE_EVERY, Math.max(L.at + LIVE_SECOND, nextReadingAt(c.id)));
    if (L.timer) clearTimeout(L.timer);
    L.timer = setTimeout(() => { L.timer = null; refill(); }, L.due - L.at);
    refill();
  });
  return L;
}
/** A row that closed (or left the list) stops reading; the next open starts afresh after LIVE_EVERY. */
function stopLiveForClosed() {
  for (const [id, L] of live) if (!openShown.has(id) && L.timer) { clearTimeout(L.timer); L.timer = null; }
}

/**
 * Each cluster's repository size as the core worked it out (REPO_SIZE_GET, the figure only): read
 * once when a row opens; an open row never measures on its own (Measure is a person's, on Snapshots).
 */
const sizeStores = new Map();
function sizeStoreFor(c) {
  let e = sizeStores.get(c.id);
  if (!e) {
    e = { loading: true, store: null, why: '', rev: 0 };
    sizeStores.set(c.id, e);
    getRepoSizes(c.id, { sizeOnly: true }).then((g) => {
      if (sizeStores.get(c.id) !== e) return;
      Object.assign(e, { loading: false, store: g.ok ? g.store : null, why: g.ok ? '' : g.why, rev: 1 });
      if (host && host.isConnected) draw();
    });
  }
  return e;
}

/** Where a jump-host cluster's tunnel goes: the host as the config file names it. */
function jumpTitle(c) {
  const raw = state.config && state.config.raw;
  const jh = raw && raw.jump_hosts;
  const j = !jh ? null : Array.isArray(jh) ? jh.find((x) => (x.id || x.name) === c.via) : jh[c.via];
  if (!j) return `SSH tunnel via ${c.via}`;
  return `SSH ${j.host || '?'}:${j.port || 22}${j.user ? ` · user ${j.user}` : ''} → ${c.url}`;
}

/** http or https, parsed — never a scheme that would run something when followed. */
function isWebUrl(u) {
  try { const p = new URL(String(u)).protocol; return p === 'http:' || p === 'https:'; } catch (_) { return false; }
}

/* ------------------------------ the expanded row's pieces ------------------------------ */

/**
 * Whether this cluster's repositories and SLM policies have been read (the Snapshots page asks the
 * same way). Under the fleet cache an unread list is empty: that is "not read yet", never "none".
 */
const policiesRead = (id) => (!fleetMode() || datasetFreshness(id, 'policies').ts > 0) && reposRead(state.data.get(id));

/** A short clock for a run: the time today, the date otherwise; the full stamp is in the tooltip. */
function clock(ts) {
  const d = new Date(Number(ts));
  if (!isFinite(d.getTime())) return '–';
  const sameDay = d.toDateString() === new Date().toDateString();
  return sameDay ? d.toTimeString().slice(0, 5) : d.toLocaleDateString(undefined, { month: 'short', day: '2-digit' });
}

const ELASTIC_DOCS = 'https://www.elastic.co/docs';
export const DOCS = {
  repos: `${ELASTIC_DOCS}/deploy-manage/tools/snapshot-and-restore/manage-snapshot-repositories`,
  cpu: `${ELASTIC_DOCS}/troubleshoot/elasticsearch/high-cpu-usage`,
  heap: `${ELASTIC_DOCS}/troubleshoot/elasticsearch/high-jvm-memory-pressure`,
  watermark: `${ELASTIC_DOCS}/troubleshoot/elasticsearch/fix-watermark-errors`,
};

/** An elastic.co link: new tab, never hands the page to the target. */
const docLink = (href, text, title) => h('a.cl-doc', { href, target: '_blank', rel: 'noopener noreferrer', title: title || null }, `${text} ↗`);

/** A link to an ElasticPro page: same tab, the cluster already chosen (core/intent.js navigateTo). */
function pageLink(text, page, payload, c, opts = {}) {
  if (!canOpenPage(page)) return null;
  return h('a.cl-lnk', { href: `#/${page}`, title: opts.title || null,
    onclick: (e) => { e.preventDefault(); if (opts.focus) setFocus(page, opts.focus); navigateTo(page, payload || null, { cluster: c.id }); } }, `${text} ›`);
}

/** One box of the strip: its label and its value side by side, on one line. */
const box = (id, label, ...body) => h('div.cl-box', { 'data-tile': id }, h('span.cl-box-k', label), h('span.cl-box-v', ...body));

/* -- Cluster health: the pill, and the list of what is not green, on hover only -- */

/**
 * The list behind the health button is asked for when it is opened, never on the poll:
 * `_cat/indices?health=…`, then the shards of those indices and one allocation explanation.
 * Kept per cluster and health, a minute at a time, so moving the pointer over and off again
 * does not ask again.
 */
const problems = new Map();
/** The popover of each cluster:health currently built, so a late answer paints the one on the page. */
const livePops = new Map();
const PROBLEM_TTL = 60000, PROBLEM_MAX = 25;
function loadProblems(c, health, repaint) {
  const key = `${c.id}:${health}`;
  let P = problems.get(key);
  if (P && (P.busy || Date.now() - P.at < PROBLEM_TTL)) return P;
  P = { rows: null, unassigned: null, explained: null, error: null, shardsError: null, busy: true, at: 0 };
  problems.set(key, P);
  const cl = client(c.id);
  (async () => {
    try {
      const pi = problemIndices(health, await cl.indicesOfHealth(health));
      P.rows = pi ? pi.rows : [];
      repaint();
      const names = P.rows.slice(0, PROBLEM_MAX).map((x) => x.index);
      if (names.length) {
        const [sh, ex] = await Promise.allSettled([cl.shardStates(), cl.allocationExplain()]);
        if (sh.status === 'fulfilled') P.unassigned = unassignedByIndex(sh.value, names);
        else P.shardsError = (sh.reason && sh.reason.message) || 'not readable';
        // No unassigned shard to explain is a 400, not a fault: the reason column falls back to the code.
        if (ex.status === 'fulfilled') P.explained = explainLine(ex.value);
      }
    } catch (e) {
      P.error = (e && e.message) || 'not readable';
    }
    P.busy = false; P.at = Date.now();
    repaint();
  })();
  return P;
}

function paintProblems(pop, c, health) {
  const P = problems.get(`${c.id}:${health}`);
  const Word = health[0].toUpperCase() + health.slice(1);
  const pill = h(`span.pill.${health}`, Word);
  const body = [];
  if (!P || (P.rows === null && !P.error)) body.push(h('div.cl-hp-note', 'Loading the indices…'));
  else if (P.error && P.rows === null) body.push(h('div.cl-hp-note', `Could not read the indices: ${P.error}`));
  else if (!P.rows.length) body.push(h('div.cl-hp-note', `No ${health} index listed — the cluster may have changed since the last refresh.`));
  else {
    // As many as the window holds under the button (placeProblems), never more than were read.
    const shown = P.rows.slice(0, Math.min(PROBLEM_MAX, Number(pop.dataset.rows) || PROBLEM_MAX));
    const trs = shown.map((x) => {
      const u = P.unassigned ? P.unassigned.get(x.index) : null;
      const why = P.unassigned || P.shardsError ? reasonFor(x.index, P.unassigned, P.explained) : null;
      return h('tr',
        h('td.mono', x.index), h('td', pill.cloneNode(true)),
        h('td.num.mono', isFinite(x.pri) ? String(x.pri) : '–'), h('td.num.mono', isFinite(x.rep) ? String(x.rep) : '–'),
        h('td', P.unassigned ? (unassignedText(u) || h('span.muted', 'none')) : h('span.muted', { title: P.shardsError || 'Loading…' }, P.shardsError ? 'not readable' : '…')),
        h('td.cl-hp-why', why ? h('span', { title: `From ${why.source}${why.source === 'unassigned.reason' ? ' (allocation explain names one shard at a time)' : ''}` }, why.text)
          : P.unassigned || P.shardsError ? h('span.muted', { title: 'Elasticsearch gave no reason for this index' }, 'not reported') : h('span.muted', '…')));
    });
    body.push(h('table.cl-hp-tbl', h('thead', h('tr', h('th', 'Index'), h('th', 'Health'), h('th.num', 'Primaries'), h('th.num', 'Replicas'), h('th', 'Unassigned'), h('th', 'Reason'))),
      h('tbody', trs)));
    if (P.rows.length > shown.length) {
      body.push(h('div.cl-hp-note', `+${P.rows.length - shown.length} more — `,
        pageLink(`open Indices, health: ${health}`, 'indices', null, c, { focus: { health } }) || 'open Indices for the rest'));
    }
  }
  pop.replaceChildren(
    h('div.cl-hp-head', h('b', `${Word} indices`),
      h('span.muted', P && P.rows ? `${P.rows.length} · ${health === 'red' ? 'a primary shard is unassigned' : 'every primary assigned, some replicas not'}` : ''),
      pageLink(`Open in Indices, health: ${health}`, 'indices', null, c, { focus: { health } })),
    ...body);
}

/**
 * The list of indices that are not green, over the expanded row (0.3.112): fixed to the window under
 * its button, so the table's scroll box never cuts it, and as many rows as fit between the button
 * and the window's foot (at least three; "+N more — open Indices" says the rest). Placed when it
 * opens, and again while it is open and the page scrolls (wireProblemPops).
 */
export const PROBLEM_ROW_H = 29;
/** The pop's head (28), the table's head (26), the "+N more" line (34) and its border. */
const PROBLEM_CHROME = 28 + 26 + 34 + 4;
export function problemRows(space, rowH = PROBLEM_ROW_H) {
  return Math.max(3, Math.floor((space - PROBLEM_CHROME) / rowH));
}
/**
 * Where the list goes (pure): under its button, or over it when the room under it cannot hold the
 * head and three rows and there is more room above. `rect` is the button's; → { side, top | bottom,
 * maxHeight, rows }. When neither side holds three rows the list scrolls inside itself (app.css).
 */
export function problemPlacement(rect, vh) {
  const below = Math.max(0, vh - rect.bottom - 10), above = Math.max(0, rect.top - 10);
  const least = PROBLEM_CHROME + 3 * PROBLEM_ROW_H;
  if (below < least && above > below) return { side: 'above', bottom: Math.round(vh - rect.top + 2), maxHeight: Math.round(above), rows: problemRows(above) };
  return { side: 'below', top: Math.round(rect.bottom + 2), maxHeight: Math.round(below), rows: problemRows(below) };
}
function placeProblems(btn, pop) {
  const r = btn.getBoundingClientRect();
  const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
  const vh = window.innerHeight || document.documentElement.clientHeight || 800;
  const w = Math.min(780, Math.round(vw * 0.8), vw - 16);
  const p = problemPlacement(r, vh);
  pop.style.left = `${Math.round(Math.max(8, Math.min(r.left, vw - w - 8)))}px`;
  pop.style.top = p.side === 'below' ? `${p.top}px` : 'auto';
  pop.style.bottom = p.side === 'above' ? `${p.bottom}px` : 'auto';
  pop.style.width = `${w}px`;
  pop.style.maxHeight = `${p.maxHeight}px`;
  pop.dataset.side = p.side;
  pop.dataset.rows = String(p.rows);
}

/** The page or the list scrolled, or the window changed size: an open not-green list follows its button. */
function followProblemPops(e) {
  const t = e && e.target;
  for (const w of document.querySelectorAll('.cl-detail .cl-hp')) {
    if (t && t.nodeType === 1 && w.contains(t)) continue;   // a scroll inside the list itself is its own
    const pop = w.querySelector('.cl-hp-pop'), btn = w.querySelector('.cl-hp-btn');
    if (pop && btn && w.matches(':hover, :focus-within')) placeProblems(btn, pop);
  }
}
let popsWired = false;
function wireProblemPops() {
  if (popsWired) return;
  popsWired = true;
  window.addEventListener('scroll', followProblemPops, { capture: true, passive: true });
  window.addEventListener('resize', followProblemPops, { passive: true });
}
function unwireProblemPops() {
  if (!popsWired) return;
  popsWired = false;
  window.removeEventListener('scroll', followProblemPops, { capture: true, passive: true });
  window.removeEventListener('resize', followProblemPops, { passive: true });
}

function healthBox(r) {
  const { c, d } = r;
  const st = healthState(d);
  const word = st === 'loading' ? 'loading' : st[0].toUpperCase() + st.slice(1);
  const pill = h(`span.pill.${HEALTH_PILL[st]}.cl-health-pill`, h('i.dot'), word);
  if (st !== 'yellow' && st !== 'red') {
    return box('health', 'Cluster health', pill, st === 'green' ? h('span.muted', 'All indices green') : null);
  }
  const pop = h('div.cl-hp-pop', { role: 'tooltip' });
  const known = problems.get(`${c.id}:${st}`);
  const label = known && known.rows ? problemButtonText(st, known.rows.length) : `${st[0].toUpperCase()}${st.slice(1)} indices`;
  const btn = h(`button.cl-hp-btn.${st}`, { type: 'button', 'aria-label': `${label}: list them`, 'aria-haspopup': 'true' }, label);
  // The page redraws on every push, so the list may land after the node that asked was replaced:
  // repaint whichever popover for this cluster and health is on the page now.
  const key = `${c.id}:${st}`;
  livePops.set(key, { pop, btn });
  const repaint = () => {
    // The newest one built, or — when the expanded row kept the part it sits in and dropped the
    // newer copy (fillDetail rebuilds only the parts that changed) — the one on the page.
    let L = livePops.get(key);
    if (!L || !L.pop.isConnected) {
      const w = [...document.querySelectorAll('.cl-hp')].find((x) => x.dataset.hp === key);
      L = w ? { pop: w.querySelector('.cl-hp-pop'), btn: w.querySelector('.cl-hp-btn') } : null;
    }
    if (!L || !L.pop || !L.pop.isConnected) return;
    paintProblems(L.pop, c, st);
    const P = problems.get(key);
    if (P && P.rows && L.btn) L.btn.textContent = problemButtonText(st, P.rows.length);
  };
  const open = () => { placeProblems(btn, pop); loadProblems(c, st, repaint); paintProblems(pop, c, st); };
  if (known) paintProblems(pop, c, st);
  // Hover and keyboard focus only: nothing is asked until the pointer or the keyboard gets here.
  const wrap = h('span.cl-hp', { dataset: { hp: key }, onmouseenter: open, onfocusin: open }, btn, pop);
  return box('health', 'Cluster health', pill, wrap);
}

/* -- Endpoint, Jump host, Log bucket -- */

function endpointBox(c, d) {
  // A link only for a web scheme: the address is operator-written config, and a cluster that
  // reached the list through Zabbix is still text somebody typed somewhere.
  const uuid = `Cluster UUID: ${(d.info && d.info.cluster_uuid) || 'unknown'}`;
  return box('url', 'Endpoint',
    isWebUrl(c.url) ? h('a.mono.cl-url-a', { href: c.url, target: '_blank', rel: 'noopener', title: uuid }, c.url) : h('span.mono', { title: uuid }, c.url),
    h('button.btn.sm.ghost.cl-copy', { type: 'button', 'aria-label': 'Copy endpoint', title: 'Copy the address',
      onclick: async () => {
        try { await navigator.clipboard.writeText(c.url); toast('URL copied', 'ok', 1800, { key: 'cl-copy' }); }
        catch (_) { toast('The browser would not copy — select the URL and copy it', 'warn', 3000, { key: 'cl-copy' }); }
      } }, 'Copy'));
}

function bucketBox(c) {
  const k = clusterKind(c);
  const zabbixKind = c.source === 'zabbix' && mayEdit() && roleMayWrite() && credentialsKeptOnServer();
  const edit = !k.ulm.bucket && (mayEditCluster(c) || zabbixKind)
    ? h('button.cl-lnk.cl-lnkbtn', { type: 'button', title: 'Set the bucket on the cluster (admins)',
        onclick: async () => { const now = latest(c); if (zabbixKind ? await editClusterKind(now) : await openEditor(now)) draw(); } }, 'Set in Config ›')
    : null;
  return box('bucket', 'Log bucket (S3)',
    k.ulm.bucket ? h('span.mono', { title: `${k.ulm.bucket}: enriched and raw logs share this bucket.` }, k.ulm.bucket)
      : h('span.muted', { title: 'Set it on the cluster: edit cluster → ULM S3 bucket' }, 'not set'),
    k.ulm.enabled ? h('span.pill.green.cl-ulm', 'ULM on') : null, edit);
}

/* -- the four cards -- */

// The states' colours (app.css --state-*); moving is information, blue.
const SEG_COLOR = { assigned: 'var(--chart-good)', moving: 'var(--chart-info)', unassigned: 'var(--chart-bad)', idx: 'var(--chart-info)', other: 'var(--series-2)', free: 'var(--surface-3)', ok: 'var(--chart-good)', err: 'var(--chart-bad)', none: 'var(--surface-3)' };

/** A 64 px donut: the share of each part, an empty ring when there is nothing to share. */
function donut(parts, label) {
  const R = 15.915;
  return svg('svg', { class: 'cl-donut', width: 64, height: 64, viewBox: '0 0 42 42', role: 'img', 'aria-label': label },
    svg('circle', { cx: 21, cy: 21, r: R, fill: 'none', stroke: 'var(--surface-3)', 'stroke-width': 6 }),
    ...donutSegments(parts).map((s) => svg('circle', { cx: 21, cy: 21, r: R, fill: 'none', stroke: SEG_COLOR[s.key], 'stroke-width': 6,
      'stroke-dasharray': s.dash, 'stroke-dashoffset': s.offset.toFixed(2) })));
}

/** Ring on the left; the headline figure and the legend beside it (never inside the ring). */
function donutBody(parts, figure, word, label) {
  return h('div.cl-dwrap', donut(parts, label),
    h('div.cl-dleg', h('div.cl-dhead', h('b', figure), h('span.muted', word)),
      ...parts.map((p) => h(`div.cl-dl${p.n === 0 && p.key !== 'assigned' && p.key !== 'ok' ? '.zero' : ''}`,
        h('i.cl-dot', { style: { background: SEG_COLOR[p.key] } }), h('span.cl-dn', p.label), h('span.mono.cl-dc', num(p.n))))));
}

const cardHead = (title, pill) => h('div.cl-card-h', title, pill ? h(`span.pill.${pill.tone === 'yellow' ? 'yellow' : pill.tone}.cl-card-pill`, { title: pill.title || null }, pill.text) : null);
const card4 = (id, cls, ...kids) => h(`div.cl-card${cls ? `.${cls}` : ''}`, { 'data-tile': id }, ...kids);

function shardsCard(d) {
  const s = shardCard(d.health);
  if (!s) return card4('shards', '', cardHead('Shard allocation', { tone: 'grey', text: 'Unknown' }), h('div.cl-card-note', 'Cluster health has not been read.'));
  const n = (k) => (s.parts.find((p) => p.key === k) || { n: 0 }).n;
  if (s.total === null) {
    return card4('shards', '', cardHead('Shard allocation', s.pill),
      h('div.cl-card-note', { title: s.noTotal }, `${num(n('unassigned'))} unassigned, ${num(n('moving'))} moving; assigned and the total not known.`));
  }
  return card4('shards', '', cardHead('Shard allocation', s.pill),
    donutBody(s.parts, s.figure === null ? '–' : s.figure, 'assigned',
      `${num(n('assigned'))} assigned, ${num(n('moving'))} moving, ${num(n('unassigned'))} unassigned of ${num(s.total)} shards`));
}

/**
 * The ILM card. Not known (grey, the permission sentence in its tooltip) and No policy (red,
 * Elasticsearch confirmed it) are told apart by ONE definition, lifecycle-errors.js
 * ilmPolicyState, which the summary's ILM cell reads too. Exported for tools/unit.
 */
export function ilmCardOf(r) {
  const { c, d } = r;
  const v = ilmCard(d, logPattern(r));
  if (!v.known) {
    return card4('ilm', '', cardHead('ILM', v.pill),
      h('div.cl-big.muted', { title: v.why }, v.headline));
  }
  const e = ilmErrorsOf(d, logPattern(r));
  const link = v.link ? pageLink('Indices without a policy', 'indices', null, c, { focus: { noPolicy: v.noPolicy }, title: v.noPolicy.slice(0, 8).join('\n') }) : null;
  if (v.state === 'none') {
    return card4('ilm', '', cardHead('ILM', v.pill),
      h('div.cl-big.bad', { title: `${v.total} open ${v.logs} ${v.total === 1 ? 'index has' : 'indices have'} no ILM policy` }, 'No policy for ', h('span.mono', v.logs)),
      link ? h('div.cl-card-links', link) : null);
  }
  return card4('ilm', '', cardHead('ILM', v.pill),
    donutBody(v.parts, `${v.managed}/${v.total}`, 'managed', `${v.parts[0].n} managed without error, ${v.errors} in ILM error, ${v.noPolicy.length} without a policy, of ${v.total} log indices`),
    // Errors name themselves in the tooltip of the pill; no link then (owner, 2026-11-05).
    e.count ? null : link ? h('div.cl-card-links', link) : null);
}

/** The Backups (SLM) card. Exported for tools/unit. */
export function backupsCard(r) {
  const { c, d } = r;
  const view = lifecycleView('SLM', d, logPattern(r), c);
  const v = slmCard(d, view, logPattern(r), clusterKind(c).ulm);
  const title = canOpenPage('snapshots')
    ? h('a.cl-card-t', { href: '#/snapshots', title: 'Snapshots › SLM policies',
        onclick: (e) => { e.preventDefault(); setFocus('snapshots', { section: 'policies' }); navigateTo('snapshots', { view: 'summary' }, { cluster: c.id }); } }, 'Backups (SLM) ›')
    : 'Backups (SLM)';
  const head = h('div.cl-card-h', title, h(`span.pill.${v.pill.tone}.cl-card-pill`, v.pill.text));
  const noRepo = policiesRead(c.id) && noRepository(d);
  if (v.kind === 'unused') {
    const off = card4('slm', 'off', head,
      h('div.cl-big.muted', 'Not used'),
      h('div.cl-card-note', 'Logs archived by ULM', v.bucket ? [' to ', h('span.mono', v.bucket)] : null));
    off.title = 'ULM is on for this cluster, so SLM snapshots are not used';
    return off;
  }
  if (v.kind === 'ok') {
    const tone = v.status === 'Success' ? 'good' : v.status === 'Failed' ? 'bad' : 'none';
    return card4('slm', '', head,
      h('div.cl-big-row',
        h(`span.cl-big.${tone}`, v.headline),
        // clock(): the time today, the date from tomorrow — it moves with the clock at midnight.
        v.at ? h('span.muted.cl-when.cl-ago', { title: dt(v.at) }, clock(v.at)) : null),
      h('div.cl-card-note.mono', { title: v.others > 0 ? `${v.others + 1} policies take the log indices` : null },
        [v.failed.length ? v.failed.slice(0, 2).join(', ') : v.policy, v.part ? `takes ${v.takes}` : null].filter(Boolean).join(' · ')));
  }
  if (v.kind === 'none') {
    return card4('slm', '', head,
      // Only the headline (owner, 2026-11-07); a policy on any overlapping wildcard still counts (lifecycle-errors.js slmCoversPattern).
      h('div.cl-big.bad', 'No policy for ', h('span.mono', v.logs)),
      noRepo ? h('div.cl-card-links', docLink(DOCS.repos, 'Register a repository')) : null);
  }
  return card4('slm', '', head,
    h('div.cl-big.muted', v.kind === 'stopped' ? 'SLM is stopped' : '–'),
    h('div.cl-card-note', v.kind === 'unread' ? 'Its policies could not be read (needs manage_slm or read_slm).' : v.why || 'Nothing is snapshotted until SLM is started again.'));
}

/**
 * Cluster disk (board 3B): every node's data path summed (core/nodes-shards.js diskUse, the ring on
 * Nodes & shards too) — index data, other, free — and, named apart, the fullest node, read against
 * the cluster's own watermarks (the pill). Two different figures, each with its name.
 */
function diskCard(d) {
  // The ring and the fullest node: core/nodes-shards.js diskRing, the one definition Nodes & shards draws too.
  const { u, known, drawn, inUse, fullest } = diskRing(d.disk && d.disk.nodes);
  const lvl = fullest ? diskAgainstWatermarks({ percent: fullest.percent }, d.clusterSettings) : null;
  // Coloured by the disk level (common.js diskOf, the one rule: yellow / red / dark red), the watermark said in words.
  const pill = !fullest ? { tone: 'grey', text: 'Unknown' }
    : { tone: diskOf(fullest.percent).tone,
      text: `fullest node ${diskPctText(fullest.percent)}`,
      title: `${fullest.name}: ${pct(fullest.percent, 1, ' ')} in use — ${lvl.level === 'unknown' ? 'the cluster’s watermarks are not read' : `${lvl.label} watermark`}` };
  if (!known) return card4('disk', '', cardHead('Cluster disk', pill), h('div.cl-card-note', 'Disk use not reported (_cat/allocation).'));
  const parts = [
    { key: 'idx', label: 'Index data', n: u.indices === null ? 0 : u.indices, v: u.indices },
    { key: 'other', label: 'Other', n: u.notIndices === null ? 0 : u.notIndices, v: u.notIndices },
    { key: 'free', label: 'Free', n: u.free === null ? 0 : u.free, v: u.free },
  ];
  // 0.3.108: the same ring Nodes & shards draws (lib/charts.js ringGauge), the share in use in its
  // middle — not beside it.
  const ring = ringGauge(drawn ? parts.map((p) => ({ label: p.label, value: p.n, color: SEG_COLOR[p.key] })) : [],
    { total: u.total || 0, size: 64, stroke: 10, centre: pct(inUse, 0, ''),
      label: `Cluster disk: ${parts.map((p) => `${p.label} ${p.v === null ? 'not known' : bytes(p.v)}`).join(', ')}` });
  return card4('disk', '', cardHead('Cluster disk', pill),
    h('div.cl-dwrap', ring,
      h('div.cl-dleg', h('div.cl-dhead', h('b', bytes(u.used)), h('span.muted', `of ${bytes(u.total)} in use`)),
        ...parts.slice(0, 2).map((p) => h('div.cl-dl', h('i.cl-dot', { style: { background: SEG_COLOR[p.key] } }), h('span.cl-dn', p.label),
          h('span.mono.cl-dc', p.v === null ? '–' : bytes(p.v)))))));
}

/**
 * Query pressure (board 3B): the time a search took and the rates between the last two readings —
 * core/node-rates.js, the one definition Nodes & shards reads — and the slow tasks from the task
 * count. The pill is node-rates.js pressureState. Before two readings it says it is measuring.
 */
function pressureCard(c, L, shown) {
  const r = nodeRates(c.id);
  const ps = pressureState(r);
  const pill = ps.state === 'unknown' ? { tone: 'grey', text: r.measured || r.why ? 'Not measured' : 'Measuring…' }
    : ps.state === 'pressure' ? { tone: 'red', text: 'Under pressure', title: ps.why.join(' · ') } : { tone: 'green', text: 'No pressure' };
  const big = r.measured && r.searchLatencyMs !== null && r.searchLatencyMs !== undefined ? `${num(Math.round(r.searchLatencyMs))} ms` : '–';
  const bits = [];
  if (shown.has('rate')) {
    bits.push(r.measured ? `${rateFig(r.searchPerSec)} q/s · ${rateFig(r.indexPerSec)} docs/s`
      : L && L.rateError ? 'rate not readable' : r.why ? `not measured: ${r.why}` : 'measuring');
  }
  if (shown.has('tasks')) {
    bits.push(L && L.tasks ? `${num(L.tasks.slow)} slow task${L.tasks.slow === 1 ? '' : 's'}` : L && L.tasksError ? 'tasks not readable' : 'tasks: reading…');
  }
  const link = pageLink('GET _tasks', 'console', { method: 'GET', path: '/_tasks?detailed=true&group_by=parents' }, c, { title: 'REST console with the request typed in, not sent' });
  return card4('pressure', '', cardHead('Query pressure', pill),
    h('div.cl-big-row', h('span.cl-big', big), h('span.muted.cl-when', 'per search')),
    h('div.cl-card-note.cl-ago', { title: [L && L.rateError, L && L.tasksError].filter(Boolean).join(' · ') || (r.measured ? `between the last two readings, ${Math.round(r.sinceMs / 1000)} s apart` : null) }, bits.join(' · ')),
    link ? h('div.cl-card-links', link) : null);
}

/** Last snapshot status as a pill: Success, Partial, Failed, In progress. */
function statusPill(s) {
  if (!s) return h('span.muted', 'none');
  const st = String(s.status || '').toUpperCase();
  const cls = st === 'SUCCESS' ? 'green' : st === 'PARTIAL' ? 'yellow' : st === 'FAILED' ? 'red' : 'grey';
  const word = st === 'IN_PROGRESS' ? 'In progress' : st ? st[0] + st.slice(1).toLowerCase() : 'unknown';
  return h(`span.pill.${cls}`, { title: `Latest snapshot ${s.id} · ${st || 'state unknown'}` }, h('i.dot'), word);
}

/** A section header: bold title, a count or summary, and its links at the right end. */
const secHead = (title, sub, ...rest) => h('div.cl-sec-h', h('b', title), sub ? h('span.muted.cl-sec-sub', sub) : null, ...rest);

function repoSection(c, d) {
  const repos = d.repos || [];
  const snapshotsLink = pageLink('Snapshots', 'snapshots', { view: 'summary' }, c);
  // Nothing registered: one line, no table, no empty band (and not a fault: an unread list is not "none").
  if (policiesRead(c.id) && noRepository(d)) {
    return h('div.cl-sec.cl-sec-bar', { 'data-section': 'repo' },
      h('span.cl-sec-chev', { 'aria-hidden': 'true' }, '▸'), h('b', 'Snapshot repositories'), h('span.muted.cl-sec-sub', 'None registered'),
      h('span.cl-sec-links', logMapButton(c), snapshotsLink, docLink(DOCS.repos, 'Register a repository')));
  }
  if (!repos.length) return h('div.cl-sec', { 'data-section': 'repo' }, secHead('Snapshot repositories', 'not read yet', h('span.cl-sec-links', logMapButton(c))));
  const cols = detailShown(prefs, 'repo');
  const sz = sizeStoreFor(c);
  const mayRestore = roleMayWrite() && !isSnapshotMode();
  const trs = repos.map((rp) => {
    // Switched off for this cluster, or not listed yet: the figures are not known, never 0.
    const l = repoListing(d, rp);
    const snapsOff = !!(d.switchedOff && d.switchedOff.snapshots);
    const unlisted = snapsOff ? () => h('span.muted.snap-off', { title: `${offText('snapshots')}.` }, 'Off')
      : l.rows ? null : () => h('span.muted', { title: `Snapshots ${l.why}` }, rp.error ? 'not known' : 'not read');
    const snaps = unlisted ? [] : l.rows;
    const newest = snaps[0];
    const policies = slmForRepo(d.slm, rp.name);
    const sized = unlisted || sz.loading ? null : repoSizeOf(sz.store, rp.name);
    const size = sized ? sized.total : null;
    const span = repoOverview(rp, unlisted ? null : snaps, d.slm || []).span;
    const cell = {
      name: () => h('td', h('span.mono', rp.name)),
      type: () => h('td', h(`span.pill.${rp.type === 's3' ? 'orange' : 'grey'}`, { title: `Repository type ${rp.type || 'unknown'}` }, rp.type || '?')),
      location: () => h('td.mono.cl-detail-loc', { title: rp.location }, rp.location || '–'),
      policy: () => h('td', policies.length
        ? h('div.cl-pols', ...policies.slice(0, 2).map((p) => h('span.mono', { title: `${p.pattern || ''}${p.lastSnapshot ? ` → ${p.lastSnapshot}` : ''}${p.lastAt ? `\nlast run ${dt(p.lastAt)}` : '\nnever run'}` }, p.id)),
            policies.length > 2 ? h('span.muted.cl-sub', `+${policies.length - 2} more`) : null)
        : h('span.muted', { title: 'No SLM policy writes to this repository' }, 'none')),
      count: () => unlisted ? h('td.num', unlisted()) : h('td.num', { title: snaps.slice(0, 12).map((x) => x.id).join('\n') + (snaps.length > 12 ? `\n+${snaps.length - 12} more` : '') + (l.cut ? `\n${cutText(l)} read` : '') },
        l.cut ? (l.total === null ? `${num(snaps.length)}+` : `${num(snaps.length)} of ${num(l.total)}`) : num(snaps.length)),
      // The days of log data inside the snapshots, read from the dates in their index names (not when they ran).
      // A listing that names no indices (_cat) cannot say: unknown, never "none".
      covered: () => h('td', unlisted ? unlisted() : span.from
        ? h('span', { title: spanTitle(span, cutText(l)) }, spanText(span.from, span.to, span.days, span.missing), span.left ? h('span.muted', ` · ${leftOutShort(span.left)}`) : null, span.unknown || l.cut ? h('span.muted', ' (part read)') : null)
        : span.unknown ? h('span.muted', { title: 'This repository was read with _cat, which does not name the indices. The Snapshots page reads them in full.' }, 'unknown')
        : h('span.muted', { title: snaps.length ? 'No index that can be restored from these snapshots carries a date in its name' : 'No snapshots' }, '–')),
      last: () => h('td', unlisted ? unlisted() : newest
        ? [statusPill(newest), ' ', h('span.muted.cl-ago', { title: `Snapshot ${newest.id} started ${dt(newest.start)}` }, `${clock(newest.start)} · ${ago(newest.start)}`)]
        : h('span.muted', 'none')),
      // Unknown is not a figure: the core's size of the kept snapshots (core/volume.js repoSizeOf,
      // the Snapshots page's Size column says the same), else "at least" with why, else not measured.
      size: () => h('td.num', sz.loading && !unlisted ? h('span.muted', { title: 'Reading the measured size' }, '…')
        : unlisted ? unlisted()
        : !sz.store ? h('span.muted', { title: `The measured size could not be read: ${sz.why}` }, 'not known')
        : size !== null ? h('span.mono.cl-ago', { title: `${REPO_SIZE_INFO}\n${sized.counted} finished snapshot(s)${sized.running ? `; ${sized.running} running, not counted` : ''}; ${repoMeasuredText(sized)}.` }, bytes(size))
        : sized.atLeast !== null
          ? h('span.muted.cl-ago', { title: `${repoMeasureText(sized, bytes)}; ${repoMeasuredText(sized)}.${repoMeasureLeft(sized) ? ` ${MEASURE_HINT}` : ''}` }, `≥ ${bytes(sized.atLeast)}`)
          : h('span.muted.cl-ago', { title: `${sized.measured ? `${repoMeasureText(sized, bytes)}; ${repoMeasuredText(sized)}.` : 'Not measured yet.'} ${MEASURE_HINT}` }, repoNoFigureText(sized))),
      actions: () => h('td.num', h('div.cl-acts',
        canOpenPage('snapshots')
          ? h('a.cl-lnk', { href: '#/snapshots', title: 'Open Snapshots: list, take, restore, delete, SLM policies',
              onclick: (e) => { e.preventDefault(); navigateTo('snapshots', { view: 'snapshots' }, { cluster: c.id }); } }, 'Manage ›')
          : null,
        mayRestore && newest
          ? h('button.cl-lnk.cl-lnkbtn', { type: 'button', title: `Restore indices from ${newest.id}`,
              onclick: () => restoreSnapshotDialog(c, rp.name, newest.id, { onChanged: () => refreshAll({ force: true, selected: true }) }) }, 'Restore…')
          : null)),
    };
    return h('tr', ...cols.map((col) => cell[col.id]()));
  });
  return h('div.cl-sec', { 'data-section': 'repo' },
    secHead('Snapshot repositories', String(repos.length),
      h('span.cl-sec-links', logMapButton(c), snapshotsLink)),
    table(cols.map((col) => ({ label: col.label, num: col.num })), trs));
}


/** The chip a node role takes: Elasticsearch's own name, coloured by what it does. */
const roleChip = (role) => h(`span.cl-role.${roleKind(role)}`, role);

/**
 * The node rows an open row draws: the busiest ten. "All N nodes" is Nodes & shards. (Board 3B had
 * five; 0.3.112 showed as many as the hover view held. An expanded row grows the page, so it is a
 * fixed few, the rest one link away.)
 */
export const DETAIL_NODES = 10;

/**
 * An open row's nodes (board 3B): the DETAIL_NODES busiest (CPU, then heap — the order Nodes & shards uses,
 * core/cluster-overview.js busiestFirst), with Node, IP, Roles, Heap, Load, Disk, Used, Free, Total,
 * Shards and Version — no RAM, CPU or uptime (the owner). Heap and disk are coloured by the ONE
 * definition (common.js usageBar: heap by core/nodes-shards.js USAGE_THRESHOLDS, disk by
 * core/alert-tuning.js diskState); a cell over its red
 * line carries Elastic's troubleshooting page. Rows of nodes that hold data are tinted.
 */
function nodesSection(c, d) {
  const all = d.nodes || [];
  if (!all.length) return h('div.cl-sec', { 'data-section': 'nodes' }, secHead('Nodes', null), empty('No node list yet'));
  const nodes = busiestFirst(all).slice(0, DETAIL_NODES);
  const cols = detailShown(prefs, 'nodes');
  const shardsOf = new Map(((d.disk && d.disk.nodes) || []).map((x) => [x.node, Number(x.shards)]));
  const fig = (v) => (v === '' || v === null || v === undefined ? NaN : Number(v));
  const lists = all.map((n) => nodeRoles(n['node.role']));
  const trs = nodes.map((n) => {
    const roles = nodeRoles(n['node.role']);
    const isMaster = String(n.master || '').trim() === '*';
    const data = isDataNode(roles);
    const heap = fig(n['heap.percent']), disk = fig(n['disk.used_percent']);
    const used = fig(n['disk.used']), total = fig(n['disk.total']);
    const free = nodeFreeBytes(n);
    // A disk at red or dark red (common.js diskOf: High or Critical) is over its red line.
    const diskRed = ['red', 'darkred'].includes(diskOf(disk).tone);
    const over = usageLevel(heap, 'heap') === 'crit' || diskRed;
    const size = (v) => (Number.isFinite(v) ? bytes(v) : h('span.muted', { title: 'This node did not report its disk' }, '–'));
    const cell = {
      name: () => h('td.cl-nm', h('span.mono', n.name), isMaster ? h('span.cl-star', { title: 'Elected master', 'aria-label': 'elected master' }, ' ★') : null),
      version: () => h('td.mono', n.version || '–'),
      ip: () => h('td.mono', n.ip || '–'),
      id: () => h('td.mono', { title: n.id || '' }, n.id ? String(n.id).slice(0, 8) : '–'),
      roles: () => {
        const rc = roleChips(roles);
        return h('td', h('div.cl-roles', ...rc.chips.map((k) => (!k.roles.length ? h('span.cl-role.other', { title: 'node.roles: [] — coordinating-only' }, k.label)
          : k.kind ? h(`span.cl-role.${k.kind}`, { title: k.title }, k.label) : roleChip(k.label))),
        rc.more.length ? h('span.cl-role.other', { title: rc.more.join(', ') }, `+${rc.more.length}`) : null));
      },
      heap: () => h('td', h('span.cl-pc', usageBar(heap, 'heap', Number.isFinite(fig(n['heap.current'])) && Number.isFinite(fig(n['heap.max']))
        ? `heap ${heap}% — ${bytes(fig(n['heap.current']))} of ${bytes(fig(n['heap.max']))}` : `heap ${n['heap.percent']}%`),
        usageLevel(heap, 'heap') === 'crit' ? docLink(DOCS.heap, 'Why high?') : null)),
      load: () => h('td.num.mono', n.load_1m ?? '–'),
      disk: () => h('td', h('span.cl-pc', usageBar(disk, 'disk', Number.isFinite(used) && Number.isFinite(total) ? `disk ${bytes(used)} of ${bytes(total)} used on this node` : `disk ${n['disk.used_percent']}%`),
        diskRed ? docLink(DOCS.watermark, 'Watermark') : null)),
      used: () => h('td.num.mono', size(used)),
      // total − used (else disk.avail); not reported is a dash, never 0 B.
      free: () => h('td.num.mono', free === null ? h('span.muted', { title: 'This node did not report its disk' }, '–') : bytes(free)),
      total: () => h('td.num.mono', size(total)),
      shards: () => h('td.num', shardsOf.has(n.name) ? num(shardsOf.get(n.name)) : h('span.muted', { title: 'Not in _cat/allocation: no shards here' }, '–')),
    };
    return h(`tr${data ? '.cl-data' : ''}${over ? '.over' : ''}`, ...cols.filter((col) => cell[col.id]).map((col) => cell[col.id]()));
  });
  const summary = nodesSummary(lists, all.some((n) => String(n.master || '').trim() === '*'));
  const more = all.length > nodes.length ? `busiest ${num(nodes.length)} of ${num(all.length)}` : '';
  return h('div.cl-sec', { 'data-section': 'nodes' },
    secHead('Nodes', summary, more ? h('span.muted.cl-sec-sub.cl-nodes-more', more) : null,
      h('span.cl-sec-links', pageLink(`All ${num(all.length)} node${all.length === 1 ? '' : 's'}`, 'shards', null, c, { focus: { section: 'nodes' } }))),
    table(cols.filter((col) => cell0.has(col.id)).map((col) => ({ label: col.label, num: col.num, title: col.id === 'heap' ? HEAP_TITLE : null })), trs));
}
const cell0 = new Set(['name', 'version', 'ip', 'id', 'roles', 'heap', 'load', 'disk', 'used', 'free', 'total', 'shards']);
