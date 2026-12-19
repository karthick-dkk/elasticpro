/**
 * Page — Summary (was "Nodes & shards" until 0.3.114; the id and address stay `shards`): one
 * cluster on one screen (0.3.106: Clusters › Overview merged in; docs/HANDBOOK.md "Summary"; the
 * approved boards 1, 2A and 2A phone of 2026-12-03, split in two by the owner for 0.3.114).
 *
 * The page is two regions, one over the other (app.css .ns-board): the top at most 45 % of the
 * page's height, the shards in the rest. Each scrolls inside itself; the page does not.
 *
 *   TOP — the nodes' status, one block that scrolls inside itself:
 *   1  the cluster (name, type · tags, version; its address; the open-alerts badge and health) ·
 *      the Nodes fact · the Indices fact
 *   ·  one panel with tabs — Nodes (busiest first) · Indices (unhealthy first) · Tasks
 *   2  Shard allocation (with the allocation switch) · Query pressure · Disk watermark (low,
 *      high and flood stage, numbers only) · Disk & dangling indices (the ring; the dangling
 *      indices as a count that opens their dialog)
 *   3  four small cards, one pattern (title + pill | link, figure, detail): Search, Log delay
 *      devices, SLM, ILM
 *   BELOW — the shards: the search box and filters, then every shard (Move…, Retry, explain),
 *      the table scrolling inside the region under its search
 *
 * One cluster: the top bar's chooser (no "All clusters" here, `singleCluster`); with "All
 * clusters" chosen elsewhere the shell lends this page the cluster last chosen. The address names
 * the cluster (`#/shards/<id>`), and the old Overview addresses (`#/clusters/overview[/<id>]`,
 * `#/overview/overview…`) open this page (reports/route.js movedPath).
 *
 * One ↻ for the whole page, in the top bar (`barTools`), with how often it refreshes itself
 * (10 s / 30 s / 1 m / 5 m, remembered per browser; only while the page is on screen and the tab
 * visible) and how old the figures are. It reads everything on the page again: health and nodes,
 * the shard listing and tasks, the index list, the allocation switch, the rate counters, the log
 * delay summary and — on the button, or when ten minutes old — the dangling indices.
 *
 * Unknown is not zero: a figure the cluster did not report is a dash or "not known" with the
 * reason, never 0. Pieces are kept between redraws (lib/keyed.js), so a push that changed nothing
 * leaves what is under the mouse alone. The page's name is in the menu, once.
 */

import { h, mount, reconcile } from '../lib/dom.js';
import { tableSort } from '../lib/table-sort.js';
import { nodeCache, objId } from '../lib/keyed.js';
import { bytes, num, compact, pct, sharePct, ago, dur, dt } from '../lib/fmt.js';
import { state, clusters, client, refreshAll, fetchIndices, fetchShards, fetchedAt, healthState, openAlertsNow,
         datasetFreshness, askForPage, fleetPolicy, minGapMs, setDangling, danglingFor, bus } from '../core/state.js';
import { pauseFor } from '../core/policy.js';
import { freshnessText } from '../lib/freshness.js';
import { card, table, empty, pill, edgeTile, connectionBanner, usageBar, HEAP_TITLE } from './common.js';
import { navigateTo, canOpenPage } from '../core/intent.js';
import { modal, field, select, val, confirmDialog } from '../ui/modal.js';
import { toast, rowMenu } from '../ui/menu.js';
import { infoButton } from '../ui/fix-popover.js';
import { trackTask, shardMovePoll, allocationPoll } from '../ui/tasks.js';
import { ensureWrites, writesAllowed, roleMayWrite, onWritesChange } from '../core/writes.js';
import { splitGauge, ringGauge, STATUS } from '../lib/charts.js';
import { takeFocus, revealFocus } from '../core/focus.js';
import { visibleShards, loadPercent, coresByNode, queueSizes,
         unassignedByReason, allocationSetting, ALLOCATION_VALUES, ALLOCATION_MEANING,
         diskRing, danglingAnswer, danglingProblem, tickDelay, tickMovedTo } from '../core/nodes-shards.js';
import { nodeRates, pressureState, takeReading, readingCount, latestReadingAt, nextReadingAt, PERPETUAL } from '../core/node-rates.js';
import { explainInWords, explainBody } from '../core/shard-fixes.js';
import { withFreshReads } from '../core/es.js';
import { nodeFreeBytes, isDataNode } from '../core/cluster-boxes.js';
import { nodeRoles, shardAllocation, shardSummary } from '../core/cluster-detail.js';
import { clusterWatermarks, watermarkFigure, CLUSTER_SETTINGS_PATH } from '../core/disk-balance.js';
import { clusterKind } from '../core/cluster-kind.js';
import { openClusterAlerts } from '../core/alert-goto.js';
import { unreachableReason } from '../core/alert-groups.js';
import { LEVEL_TONE } from '../core/alert-levels.js';
import { HIDDEN_NOTE, figureWhy } from '../core/index-figures.js';
import { logMapButton } from '../ui/log-map.js';
import { ldSummary, periodQuery, whenText, countText, LD_COLOURS } from '../core/logdelay-report.js';
import { parseHash } from '../reports/route.js';
import {
  busiestFirst, nodeCounts, unhealthyFirst, indexHealthCounts, indexTotals, indexShards,
  clusterAlerts, rateText, fig, longRunningSearches, slmSummary, ilmSummary, ilmNote, ilmNoteTitle, devicesDelay,
} from '../core/cluster-overview.js';


let host = null;
/**
 * Whether shards of hidden indices (names starting with ".") are listed. Off until asked:
 * `.kibana`, `.security` and the like are system furniture, and a table opened to find a
 * log index should not begin with them. Remembered per browser; every access is in
 * try/catch, so a blocked storage just means the default.
 */
const HIDDEN_KEY = 'elasticpro.shards.showHidden';
const readShowHidden = () => { try { return window.localStorage.getItem(HIDDEN_KEY) === '1'; } catch (_) { return false; } };
const writeShowHidden = (v) => { try { window.localStorage.setItem(HIDDEN_KEY, v ? '1' : '0'); } catch (_) { /* not kept; still applied for now */ } };
const ui = { index: '', node: 'all', state: 'all', limit: 300, showHidden: readShowHidden() };
/**
 * The shard table's column sort (lib/table-sort.js): by index until a header says otherwise,
 * remembered per browser. A link to one node's shards asks for the largest first. Applied
 * after the filters and before "Show more". Every column sorts, the unassigned reason too.
 */
const SHARD_SORT = tableSort('shards', { initial: { key: 'index', dir: 1 }, onChange: () => draw() });
const SHARD_COLS = {
  index: { type: 'text', value: (x) => x.index },
  shard: { type: 'number', value: (x) => x.shard },
  type: { type: 'number', value: (x) => (x.primary ? 0 : 1) },
  state: { type: 'text', value: (x) => x.state },
  node: { type: 'text', value: (x) => x.node || null },
  store: { type: 'bytes', value: (x) => x.store },
  docs: { type: 'number', value: (x) => x.docs },
  reason: { type: 'text', value: (x) => x.reason || null },
};
/** Shards ticked for a bulk move, keyed `index/shard/p|r`. */
const picked = new Map();
const keyOf = (x) => `${x.index}/${x.shard}/${x.primary ? 'p' : 'r'}`;
/**
 * Shard listings, tasks, thread pools and pending cluster tasks, per cluster — read from
 * state.shards (core/state.js fetchShards), where the fleet cache's pushed updates land
 * too, so a move started here shows up as it happens without this page asking again.
 */
const shards = { get: (id) => { const s = state.shards.get(id); return !s ? undefined : s.error ? s : s.rows == null ? undefined : s.rows; } };
const load2 = { get: (id) => state.shards.get(id) || null };
const loading = new Set();

/* ------------------------------------ the tabbed panel ------------------------------------ */

/**
 * The top region's panel tabs (board 2A; 0.3.114: the shards left it for the region below, always
 * shown). One at a time; the tab is remembered for the visit; a link that asks for something
 * (core/focus.js) picks the tab that shows it.
 */
export const TABS = Object.freeze([
  { id: 'nodes', label: 'Nodes' },
  { id: 'indices', label: 'Indices' },
  { id: 'tasks', label: 'Tasks' },
]);
let tab = 'nodes';
function setTab(id) {
  if (!TABS.some((t) => t.id === id) || id === tab) return;
  tab = id;
  draw();
  const b = host && host.querySelector(`.ns-tabs [data-tab="${id}"]`);
  if (b && host.contains(document.activeElement) && document.activeElement.closest('.ns-tabs')) b.focus({ preventScroll: true });
}

/**
 * A link that opened this page with a problem in view (core/focus.js): `unassigned` narrows the
 * shard list below to the shards with nowhere to go, `disk`/`nodes` open the Nodes tab, `tasks` the
 * Tasks tab, `dangling` brings the disk card into view, and a `node` narrows the shard list to that
 * node, largest first — for that visit only; the remembered order is not touched. Applied once, on
 * arrival.
 */
let reveal = null;
function applyFocus(arriving) {
  const f = takeFocus('shards');
  // An order a link asked for lasts one visit. The shell draws the page twice on arrival (its own
  // address, #/shards/<id>, comes back as a hashchange): only an arrival ends the visit.
  if (arriving || f) SHARD_SORT.forVisit(null);
  if (!f) return;
  if (f.section === 'unassigned') showUnassigned();
  else if (f.section === 'dangling') reveal = '[data-focus="dangling"]';
  else if (f.section === 'disk' || f.section === 'nodes') { tab = 'nodes'; reveal = '[data-focus="panel"]'; }
  else if (f.section === 'tasks') { tab = 'tasks'; reveal = '[data-focus="panel"]'; }
  // Largest first for this visit only: the remembered Shards order is left as it is.
  if (f.node) { ui.node = f.node; ui.state = 'all'; reveal = '[data-focus="sbox"]'; SHARD_SORT.forVisit({ key: 'store', dir: -1 }); }
}
/** The shard list narrowed to the unassigned shards and brought into view (the tile's "show", a link's focus). */
function showUnassigned() { ui.state = 'UNASSIGNED'; ui.node = 'all'; reveal = '[data-focus="sbox"]'; }
const focusable = (el, name) => { if (el.dataset.focus !== name) el.dataset.focus = name; return el; };

/**
 * The node the last draw put in `host`. The app gives every page the same `#view` element, so
 * `host.isConnected` alone says nothing about WHICH page is on it: a reading that landed after
 * the person had moved on used to redraw this page over whatever was on screen. On screen means
 * our own node is still in the host — or nothing has been drawn yet (a fresh render).
 */
let shown = null;
const onScreen = () => !!host && host.isConnected && (shown === null || shown.isConnected);

// The allocation switch and Move… follow the write lock wherever it was changed (a prompt, another page).
onWritesChange(() => draw());

/* ------------------------------------ the address ------------------------------------ */

/** The page shows one cluster: the shell offers no "All clusters" and lends it one (app.js resolveSelection). */
export const singleCluster = () => true;
/** `#/shards/<cluster>`: the page's address names the cluster on screen. */
export const pageHash = (id) => `#/shards${id ? `/${encodeURIComponent(id)}` : ''}`;
/** The cluster an address of this page names (`#/shards/<id>`, and the old `#/clusters/overview/<id>`), or null. */
export function clusterOfHash(hash) {
  const { page, rest } = parseHash(hash);
  if (page !== 'shards' || !rest) return null;
  const id = rest.split('/')[0];
  try { return decodeURIComponent(id); } catch (_) { return id; }
}
/** The address for a cluster picked in the top bar (app.js: moved before the page is drawn again). */
export const addressFor = (id) => (id && id !== 'all' ? pageHash(id) : null);
/** The address this page last wrote: a hash equal to it is ours, not a link that names another cluster. */
let lastAddr = '';
function syncAddress(c) {
  const want = pageHash(c.id);
  lastAddr = want;
  if (location.hash === want) return;
  try { history.replaceState(null, '', want); } catch (_) { location.hash = want; }
}

/**
 * What an address asks of the page (pure): `{select: id}` to move the chooser to the cluster it
 * names; `{unknown: id}` when it names a cluster that is not configured, or not one this person
 * can see (said on the page — never silently replaced by the cluster chosen); or null when there
 * is nothing to do: no cluster named, the one already chosen, or our own address put back by the
 * shell within the same visit. On arrival (a link, a bookmark, Back) the address is always the
 * person's: the page's last address belongs to the visit that wrote it.
 */
export function addressChoice(hash, { lastAddr = '', arriving = false, selected = null, known = [] } = {}) {
  const named = clusterOfHash(hash);
  if (!named) return null;
  if (!known.includes(named)) return { unknown: named };
  if ((!arriving && hash === lastAddr) || named === selected) return null;
  return { select: named };
}
/** The cluster the address names when it is not one of the configured clusters this person sees. */
let unknownAddr = null;

/**
 * What the page says about an address naming `id`, which is not among the clusters shown (pure).
 * `all` is the whole configured list, switched-off clusters included: one that is there but off
 * gets that reason, by its name; anything else is not configured or not visible to this person.
 */
export function unknownNotice(id, all = []) {
  const off = (all || []).find((c) => c && c.id === id && !c.enabled);
  if (off) {
    return {
      title: `Cluster “${off.name || id}” is switched off`,
      detail: 'It is disabled in the configuration, so nothing is read from it. Switch it on in Config, or pick a cluster in the top bar.',
    };
  }
  return {
    title: `No cluster “${id}” here`,
    detail: 'The address names a cluster that is not configured, or that your account cannot see. Pick a cluster in the top bar.',
  };
}

/** The one cluster: the top bar's chooser, when it names a configured cluster. */
const pick = () => (state.selected && state.selected !== 'all' ? clusters().find((c) => c.id === state.selected) || null : null);
/** For the page's own helpers that still take a list. */
const activeOne = () => { const c = pick(); return c ? [c] : []; };

export function render(el) {
  // onLeave clears host: a render with it still set is the same visit drawn again.
  const arriving = host === null;
  host = el;
  shown = null;
  el.classList.add('dense', 'ns-page');
  // The window is the board from 1280 px up: html/body stop scrolling, the two regions scroll inside (app.css).
  document.documentElement.classList.add('ov-fit');
  // An address that names a cluster (a link, a bookmark, an old Overview address) is the choice:
  // the chooser follows it. Our own address, put back by the shell, is not a choice.
  const choice = addressChoice(location.hash, { lastAddr, arriving, selected: state.selected, known: clusters().map((c) => c.id) });
  unknownAddr = choice && choice.unknown ? choice.unknown : null;
  if (choice && choice.select) bus.emit('select-cluster', choice.select);
  applyFocus(arriving);
  draw();
  refresh();
  startTimers();
  // Opened on a reading older than the interval (the background poll's, minutes old): read now,
  // not at the first tick. With no reading at all, refresh() has just asked for one.
  const c = pick();
  const at = figuresAt(c);
  const d = c ? state.data.get(c.id) : null;
  if (arriving && c && d && !d.healthUnknown && state.mode !== 'snapshot' && at > 0 && Date.now() - at > (every || REFRESH_DEFAULT) * 1000) openRead();
}
/**
 * The health and nodes on opening (what "read N s ago" is about), not the whole ↻: refresh() has
 * just asked the page's own reads, and the rate readings keep their own first/second pair
 * (firstRates) — a third reading now would land within a second of the first and leave the
 * Query pressure card measuring until the first tick.
 */
async function openRead() {
  if (refreshing) return;
  refreshing = true;
  paintAge();
  try { await refreshAll({ force: true, selected: true }); }
  catch (_) { /* the age on screen stays the true one */ }
  finally {
    refreshing = false;
    // The tick was set from the old reading: set it again from this one, past the core's gap.
    if (onScreen()) { paintAge(); draw(); schedule(); }
  }
}
export function onData() {
  if (!onScreen()) return;
  draw();
  refresh();
  rescheduleForLateReadings();
}
export function onLeave() {
  document.documentElement.classList.remove('ov-fit');
  if (host) host.classList.remove('ns-page');
  stopTimers();
  for (const e of ratesIo.values()) if (e.timer) { clearTimeout(e.timer); e.timer = null; }
  built.clear();
  host = null;
  shown = null;
  // The address this visit wrote is not the next visit's: a link back to it is a choice.
  lastAddr = '';
  unknownAddr = null;
}

/**
 * Load anything not loaded yet, for the cluster on screen. Re-checked on every visit and every
 * data event, not only on the first render: a cluster that was still connecting when the page
 * opened fills in as it answers. A failure is kept only until there is a reason to think it
 * would go differently.
 */
/** What the page is drawn from besides its own reads (state.js FLEET_KEYS): health, nodes, settings, policies, snapshots. */
const PAGE_DATASETS = ['health', 'nodes', 'policies', 'snapshots'];
const askedAt = new Map();
function refresh() {
  const c = pick();
  if (!c || state.mode === 'snapshot') return;
  // Under a policy that fetches nothing on its own, whether the cluster is up and what its nodes
  // are is not known until this page asks. Throttled: every push lands here.
  if (Date.now() - (askedAt.get(c.id) || 0) >= 30000) {
    askedAt.set(c.id, Date.now());
    askForPage([c.id], PAGE_DATASETS).catch(() => {});
  }
  const got = shards.get(c.id);
  // `pending`: the core is still fetching it and will push it when it lands.
  // Stopped: nothing is asked until the stop ends or is lifted; asking again changes nothing.
  const worthRetrying = !got || (got.error && !got.pending && (!got.paused || !pauseFor(fleetPolicy(), c.id)) && isReachable(c.id));
  if (worthRetrying && !loading.has(c.id)) load(c, false);
  // The index list: the Indices fact and tab, and what the disk accounting is compared against.
  if (!state.indices.get(c.id)) fetchIndices(c.id, '*').catch(() => {});
  if (isReachable(c.id)) { loadCores(c); firstRates(c); loadAllocation(c); loadDiskInfo(c); if (!ldRead.has(c.id)) loadLd(c); }
}

/* ------------------------------------ one ↻ for the page ------------------------------------ */

/**
 * The owner (board 1, 2026-12-03): one ↻ for the whole page, with the interval as Overview had it
 * (10 s, 30 s, 1 m, 5 m — remembered per browser) and the age of what is on screen. Ticks only while
 * this page is on screen and the tab visible; a tick that finds a refresh in flight is skipped.
 * The key is the Overview's, so the interval chosen there carries over.
 */
export const REFRESH_KEY = 'elasticpro.overview.refreshSec';
export const REFRESH_STEPS = [[10, '10s'], [30, '30s'], [60, '1m'], [300, '5m']];
export const REFRESH_DEFAULT = 30;
function readEvery() {
  try { const v = Number(localStorage.getItem(REFRESH_KEY)); return REFRESH_STEPS.some(([s]) => s === v) ? v : REFRESH_DEFAULT; } catch (_) { return REFRESH_DEFAULT; }
}
let every = null;
let refreshing = false;
let tickTimer = null;
let ageTimer = null;
function setEvery(v) {
  every = v;
  try { localStorage.setItem(REFRESH_KEY, String(v)); } catch (_) { /* kept for this visit */ }
  schedule();
}
function startTimers() {
  if (every === null) every = readEvery();
  if (!ageTimer) ageTimer = setInterval(() => { if (onScreen()) paintAge(); else stopTimers(); }, 1000);
  if (!tickTimer) schedule();
}
function stopTimers() {
  if (tickTimer) clearTimeout(tickTimer);
  if (ageTimer) clearInterval(ageTimer);
  tickTimer = null; ageTimer = null; refreshing = false;
}
/** The core's minimum gap (Config › Requests), one definition: core/state.js minGapMs. */
const gapMs = () => minGapMs(fleetPolicy());
/**
 * The newest of the readings a tick renews besides the health (they land after it), and the
 * newest rate reading (core/node-rates.js, stamped with when the cluster gave it).
 */
const PAGE_READS = ['health', 'nodes', 'shards', 'indices'];
const lastReadAt = (c) => (c ? Math.max(0, latestReadingAt(c.id), ...PAGE_READS.map((k) => datasetFreshness(c.id, k).ts || 0)) : 0);
/** When the tick goes, and when it was first set for (`schedule`): a late reading moves it at most one interval past that. */
let tickAt = 0;
let tickFirst = 0;
function schedule() {
  if (tickTimer) clearTimeout(tickTimer);
  const c = pick();
  const ms = tickDelay((every || REFRESH_DEFAULT) * 1000, figuresAt(c), Date.now(), gapMs(), lastReadAt(c));
  tickAt = tickFirst = Date.now() + ms;
  tickTimer = setTimeout(tick, ms);
}
/**
 * A reading that landed after the tick was set (the nodes after the health; a newer health from a
 * background poll): the tick moves past that reading's gap, or it would be handed it back — and no
 * further than one interval past when it was first set (core/nodes-shards.js tickMovedTo). A
 * poller reading the health more often than the interval can no longer push it on for ever.
 */
function rescheduleForLateReadings() {
  if (!tickTimer || refreshing) return;
  const to = tickMovedTo(tickFirst, tickAt, (every || REFRESH_DEFAULT) * 1000, gapMs(), lastReadAt(pick()));
  if (to === null) return;
  clearTimeout(tickTimer);
  tickAt = to;
  tickTimer = setTimeout(tick, Math.max(0, to - Date.now()));
}

async function tick() {
  tickTimer = null;
  if (!onScreen()) return;
  if (document.visibilityState === 'visible') await refreshNow(false);
  if (onScreen()) schedule();
}

/**
 * Everything on the page, read again for the cluster on screen: health and nodes through the app's
 * own path (refreshAll for the selection — what `r` does), the shard listing and its tasks, the
 * index list, the allocation switch, a rate reading, the log delay summary; the dangling indices
 * on the button (`byHand`) or once ten minutes old. A refresh in flight is not doubled.
 */
export async function refreshNow(byHand = true) {
  const c = pick();
  if (!c || refreshing || state.mode === 'snapshot') return;
  refreshing = true;
  paintAge();
  try {
    await Promise.allSettled([
      refreshAll({ force: true, selected: true }),
      load(c, true),
      fetchIndices(c.id, '*', { force: true }),
      isReachable(c.id) ? readRates(c) : null,
      isReachable(c.id) ? loadAllocation(c, true) : null,
      isReachable(c.id) ? loadDiskInfo(c, byHand) : null,
      loadLd(c),
    ]);
  } finally {
    refreshing = false;
    paintAge();
    if (onScreen()) draw();
    // A ↻ by hand: the next tick counts from this reading, not from the one before it.
    if (byHand && onScreen()) schedule();
  }
}

/** "read 12 s ago": when the health on screen was read (the answer, not the attempt). */
export function readAgeText(at, down, now = Date.now()) {
  if (!at) return down ? 'not answering · never read' : 'not read yet';
  const s = Math.max(0, Math.round((now - at) / 1000));
  const age = s < 5 ? 'just now' : s < 90 ? `${s} s ago` : s < 5400 ? `${Math.round(s / 60)} min ago` : ago(at);
  return `${down ? 'not answering · ' : ''}read ${age}`;
}
const figuresAt = (c) => (c ? datasetFreshness(c.id, 'health').ts || 0 : 0);
const isDown = (c) => !!c && healthState(state.data.get(c.id)) === 'unreachable';
function ageText() {
  if (refreshing) return 'refreshing…';
  const c = pick();
  return readAgeText(figuresAt(c), isDown(c));
}
/** The age, ticking: the text node alone is touched, once a second. */
function paintAge() {
  const t = ageText();
  const el = document.getElementById('ns-age');
  if (el && el.textContent !== t) el.textContent = t;
  const b = document.getElementById('ns-refresh');
  if (b) { const tt = `Refresh the whole page now · ${t}`; if (b.title !== tt) b.title = tt; b.disabled = refreshing; }
  const sel = document.getElementById('ns-every');
  if (sel) { const st = everyTitle((every || REFRESH_DEFAULT) * 1000, gapMs()); if (sel.title !== st) sel.title = st; }
}
/** The interval's tooltip: when the core's minimum gap is longer, the page refreshes at the gap, and says so. */
function everyTitle(everyMs, gap) {
  const base = 'How often this page refreshes itself while it is on screen';
  return gap > everyMs
    ? `${base} · the server reads a cluster again only after ${Math.round(gap / 1000)} s (Config › Requests, minimum gap), so it refreshes every ${Math.round(gap / 1000)} s`
    : base;
}

/**
 * The control, built once and kept: the age, ↻ (refresh now) joined to the interval. The shell
 * puts it in the top bar (app.js renderTopbar, `barTools`); the same element every time, so a top
 * bar rebuilt for something else never resets the select or the ticking text.
 */
let control = null;
export function barTools() {
  if (!control) {
    if (every === null) every = readEvery();
    const sel = h('select#ns-every', { 'aria-label': 'Refresh every', title: 'How often this page refreshes itself while it is on screen',
      onchange: (e) => setEvery(Number(e.target.value)) },
    ...REFRESH_STEPS.map(([s, label]) => h('option', { value: String(s) }, label)));
    sel.value = String(every);
    control = h('div.ov-refresh.ns-refresh', { role: 'group', 'aria-label': 'Refresh' },
      h('span#ns-age.muted.ns-age', { 'aria-live': 'off' }, ''),
      h('button#ns-refresh.btn.sm', { type: 'button', 'aria-label': 'Refresh the whole page now',
        title: 'Refresh the whole page now', onclick: () => { refreshNow(true); } }, '↻'),
      sel);
  }
  return control;
}

const isReachable = (id) => !!(state.data.get(id) || {}).reachable;
/** A read let go because the page was left (EP-208) says nothing about the cluster: not kept, read again on the next visit. */
const wasLeft = (err) => !!(err && err.res && err.res.kind === 'aborted');

/**
 * Each node's processor count, per cluster — the scale the Load column's bar is drawn on
 * (core/nodes-shards.js loadPercent) — and the search and write pools' queue sizes (the scale
 * of the Query pressure queues), from one `_nodes/_all/os,thread_pool` call. Read once per
 * cluster per visit and kept for ten minutes: they change only when a node is resized.
 * `byName` null means not known: no bar, the text alone (unknown is not zero).
 */
const CORES_MAX_AGE_MS = 10 * 60 * 1000;
const cores = new Map();      // cluster id → { byName: Map|null, sizes, at, inflight }
const coresFor = (id) => { const e = cores.get(id); return e && e.byName ? e.byName : null; };
const sizesFor = (id) => { const e = cores.get(id); return e && e.sizes ? e.sizes : null; };
async function loadCores(c) {
  const cl = client(c.id);
  const e = cores.get(c.id);
  if (!cl || (e && (e.inflight || Date.now() - e.at < CORES_MAX_AGE_MS))) return;
  cores.set(c.id, { byName: e ? e.byName : null, sizes: e ? e.sizes : null, at: e ? e.at : 0, inflight: true });
  let byName = null, sizes = null;
  try { const ans = await cl.nodesOs(); byName = coresByNode(ans); sizes = queueSizes(ans); } catch (err) {
    if (wasLeft(err)) { cores.set(c.id, { byName: e ? e.byName : null, sizes: e ? e.sizes : null, at: e ? e.at : 0, inflight: false }); return; }
    /* not reported: the load stays text */
  }
  cores.set(c.id, { byName, sizes, at: Date.now(), inflight: false });
  draw();
}

/**
 * The Query pressure and Search readings (core/node-rates.js): one `_nodes/stats` reading per
 * refresh, through takeReading (stamped with when the cluster gave it). Two readings make a
 * measurement, so on opening the second is taken once the core would read the cluster again — its
 * minimum gap after the first (60 s unless changed), never sooner than ten seconds: asked inside
 * the gap, the core hands the first reading back, and a copy is no second reading (0.3.109). After
 * that a reading comes with every refresh of the page (the ↻ and its interval). A reading that
 * failed is kept as the card's reason; nothing is shown as zero that was not measured.
 */
const RATES_SECOND_MS = 10000;
const ratesIo = new Map();    // cluster id → { inflight, timer, error }
async function readRates(c) {
  const cl = client(c.id);
  const e = ratesIo.get(c.id) || { inflight: false, timer: null, error: null };
  ratesIo.set(c.id, e);
  if (!cl || e.inflight || typeof cl.nodesRates !== 'function') return;
  e.inflight = true;
  try { await takeReading(c.id, cl); e.error = null; }
  catch (err) { if (!wasLeft(err)) e.error = err.message || String(err); }
  e.inflight = false;
  draw();
}
/** On opening: a reading now when there is none, and the second past the core's gap after it. */
function firstRates(c) {
  const e = ratesIo.get(c.id);
  if (readingCount(c.id) >= 2 || (e && (e.inflight || e.timer))) return;
  const second = () => {
    const x = ratesIo.get(c.id);
    if (!x || x.timer || readingCount(c.id) !== 1) return;
    x.timer = setTimeout(() => {
      x.timer = null;
      // Only while this page is on screen, on the same cluster.
      // A read that failed is the card's reason; it is not asked again every ten seconds.
      if (onScreen() && isReachable(c.id) && (pick() || {}).id === c.id && readingCount(c.id) < 2) readRates(c).then(() => { if (!x.error) second(); });
    }, Math.max(RATES_SECOND_MS, nextReadingAt(c.id, gapMs()) - Date.now()));
  };
  if (readingCount(c.id) === 0) readRates(c).then(second); else second();
}
/**
 * What the rate cards say before two readings exist, one definition for Query pressure and Search:
 * with one held, the second comes once the core's minimum gap is over — say so, not "next poll".
 */
function measuringText(c) {
  return readingCount(c.id) === 1
    ? `measuring · the second reading comes after the server's ${Math.round(gapMs() / 1000)} s minimum gap (Config › Requests)`
    : 'measuring · next poll';
}

/**
 * `cluster.routing.allocation.enable`, per cluster, read with its source (core/nodes-shards.js
 * allocationSetting) and kept a minute; re-read at once after this page changes it. `setting`
 * null with no error means not read yet; with an error, not known — the control says so and
 * never guesses.
 */
const ALLOC_MAX_AGE_MS = 60 * 1000;
const alloc = new Map();      // cluster id → { setting, at, inflight, error }
async function loadAllocation(c, force = false) {
  const cl = client(c.id);
  const e = alloc.get(c.id);
  if (!cl || (e && (e.inflight || (!force && Date.now() - e.at < ALLOC_MAX_AGE_MS)))) return;
  alloc.set(c.id, { setting: e ? e.setting : null, at: e ? e.at : 0, inflight: true, error: e ? e.error : null });
  let setting = null, error = null;
  // A forced read (after the switch was pressed) asks the cluster itself: the core's short read
  // cache could still hold the value from before the write, and the switch would seem not to move.
  try { setting = allocationSetting(await (force ? withFreshReads(() => cl.allocationEnable()) : cl.allocationEnable())); if (!setting) error = 'the answer carries no cluster.routing.allocation.enable'; }
  catch (err) {
    if (wasLeft(err)) { if (e) alloc.set(c.id, { ...e, inflight: false }); else alloc.delete(c.id); return; }
    error = err.message || String(err);
  }
  alloc.set(c.id, { setting, at: Date.now(), inflight: false, error });
  draw();
}

/**
 * The dangling indices (`GET /_dangling`), per cluster: read when the page opens on one or two
 * clusters, kept ten minutes, and on that cluster's Refresh. Not read with All clusters by itself (a
 * call per cluster). A read that failed is "not known" with its reason.
 */
const DISK_INFO_MAX_AGE_MS = 10 * 60 * 1000;
const diskInfo = new Map();   // cluster id → { at, inflight, problem }
async function loadDiskInfo(c, force = false) {
  const cl = client(c.id);
  const e = diskInfo.get(c.id) || { at: 0, inflight: false, problem: null };
  if (!cl || e.inflight || (!force && Date.now() - e.at < DISK_INFO_MAX_AGE_MS)) return;
  diskInfo.set(c.id, { ...e, inflight: true });
  if (force) draw();
  let answer = null, problem = null;
  try {
    answer = danglingAnswer(await (force ? withFreshReads(() => cl.danglingIndices()) : cl.danglingIndices()));
    if (!answer) problem = danglingProblem(0, 'the answer to GET /_dangling is not a list of dangling indices');
  } catch (err) {
    if (wasLeft(err)) { diskInfo.set(c.id, { ...e, inflight: false }); return; }
    problem = danglingProblem(err.res && err.res.status, err.message || String(err));
  }
  setDangling(c.id, answer ? { ...answer, at: Date.now() } : null);
  diskInfo.set(c.id, { at: Date.now(), inflight: false, problem });
  draw();
}

/** `force` (a button, or after a write): fetch now rather than serve the cache. */
async function load(c, force = true) {
  if (!client(c.id)) return;
  loading.add(c.id); draw();
  try {
    await fetchShards(c.id, { force });
  } catch (e) {
    state.shards.set(c.id, { rows: null, error: e.message || String(e), at: 0 });
  } finally {
    loading.delete(c.id); draw();
  }
}

/**
 * The Log delay devices card's answer: the Log Delay Dashboard's own summary for this cluster,
 * today — one call on opening and one per refresh. cluster id → the answer, or { ok:false, message }.
 */
const ldRead = new Map();
const ldReading = new Set();
async function loadLd(c) {
  if (ldReading.has(c.id) || state.mode === 'snapshot') return;
  ldReading.add(c.id);
  try {
    const res = await ldSummary({ ...periodQuery('today'), clusterIds: [c.id], maxDevices: 2000 });
    ldRead.set(c.id, res);
  } catch (err) {
    ldRead.set(c.id, { ok: false, message: (err && err.message) || 'not read' });
  } finally { ldReading.delete(c.id); }
  draw();
}

/**
 * What the last draw put on screen (lib/keyed.js). The page redraws on every push from the
 * core and on every key typed into the Index filter; a card that reads the same is the card
 * already there, and the filter field is never rebuilt while it is typed into.
 */
const built = nodeCache();
/** A kept element of `tag` under `key` whose children are `kids`, each kept while unchanged. */
function keptBox(key, tag, attrs, kids) {
  const el = built.get(`${key}:box`, tag, () => h(tag, attrs));
  reconcile(el, built.sameAll(key, kids));
  return el;
}

function draw() {
  if (!onScreen()) return;
  // The cluster list changed (a config reload, a cluster switched on) and now has the one the
  // address names: the address is the choice again, as it would have been on arrival.
  if (unknownAddr && clusters().some((x) => x.id === unknownAddr)) {
    const id = unknownAddr;
    unknownAddr = null;
    if (state.selected !== id) bus.emit('select-cluster', id);
  }
  const c = pick();
  built.begin();
  try {
    if (unknownAddr) {
      // The address names a cluster this person does not have: say so, never show another one in its place.
      const other = c;
      const say = unknownNotice(unknownAddr, state.config && state.config.clusters);
      mount(host, built.get('unknown', `${unknownAddr}|${say.title}|${other ? other.id : ''}`, () => h('div.ns-unknown', empty(say.title, {
        detail: say.detail,
        actions: other ? [h('button.btn.sm', { type: 'button', onclick: () => { unknownAddr = null; draw(); } }, `Show ${other.name}`)] : null }))));
    } else if (!c) {
      mount(host, built.get('none', String(clusters().length), () => empty(clusters().length ? 'Pick a cluster in the top bar' : 'No clusters configured')));
    } else {
      syncAddress(c);
      mount(host, block(c));
    }
  } finally { built.end(); }
  shown = host.firstChild;
  paintAge();
  if (reveal && revealFocus(host, reveal)) reveal = null;
}

/* --------------------------------- the board --------------------------------- */

const rateSig = (r, ...keys) => (!r ? 'none' : `${!!r.measured}|${keys.map((k) => r[k]).join('|')}`);

function block(c) {
  const d = state.data.get(c.id) || {};
  // Unknown is not unreachable: a cluster whose health was never read has not failed to answer.
  if (d.healthUnknown) {
    return built.get(`unread:${c.id}`, objId(c), () => h('div.banner', { style: { margin: 0 } },
      h('div', h('div.ttl', `${c.name} — not read yet`),
        h('div.sec', { style: { fontSize: '12px' } }, 'Nothing has been fetched from this cluster yet, so whether it is up is not known. Its health and nodes were asked for; they appear here as they arrive.'),
        h('div.mono.muted', { style: { fontSize: '11px', marginTop: '2px' } }, c.url + (c.via ? `  (via ${c.via})` : ''))),
      h('div.acts', h('button.btn.sm', { onclick: () => refreshNow(true) }, 'Read now'))));
  }
  if (!d.reachable) return connectionBanner(c, () => refreshNow(true));

  const raw = shards.get(c.id);
  const all = Array.isArray(raw) ? raw.map(normalise) : [];
  const idx = state.indices.has(c.id) ? state.indices.get(c.id) : null;
  const alerts = clusterAlerts(openAlertsNow(), c.id);
  const rates = nodeRates(c.id);
  const rev = objId(d);
  const tasks = (load2.get(c.id) || {}).tasks;
  const snapSig = Object.entries(d.snapshots || {}).map(([k, v]) => `${k}:${(v || []).length}:${v && v[0] ? v[0].id : ''}`).join(',');

  // Two regions (0.3.114, the owner): the nodes' status on top, at most 45 % of the height and
  // scrolling inside itself; the shards below in the rest. Both are always drawn, so nothing jumps
  // when a reading lands (app.css .ns-board holds the split).
  return keptBox(`board:${c.id}`, 'div.ns-board', {}, [
    keptBox(`top:${c.id}`, 'div.ns-top', { role: 'region', 'aria-label': 'Cluster and nodes', tabIndex: 0 }, [
    keptBox(`r1:${c.id}`, 'div.ns-r1', {}, [
      built.get(`head:${c.id}`, `${rev}|${objId(c)}|${healthState(d)}|${alerts.count}|${alerts.worst}|${alerts.titles.join('|')}`, () => headCard(c, d, alerts)),
      built.get(`fnodes:${c.id}`, `${rev}|${objId(d.nodes)}`, () => nodesFact(d)),
      built.get(`fidx:${c.id}`, `${objId(idx)}`, () => indicesFact(idx))]),
    // The nodes' status right under the cluster line (0.3.114, the owner: "only show nodes status"
    // on top), so the node table is in view on opening; the cards follow it in the same scroll.
    panel(c, d, idx),
    // Shard allocation, Query pressure, Disk watermark, Disk & dangling indices: kept, so an open
    // "i" in one card outlives a redraw of another.
    keptBox(`r2:${c.id}`, 'div.ns-r2', {}, [allocationCard(c, all, d), pressureCard(c),
      built.get(`wm:${c.id}`, `${objId(d.clusterSettings)}`, () => watermarkCard(c, d)), diskCard(c, d)]),
    keptBox(`r3:${c.id}`, 'div.ns-r3', {}, [
      built.get(`search:${c.id}`, `${rateSig(rates, 'searchPerSec', 'indexPerSec', 'sinceMs', 'why')}|${objId(tasks)}|${(ratesIo.get(c.id) || {}).error || ''}|${readingCount(c.id)}|${gapMs()}`, () => searchCard(c, rates, tasks)),
      built.get(`ld:${c.id}`, `${objId(ldRead.get(c.id))}|${Math.floor(Date.now() / 60000)}`, () => devicesCard(c, ldRead.get(c.id) || null)),
      built.get(`slm:${c.id}`, `${rev}|${objId(d.slm)}|${objId(d.slmStatus)}|${snapSig}|${objId(c)}|${objId(state.defaults)}|${objId(idx)}`, () => slmCardEl(c, d)),
      built.get(`ilm:${c.id}`, `${rev}|${objId(c)}|${objId(idx)}|${objId(state.defaults)}|${Math.floor(Date.now() / 3600000)}`, () => ilmCardEl(c, d, idx))])]),
    shardsRegion(c, d, all, raw)]);
}

/* ------------------------------------ row 1 ------------------------------------ */

const HEALTH_PILL = { green: 'green', yellow: 'yellow', red: 'red', unreachable: 'red', loading: 'grey' };
const HEALTH_WORD = { green: 'Green', yellow: 'Yellow', red: 'Red', unreachable: 'Unreachable', loading: 'loading' };

/**
 * The open alerts for this cluster as a badge in the card's corner: amber for warnings, red when any
 * is critical, nothing when there are none; the titles on hover; a click opens the Alerts page
 * showing this cluster alone.
 */
function alertsBadge(c, a) {
  if (!a.count) return null;
  const tone = a.worst === 'critical' ? 'red' : a.worst === 'high' ? 'high' : LEVEL_TONE[a.worst] || 'yellow';
  const label = `${a.count} open alert${a.count === 1 ? '' : 's'} for ${c.name}`;
  const title = `${label}:\n${a.titles.join('\n')}${a.count > a.titles.length ? `\n…and ${a.count - a.titles.length} more` : ''}`;
  const text = `${a.count} open alert${a.count === 1 ? '' : 's'}`;
  if (!canOpenPage('alerts')) return h(`span.pill.${tone}.ns-alerts`, { title, dataset: { card: 'alerts' } }, text);
  return h(`a.pill.${tone}.ns-alerts`, { href: '#/alerts', title: `${title}\n\nOpen the Alerts page, showing ${c.name} only`, 'aria-label': label, dataset: { card: 'alerts' },
    onclick: (e) => { e.preventDefault(); openClusterAlerts(c.id); } }, text);
}

/** The cluster: name; type · tags · "v 8.15.3"; its address; the alerts badge and the health (board 2A, as the owner edited it). */
function headCard(c, d, alerts) {
  const st = healthState(d);
  const meta = [clusterKind(c).label, ...(c.tags || [])].filter(Boolean);
  const version = d.info && d.info.version && d.info.version.number;
  const why = st === 'unreachable' ? unreachableReason(state.clients.get(c.id)).label : '';
  return h('section.card.ns-head', { dataset: { card: 'cluster' } },
    h('div.ns-head-main',
      h('h2.ns-cname', { title: c.name }, c.name),
      h('span.ns-meta', [...meta, version ? `v ${version}` : null].filter(Boolean).join(' · '),
        version ? null : h('span.muted', `${meta.length ? ' · ' : ''}version not read`)),
      h('span.ns-url.mono', { title: c.url ? `${c.url} — the cluster’s address, as configured` : null }, c.url || h('span.muted', 'no address'))),
    h('div.ns-head-side', alertsBadge(c, alerts),
      h(`span.pill.${HEALTH_PILL[st]}.ns-health`, { title: why || null }, h('i.dot'), HEALTH_WORD[st])));
}

/** A fact card: the figure as its title, one line under it. */
function factCard(id, title, line, lineTitle = null) {
  return h('section.card.ns-fact', { dataset: { card: id } }, h('b.ns-fact-t', title), h('span.muted.ns-fact-s', { title: lineTitle }, line));
}
/**
 * Whether the node list on screen was read (state.js buildClusterData `nodesRead`): true, false
 * (the read failed) or null (not asked yet). Data from before the flag: read when it lists nodes.
 */
const nodesReadOf = (d) => (d.nodesRead === true || d.nodesRead === false ? d.nodesRead
  : d.nodesRead === undefined && Array.isArray(d.nodes) && d.nodes.length ? true : null);
function nodesFact(d) {
  const read = nodesReadOf(d);
  const n = read === true ? nodeCounts(d.nodes) : null;
  if (!n) return factCard('nodes', 'Nodes', read === false ? 'node list could not be read' : read ? 'the cluster returned no node list' : 'node list not read yet');
  return factCard('nodes', `${num(n.total)} node${n.total === 1 ? '' : 's'}`,
    [`${num(n.data)} data`, `${num(n.masterEligible)} master-eligible`, n.masterName ? `master ${n.masterName}` : 'no master', n.uptime ? `up ${n.uptime}` : 'uptime not reported'].join(' · '));
}
function indicesFact(idx) {
  if (!idx) return factCard('indices', 'Indices', 'index list not read yet');
  const t = indexTotals(idx);
  return factCard('indices', `${num(idx.length)} ${idx.length === 1 ? 'index' : 'indices'}`,
    [t.docs === null ? 'documents not reported' : `${compact(t.docs)} documents`, t.size === null ? 'size not reported' : `${bytes(t.size)} on disk`].join(' · '),
    `From the index list: ${[HIDDEN_NOTE, t.note].filter(Boolean).join('; ')}. The size on the Clusters list is every shard the nodes hold, hidden indices included.`);
}

/* ------------------------------------ row 2: Disk watermark ------------------------------------ */

/**
 * Disk watermark (the owner, 0.3.114: "only show Number %"): the cluster's low, high and flood
 * stage as Elasticsearch has them, a number and its short label each — no sentence, no scale, no
 * colour. Which setting, its scope (transient, persistent, Elasticsearch default) and the raw value
 * are in each number's tooltip, so nothing is lost for an auditor; a watermark not reported is a
 * dash, and its tooltip says why. One definition: core/disk-balance.js watermarkSetting and
 * watermarkFigure. When the settings were not read at all, the "i" says what would read them.
 */
function watermarkCard(c, d) {
  const all = clusterWatermarks(d.clusterSettings);
  const unread = all.find((w) => w.state === 'unknown');
  const help = unread ? infoButton({ id: c.name, head: 'disk watermark · not read', label: 'Why the watermarks are not shown', title: 'Why, and what would show them',
    items: [{ title: 'Not read', cause: unread.why, fix: unread.fix || `Read the settings in REST: GET ${CLUSTER_SETTINGS_PATH.slice(1)}`,
      actions: [inRest(c, 'GET', CLUSTER_SETTINGS_PATH, 'Open it in REST', 'Opens the request in the REST console')] }] }) : null;
  return h('section.card.ns-wm', { dataset: { card: 'watermark', state: unread ? 'unknown' : all.every((w) => w.state === 'set') ? 'set' : 'partial' } },
    h('div.ns-small-h', h('b.ns-small-t', 'Disk watermark'), h('span.ns-spacer'), help),
    h('div.ns-wm-grid', ...all.map((w) => {
      const f = watermarkFigure(w);
      return h('div.ns-wm-one', { title: f.title, dataset: { wm: w.name, state: w.state } },
        h('b.ns-wm-v', f.text), h('span.ns-wm-k', f.label));
    })));
}

/* ------------------------------------ row 3: four small cards ------------------------------------ */

/** The small cards' one pattern (board 2A): title + pill | link, the figure, one detail line. */
function smallCard(id, title, pillEl, link, figure, detail, { state: st = null, detailTitle = null, figureTitle = null } = {}) {
  return h('section.card.ns-small', { dataset: st ? { card: id, state: st } : { card: id } },
    h('div.ns-small-h', h('b.ns-small-t', title), pillEl, h('span.ns-spacer'), link),
    h('div.ns-small-f', { title: figureTitle }, figure),
    h('div.muted.ns-small-d', { title: detailTitle || (typeof detail === 'string' ? detail : null) }, detail));
}
const pagePill = (tone, word, title = null) => h(`span.pill.${tone}`, { title }, h('i.dot'), word);
const pageLink = (text, page, c, args = null, title = null) => (canOpenPage(page)
  ? h('a.ns-link', { href: `#/${page}`, title, onclick: (e) => { e.preventDefault(); navigateTo(page, args, { cluster: c.id }); } }, text)
  : null);

/**
 * Search: queries a second and documents indexed a second between the last two readings (one
 * definition, core/node-rates.js), and the searches running over a minute from the Tasks tab's
 * listing — the pill; the "Tasks" link opens that tab.
 */
function searchCard(c, r, tasks) {
  const list = Array.isArray(tasks) ? longRunningSearches(tasks) : undefined;
  const pillEl = list === undefined ? null : list.length ? pagePill('yellow', `${num(list.length)} long-running`,
    list.slice(0, 5).map((t) => `${t.description || '(no description)'} · ${t.node || '?'} · ${dur(t.ms)}`).join('\n')) : null;
  const link = h('a.ns-link', { href: '#/shards', title: 'The Tasks tab above', onclick: (e) => { e.preventDefault(); setTab('tasks'); reveal = '[data-focus="panel"]'; draw(); } }, 'Tasks');
  const err = (ratesIo.get(c.id) || {}).error;
  if (!r.measured) {
    return smallCard('search', 'Search', pillEl, link, '–',
      err ? `not measured: _nodes/stats could not be read (${err})` : r.why ? `not measured: ${r.why}` : measuringText(c), { state: 'measuring' });
  }
  return smallCard('search', 'Search', pillEl, link, `${rateText(r.searchPerSec)} queries/s`,
    `indexing ${r.indexPerSec === null || r.indexPerSec === undefined ? '–' : rateText(r.indexPerSec)} docs/s`,
    { detailTitle: `between the last two readings, ${Math.round(r.sinceMs / 1000)} s apart` });
}

/** Log delay devices: the devices in this cluster's last scheduled run and how many are late (the Log Delay tiles' own figures). */
function devicesCard(c, res) {
  const d = devicesDelay(res, c.id);
  const link = pageLink('Log Delay', 'log-delay', c, { view: 'cluster', cluster: c.id }, `${c.name}’s log delay board`);
  if (!res) return smallCard('devices', 'Log delay devices', null, link, '–', 'reading the last run…', { state: 'reading' });
  if (d.state !== 'ok' && d.state !== 'off') {
    return smallCard('devices', 'Log delay devices', null, link, '–',
      d.state === 'error' ? `log delay not readable: ${d.message}` : d.message, { state: d.state });
  }
  const n = (v) => (v === null || v === undefined ? '–' : countText(v));
  const dot = (colour) => h('i.ns-dot', { style: { background: colour } });
  return smallCard('devices', 'Log delay devices', null, link, `${n(d.inLastRun)} devices`,
    h('span', dot(LD_COLOURS.delay), ` ${n(d.late)} delayed`,
      d.part && d.part.count !== null ? [' · ', dot(LD_COLOURS.part), ` ${n(d.part.count)} part delayed`] : null),
    { state: d.state, detailTitle: d.state === 'off' ? d.message : `last measured ${whenText(d.lastRunAt)} · next ${whenText(d.nextDueAt)}` });
}

const statusDot = (tone, text) => h(`span.q.${tone}.dotted`, h('i.qdot', { 'aria-hidden': 'true' }), text);

/** SLM: the operation pill; the last run of the cluster's log policy; how long, how many indices, which policy. The ▦ log map beside the link. */
function slmCardEl(c, d) {
  const s = slmSummary(d, c, state.defaults);
  const link = h('span.ns-links', logMapButton(c), pageLink('Snapshots', 'snapshots', c, { view: 'summary' }));
  const pillEl = pagePill(s.pill.tone, s.pill.word, s.pill.why || null);
  let figure, detail;
  if (s.kind === 'unused') { figure = h('span.muted', 'not used'); detail = s.note || 'Logs archived by ULM'; }
  else if (s.kind === 'unknown' || s.kind === 'unread') { figure = h('span.muted', 'not known'); detail = s.kind === 'unread' ? 'policies not readable' : (s.why || 'not readable'); }
  else if (s.kind === 'stopped') { figure = statusDot('bad', 'stopped'); detail = 'nothing is snapshotted until SLM is started again'; }
  else if (s.kind === 'none') { figure = statusDot('bad', 'no policy'); detail = `for ${s.note || 'the log indices'}`; }
  else if (!s.status) { figure = h('span.muted', 'never ran'); detail = s.policy || ''; }
  else {
    figure = h('span', { title: s.at ? `${ago(s.at)} · ${dt(s.at)}` : null }, statusDot(s.status === 'Success' ? 'ok' : 'bad', `${(s.headline || s.status).toLowerCase()}${s.at ? ` ${whenText(s.at)}` : ''}`));
    detail = [s.durationMs !== null ? dur(s.durationMs) : null, s.indices !== null ? `${num(s.indices)} ${s.indices === 1 ? 'index' : 'indices'}` : null,
      s.kind === 'ok' && s.failed && s.failed.length ? s.failed.join(', ') : s.policy, s.part ? `takes ${s.takes}` : null].filter(Boolean).join(' · ');
  }
  return smallCard('slm', 'SLM', pillEl, link, figure, detail, { detailTitle: s.why || null });
}

/** ILM: the operation pill; "N / M managed" over the open log indices; past retention and the policy. */
function ilmCardEl(c, d, idx) {
  const s = ilmSummary(d, c, state.defaults, idx);
  const link = pageLink('Indices', 'indices', c);
  const pillEl = pagePill(s.pill.tone, s.pill.word, s.pill.why || null);
  if (!s.known) return smallCard('ilm', 'ILM', pillEl, link, h('span.muted', 'not known'), s.why || 'not readable');
  if (s.state === 'none') return smallCard('ilm', 'ILM', pillEl, link, statusDot('bad', 'no policy'), 'for the log indices');
  const stale = !s.stale.known ? (s.stale.policy ? 'past retention: index list not read' : 'no retention set')
    : s.stale.count ? `${num(s.stale.count)} past ${s.stale.policy} retention (${bytes(s.stale.bytes)})` : `none past ${s.stale.policy} retention`;
  const errs = s.errors === null ? 'errors not known' : s.errors ? `${num(s.errors)} in error` : null;
  return smallCard('ilm', 'ILM', pillEl, link,
    s.managed === null || s.total === null ? h('span.muted', 'not known') : `${countText(s.managed)} / ${countText(s.total)} managed`,
    [stale, errs].filter(Boolean).join(' · '), { figureTitle: ilmNoteTitle(s), detailTitle: !s.stale.known && !s.stale.policy ? 'No live retention is set on this cluster (Edit cluster › Live retention).' : null });
}

/* ------------------------------------ the panel ------------------------------------ */

/** The top region's tab strip and the one table it shows (board 2A): Nodes, Indices, Tasks. */
function panel(c, d, idx) {
  const nodes = d.nodes || [];
  // A node list that was not read (or could not be) is not "0": the tab says '–'.
  const nodesRead = nodesReadOf(d);
  const nodesKnown = Array.isArray(d.nodes) && nodesRead === true;
  const tasksBody = loadBody(c);
  const counts = {
    nodes: nodesKnown ? num(nodes.length) : '–',
    indices: idx ? num(idx.length) : '–',
    tasks: tasksBody ? num(tasksBody.count) : '–',
  };
  const strip = keptBox(`tabs:${c.id}`, 'div.ns-tabs', { role: 'tablist', 'aria-label': 'Tables' }, TABS.map((t) =>
    built.get(`tab:${t.id}`, `${tab === t.id}|${counts[t.id]}`, () => h('button.ns-tab', {
      type: 'button', role: 'tab', id: `ns-tab-${t.id}`, 'aria-selected': String(tab === t.id), 'aria-controls': 'ns-panel-body',
      tabIndex: tab === t.id ? 0 : -1, dataset: { tab: t.id },
      onclick: () => setTab(t.id),
      onkeydown: (e) => {
        const i = TABS.findIndex((x) => x.id === t.id);
        const to = e.key === 'ArrowRight' ? TABS[(i + 1) % TABS.length] : e.key === 'ArrowLeft' ? TABS[(i + TABS.length - 1) % TABS.length] : null;
        if (to) { e.preventDefault(); setTab(to.id); }
      },
    }, t.label, h('span.ns-tab-n', counts[t.id])))));
  // The Nodes tab's body is the place a link to the nodes lands (data-focus="nodes"), drawn or not yet.
  const body = tab === 'nodes' ? (nodesKnown && nodes.length ? nodesBody(c, d) : focusable(h('div.ns-nodes', empty(nodesRead === false ? 'The node list could not be read: the cluster did not answer _cat/nodes.' : nodesKnown ? 'The cluster did not return a node list.' : 'The node list has not been read yet')), 'nodes'))
    : tab === 'indices' ? indicesBody(c, idx)
    : tasksBody ? tasksBody.node : empty('No tasks, thread pools or pending cluster tasks were reported.', { detail: loading.has(c.id) ? 'Loading…' : null });
  return focusable(keptBox(`panel:${c.id}`, 'section.card.ns-panel', {}, [strip,
    keptBox(`pbody:${c.id}`, 'div.ns-panel-body', { id: 'ns-panel-body', role: 'tabpanel' }, [body])]), 'panel');
}

/** The Indices tab: unhealthy first (red, then yellow), then by size. */
const INDEX_ROWS = 300;
const HEALTH_CLASS = { red: 'bad', yellow: 'warn', green: 'ok' };
const figureCell = (r, v, fmt) => (v === null || v === undefined ? h('span.muted', { title: figureWhy(r) }, 'not reported') : fmt(v));
function indicesBody(c, idx) {
  if (!idx) return empty('The index list has not been read yet');
  const rows = unhealthyFirst(idx);
  if (!rows.length) return empty('No indices');
  const sig = `${objId(idx)}|${rows.length}`;
  return built.get(`itbl:${c.id}`, sig, () => h('div.ns-nodes',
    h('table.tbl.ns-itbl',
      h('thead', h('tr', h('th', { title: 'Unhealthy first (red, then yellow), then by size' }, 'Index'), h('th', 'Health'), h('th.num', 'Docs'), h('th.num', 'Size'), h('th.num', 'Shards'))),
      h('tbody', ...rows.slice(0, INDEX_ROWS).map((r) => {
        const hk = String(r.health || '').toLowerCase();
        const sh = indexShards(r);
        return h('tr', { dataset: { index: r.index } },
          h('td.mono', { title: r.index }, h('span.ns-name', r.index)),
          h('td', h(`span.q.${HEALTH_CLASS[hk] || 'ok'}`, hk ? hk[0].toUpperCase() + hk.slice(1) : h('span.muted', 'unknown'))),
          h('td.num', figureCell(r, r.docs, compact)),
          h('td.num', figureCell(r, r.size, bytes)),
          h('td.num', sh === null ? h('span.muted', '–') : num(sh)));
      }),
      rows.length > INDEX_ROWS ? h('tr.ns-more', h('td', { colspan: 5 }, h('span.muted', `…and ${num(rows.length - INDEX_ROWS)} more — `),
        pageLink('All indices', 'indices', c) || 'the Indices page lists them')) : null))));
}

/** A task running longer than this is worth looking at rather than scrolling past. */
const SLOW_TASK_MS = 30000;
/** Slow tasks listed at first, and the lines a task's detail (its whole query) is cut to. */
const SLOW_ROWS = 5;
let slowAll = false;
/** The details opened in full, by their text: page state, so a push from the core (which redraws
 *  the card) does not fold an opened query back to five lines. */
const openDetails = new Set();
function toggleDetail(text) {
  if (openDetails.has(text)) openDetails.delete(text); else openDetails.add(text);
  draw();
}

/**
 * What the cluster is doing right now, and whether it is coping.
 *
 * Three readings that answer different halves of "is it busy or is it struggling".
 * Active and queued work says busy. Rejected work says struggling — a thread pool only
 * rejects once its queue is full, so a non-zero number there is dropped work, not slow
 * work. Pending cluster tasks say the master is behind, which looks like everything
 * being slow for reasons nothing else explains.
 *
 * The long-running list excludes the perpetual ones (core/node-rates.js PERPETUAL — the
 * same rule the Query pressure card's task count follows).
 */
function loadBody(c) {
  const got = load2.get(c.id);
  if (!got) return null;
  // Arrays or nothing. A cluster that does not have one of these endpoints answers with
  // whatever its router does for an unknown path, and an object here reaches .filter as a
  // crash rather than as a missing card.
  const arr = (v) => (Array.isArray(v) ? v : []);
  const tasks = arr(got.tasks);
  const pools = arr(got.pools);
  const pending = arr(got.pending);
  if (!tasks.length && !pools.length && !pending.length) return null;

  const real = tasks.filter((t) => !PERPETUAL.test(`${t.action} ${t.type}`));
  const slow = real
    .map((t) => ({ ...t, ms: Number(t.running_time_ns || 0) / 1e6 }))
    .filter((t) => t.ms >= SLOW_TASK_MS)
    .sort((a, b) => b.ms - a.ms);

  const rejected = pools.reduce((n, p) => n + (Number(p.rejected) || 0), 0);
  const queued = pools.reduce((n, p) => n + (Number(p.queue) || 0), 0);
  const active = pools.reduce((n, p) => n + (Number(p.active) || 0), 0);

  const poolTrs = pools
    .filter((p) => Number(p.active) || Number(p.queue) || Number(p.rejected))
    .map((p) => h('tr',
      h('td', p.node_name), h('td.mono', p.name),
      h('td.num', num(Number(p.active) || 0)),
      h('td.num', num(Number(p.queue) || 0)),
      h('td.num', Number(p.rejected)
        ? h('b', { style: { color: 'var(--critical-ink)' } }, num(Number(p.rejected)))
        : '0'),
      h('td.num.muted', num(Number(p.completed) || 0))));

  const health = rejected ? { label: 'rejecting work', cls: 'red' }
    : pending.length > 5 ? { label: 'master behind', cls: 'yellow' }
    : slow.length ? { label: 'slow work running', cls: 'yellow' }
    : queued ? { label: 'busy', cls: 'yellow' }
    : { label: 'idle', cls: 'green' };

  return {
    count: real.length,
    sub: `${num(real.length)} task(s) · ${num(active)} active · ${num(queued)} queued · `
       + `${num(rejected)} rejected since node start · ${num(pending.length)} pending state change(s)`,
    node: h('div', { style: { display: 'grid', gap: '10px' } },
      // The state and what it means share a line. An idle cluster is one fact, and it
      // was taking two rows: a pill, then a sentence under it in the empty half.
      h('div', { style: { display: 'flex', gap: '9px', alignItems: 'center', flexWrap: 'wrap' } },
        pill(health.label, health.cls),
        rejected
          ? h('span.muted', { style: { fontSize: '11.5px' } },
              'a thread pool only rejects once its queue is full — this is dropped work, not slow work')
          : null,
        slow.length
          ? null
          : h('span.muted', { style: { fontSize: '12px' } },
              real.length ? 'Nothing has been running long enough to be worth a look.'
                          : 'No tasks in flight.')),

      slow.length
        ? h('div',
            h('div.muted', { style: { fontSize: '11px', marginBottom: '3px' } },
              `running longer than ${Math.round(SLOW_TASK_MS / 1000)}s`),
            table(['Action', 'Node', { label: 'Running', num: true }, 'Detail'],
              // Compact (the owner, 0.3.80: a search's whole query filled eight screens): the
              // five longest, each detail cut to SLOW_DETAIL_LINES lines — a click on it shows
              // all of it, and its tooltip has it too; "Show all" lists the rest.
              slow.slice(0, slowAll ? 10 : SLOW_ROWS).map((t) => h('tr.slow-task',
                h('td.mono', { style: { fontSize: '11px' } }, t.action),
                h('td', t.node),
                h('td.num', h('b', { style: { color: t.ms > 300000 ? 'var(--critical-ink)' : 'var(--warning-ink)' } },
                  t.running_time)),
                h('td.muted.slow-detail', { style: { fontSize: '11px' } },
                  h(`div.slow-detail-text${openDetails.has(t.description || '') ? '.open' : ''}`, {
                    title: t.description || '', tabIndex: 0, role: 'button', 'aria-expanded': String(openDetails.has(t.description || '')),
                    'aria-label': openDetails.has(t.description || '') ? 'Task detail — press to cut it to five lines' : 'Task detail — press to show all of it',
                    onclick: () => toggleDetail(t.description || ''),
                    onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); toggleDetail(t.description || ''); } },
                  }, t.description || '')))),
              { emptyText: '' }),
            slow.length > SLOW_ROWS
              ? h('button.btn.sm.slow-more', { type: 'button', onclick: () => { slowAll = !slowAll; draw(); } },
                  slowAll ? `Show the ${SLOW_ROWS} longest` : `Show all ${Math.min(slow.length, 10)}`)
              : null)
        : null,

      poolTrs.length
        ? h('div',
            h('div.muted', { style: { fontSize: '11px', marginBottom: '3px' } }, 'thread pools with work'),
            table(['Node', 'Pool', { label: 'Active', num: true }, { label: 'Queued', num: true },
                   { label: 'Rejected', num: true }, { label: 'Completed', num: true }], poolTrs))
        : null,

      pending.length
        ? h('div.banner.warn', { style: { margin: 0 } },
            h('div', h('div.ttl', `${num(pending.length)} cluster-state change(s) waiting on the master`),
              h('div.mono', { style: { fontSize: '11px' } },
                pending.slice(0, 4).map((t) => `${t.source} (${t.time_in_queue || ''})`).join(' · '))))
        : null),
  };
}

/**
 * The Nodes tab: everything _cat/nodes knows, one 32 px line per node, busiest first (CPU, then
 * heap — core/cluster-overview.js busiestFirst): name, IP, roles, the usage bars (heap, RAM, CPU,
 * load), the node's disk as its bar and share then Used, Free and Total as columns of their own
 * (the owner, 0.3.101), the shards it holds, its version and uptime. Rows of nodes that hold data
 * are tinted. The levels are the one definition (core/nodes-shards.js USAGE_THRESHOLDS, through
 * common.js usageBar); the heap's tooltip says the line it is coloured by.
 */
function nodesBody(c, d) {
  const nodes = busiestFirst(d.nodes || []);
  const alloc = (d.disk && d.disk.nodes) || [];
  const coreMap = coresFor(c.id);
  // _cat gives strings; an empty one is "not reported", which is not 0 %.
  const pctOf = (v) => (v === '' || v === null || v === undefined ? NaN : Number(v));

  const trs = nodes.map((n) => {
    const a = alloc.find((x) => x.node === n.name) || {};
    const used = Number(n['disk.used']) || Number(a['disk.used']) || 0;
    const total = Number(n['disk.total']) || Number(a['disk.total']) || 0;
    // Free is core/cluster-boxes.js nodeFreeBytes, the figure the Clusters list shows too.
    const free = nodeFreeBytes({ 'disk.total': total || null, 'disk.used': n['disk.used'] || a['disk.used'] || null, 'disk.avail': n['disk.avail'] || a['disk.avail'] });
    const p = total ? (used / total) * 100 : NaN;
    const heap = pctOf(n['heap.percent']);
    const heapCur = Number(n['heap.current']), heapMax = Number(n['heap.max']);
    const isMaster = String(n.master || '').trim() === '*';
    const holdsData = isDataNode(nodeRoles(n['node.role']));
    return h(`tr${holdsData ? '.ns-data' : ''}`, { dataset: { node: n.name } },
      h('td', h('span.ns-name', { title: n.id ? `${n.name} · node id ${n.id}` : n.name }, n.name),
        isMaster ? h('span.ns-master', { title: 'The elected master' }, pill('master', 'blue')) : null),
      h('td.mono', { style: { fontSize: '11px' } }, n.ip || h('span.muted', '–')),
      h('td', h('span.mono', { style: { fontSize: '11px' }, title: roleTitle(n['node.role']) },
        n['node.role'] || '–')),
      h('td.num', usageBar(heap, 'heap', isFinite(heapCur) && isFinite(heapMax)
        ? `heap ${heap}% — ${bytes(heapCur)} of ${bytes(heapMax)}` : `heap ${heap}%`)),
      h('td.num', usageBar(pctOf(n['ram.percent']), 'load', `RAM ${n['ram.percent']}% in use on the host`)),
      h('td.num', usageBar(pctOf(n.cpu), 'load', `CPU ${n.cpu}% (the process, over the last sample)`)),
      h('td.num', loadCell(n, coreMap ? coreMap.get(n.name) : undefined)),
      h('td', diskBar(used, total, p)),
      ...diskSizes(used, total, free).map((v) => h('td.num', v)),
      h('td.num', a.shards === undefined || a.shards === '' ? h('span.muted', { title: 'Not in _cat/allocation' }, '–') : num(Number(a.shards))),
      h('td.muted', { style: { fontSize: '11.5px' } }, n.version || ''),
      h('td.muted', n.uptime || ''));
  });

  return focusable(h('div.ns-nodes', table(['Node', 'IP', 'Roles', { label: 'Heap', num: true, title: HEAP_TITLE }, { label: 'RAM', num: true },
                { label: 'CPU', num: true }, { label: 'Load 1m/5m', num: true }, { label: 'Disk', title: 'This node\'s disk: its data path, in use (_cat/nodes disk.used of disk.total)' },
                { label: 'Used', num: true, title: 'Disk used on the node: the whole data-path filesystem, Elasticsearch and anything else on it (_cat/nodes disk.used)' },
                { label: 'Free', num: true, title: 'Disk free on the node: total minus used' },
                { label: 'Total', num: true, title: 'Disk size of the node\'s data path (_cat/nodes disk.total)' },
                { label: 'Shards', num: true, title: 'Shards on the node (_cat/allocation)' }, 'Version', 'Uptime'],
    trs, {
      // A cluster with no nodes is not a thing. An empty list here means the call did
      // not come back with one, so it says that rather than implying an empty cluster.
      emptyText: empty('The cluster answered, but listed no nodes.', {
        detail: h('span.mono', 'GET /_cat/nodes returned nothing'),
        actions: [h('button.btn.sm.primary', { onclick: () => refreshNow(true) }, 'Retry'),
                  h('button.btn.sm', { onclick: () => navigateTo('settings') }, 'Check credentials')],
      }),
    })), 'nodes');
}

/**
 * Load 1m / 5m. A load average is not a percentage; what makes it one is the node's
 * processor count — 3.5 is idle on 32 cores and saturated on 2 — so the bar is load 1 m over
 * the cores `_nodes/os` reported, capped at 100 %. Without that count there is no bar, only
 * the figures: a scale guessed is a measurement nobody took (unknown is not zero).
 */
function loadCell(n, coreCount) {
  const text = `${n.load_1m || '–'} / ${n.load_5m || '–'}`;
  const p = loadPercent(n.load_1m, coreCount);
  if (p === null) {
    return h('span.muted.use-num', { title: `load 1 m / 5 m${n.load_1m ? ' — the node did not report its processor count, so there is no scale to draw it on' : ''}` }, text);
  }
  return usageBar(p, 'load', `load 1 m over ${num(coreCount)} cores: ${p.toFixed(0)} % · 5 m ${n.load_5m || '–'}`, { text });
}

/** Disk as the same bar and its share; the sizes are the Used, Free and Total columns (diskSizes). */
function diskBar(used, total, p) {
  if (!total) return h('span.muted', { title: 'The node did not report its disk' }, '–');
  return usageBar(p, 'disk', `disk ${pct(p, 1, ' ')} — ${bytes(used)} of ${bytes(total)} used · ${bytes(total - used)} free`, { digits: 0 });
}
/**
 * Used, free and total for the node's own columns. Free is nodeFreeBytes (total minus used, else
 * disk.avail), the Overview's figure; a figure the node did not report is "–", never 0.
 */
function diskSizes(used, total, free) {
  const dash = () => h('span.muted', '–');
  if (!total) return [dash(), free === null ? dash() : bytes(free), dash()];
  return [bytes(used), free === null ? dash() : bytes(free), bytes(total)];
}

/**
 * The letters _cat/nodes uses for roles, spelled out.
 *
 * "cdfhilmrstw" is not readable, and the difference between a node that holds data and
 * one that only coordinates is the first thing you want when a shard will not place.
 */
const ROLE_LETTERS = {
  c: 'cold', d: 'data', f: 'frozen', h: 'hot', i: 'ingest', l: 'machine learning',
  m: 'master-eligible', r: 'remote cluster client', s: 'content', t: 'transform',
  v: 'voting only', w: 'warm', '-': 'coordinating only',
};
function roleTitle(letters) {
  return [...String(letters || '')].map((x) => ROLE_LETTERS[x] || x).join(', ');
}

/* ------------------------------- shard allocation ------------------------------- */

/**
 * Where the shards stand: THE split, cluster health's (core/cluster-detail.js shardAllocation) —
 * the one the Clusters expanded row, the Clusters list and Play read. `_cat/shards` (`all`) is the
 * detail only: the unassigned reasons and the Shards tab. Health not read yet: `known: false` and
 * "not read yet", never 0 and never "all assigned".
 *   { known, assigned, moving, unassigned, total, sub }
 */
export function shardMix(all, d) {
  const a = shardAllocation(d && d.health);
  if (!a) return { known: false, assigned: null, moving: null, unassigned: null, total: null, sub: 'not read yet' };
  // The one wording (core/cluster-detail.js shardSummary; the hover card's pill says the same).
  const sub = shardSummary(a);
  return { known: true, assigned: a.assigned, moving: a.moving, unassigned: a.unassigned, total: a.total, noTotal: a.noTotal, sub };
}

/** The Shard allocation and Query pressure cards are the compact kind (app.css .ns-compact): tighter, smaller figures. */
function snug(el) { el.classList.add('ns-compact'); return el; }

/** How the allocation switch's values read on the control. */
const ALLOC_LABEL = { all: 'on', primaries: 'primaries only', new_primaries: 'new primaries only', none: 'off' };

/**
 * Shard allocation: a half-circle gauge (lib/charts.js splitGauge, half: assigned green from
 * the start, moving blue, unassigned pink at the end; the assigned share inside the arc and
 * "N of M shards assigned" under it), the three counts side by side beside it as edge tiles (the
 * unassigned one carries the reasons and a "show" that narrows the table), and in the header the
 * allocation switch. Nothing else: the owner's cut. Compact (0.3.71, app.css .ns-compact).
 */
function allocationCard(c, all, d) {
  const mix = shardMix(all, d);
  const segments = [
    { key: 'started', label: 'assigned', value: mix.assigned, color: STATUS.good },
    { key: 'moving', label: 'moving', value: mix.moving, color: 'var(--chart-info)' },
    { key: 'unassigned', label: 'unassigned', value: mix.unassigned, color: STATUS.critical },
  ];
  const reasons = unassignedByReason(all);
  // The reasons come from the shard listing; when it is not read, lists none, or lists fewer
  // unassigned shards than the cluster counts, say so rather than let the two counts look like one.
  const listed = reasons.reduce((n, r) => n + r.count, 0);
  const reasonWords = !reasons.length ? 'reasons not listed yet (the shard listing)'
    : `${listed !== mix.unassigned ? `${num(listed)} listed: ` : ''}${reasons.map((r) => `${r.reason.replace(/_/g, ' ').toLowerCase()} ${num(r.count)}`).join(' · ')}`;
  // The shards each node holds are the node table's Shards column (one place).

  const body = !mix.known
    ? h('div.muted.ns-alloc-unread', { style: { fontSize: '11.5px' } }, 'Cluster health not read yet: assigned, moving and unassigned are not known, not zero.')
    : mix.total === null
      ? h('div.ns-alloc-tiles',
          edgeTile('–', 'assigned', { edge: STATUS.good, title: `Not known: ${mix.noTotal}` }),
          edgeTile(num(mix.moving), 'moving', { edge: 'var(--chart-info)', title: mix.moving ? `${num(mix.moving)} relocating or initialising` : 'no shard is relocating or initialising' }),
          edgeTile(num(mix.unassigned), 'unassigned', { edge: STATUS.critical, alert: mix.unassigned > 0,
            title: mix.unassigned ? `unassigned, by reason: ${reasonWords}` : 'no shard is unassigned' }))
    : !mix.total
      ? h('div.muted', { style: { fontSize: '11.5px' } }, 'The cluster reports no shards.')
      : h('div',
        h('div.ns-alloc',
          // Compact (0.3.71): 120 wide (60 % of the 200 it was), stroke 12, a 20 px figure; the
          // "N of M shards assigned" line under the gauge, which is too narrow to hold it.
          splitGauge(segments, { total: mix.total, format: (v) => num(v), half: true, width: 120, stroke: 12, legend: false,
            centreLabel: 'shards', centre: { big: sharePct(mix.assigned, mix.total), bigPx: 20, smallBelow: true,
              small: `${num(mix.assigned)} of ${num(mix.total)} shards assigned` } }),
          h('div.ns-alloc-tiles',
            edgeTile(num(mix.assigned), 'assigned', { edge: STATUS.good, title: `${num(mix.assigned)} shards assigned and settled (cluster health)` }),
            edgeTile(num(mix.moving), 'moving', { edge: 'var(--chart-info)', title: mix.moving ? `${num(mix.moving)} relocating or initialising` : 'no shard is relocating or initialising',
              extra: mix.moving ? null : h('span', 'none') }),
            edgeTile(num(mix.unassigned), 'unassigned', { edge: STATUS.critical, alert: mix.unassigned > 0,
              title: mix.unassigned ? `unassigned, by reason: ${reasonWords}` : 'every shard is placed',
              extra: mix.unassigned ? [h('span', reasonWords),
                h('button.btn.sm.ghost', { title: 'Show only the unassigned shards, in the shard list below', onclick: () => { showUnassigned(); draw(); } }, 'show')] : null }))));

  return snug(card('Shard allocation', mix.known && mix.total ? `${num(mix.total)} shards · ${mix.sub}` : mix.sub, body, [allocationControl(c)]));
}

/**
 * The allocation switch: `cluster.routing.allocation.enable` as read (transient over persistent
 * over default), and a menu of the four values. Choosing one is a write through the same gate
 * as Move… and Retry failed allocations: choosing one asks to allow writes when they are locked
 * (core/writes.js ensureWrites). Disabled, with the reason in its title, only for a role that
 * cannot write. "Not known" when the setting could not be read — never a guess.
 */
function allocationControl(c) {
  const e = alloc.get(c.id);
  const s = e && e.setting;
  const text = s ? `Allocation: ${ALLOC_LABEL[s.value] || s.value}`
    : e && e.inflight ? 'Allocation: reading…'
    : 'Allocation: not known';
  const read = s ? `cluster.routing.allocation.enable = ${s.value} (${s.source} setting)`
    : e && e.error ? `cluster.routing.allocation.enable could not be read: ${e.error}`
    : 'cluster.routing.allocation.enable — not read yet';
  const locked = !roleMayWrite() ? `Your role (${state.caller.role}) reads clusters only — an ElasticPro admin changes allocation (EP-110)`
    : null;
  const btn = rowMenu(() => [
    { hint: 'cluster.routing.allocation.enable — which shards Elasticsearch may place or move. Written as a persistent setting.' },
    ...ALLOCATION_VALUES.map((v) => ({
      label: `${ALLOC_LABEL[v]} (${v})`, disabled: !!(s && s.value === v), note: s && s.value === v ? 'current' : null,
      title: ALLOCATION_MEANING[v], onClick: () => setAllocation(c, v),
    })),
  ], { label: `${text} ▾`, title: locked ? `${read} · ${locked}` : read, trigger: 'button.btn.sm.menu-trigger.ns-alloc-btn', menuLabel: 'Shard allocation' });
  if (locked) { btn.disabled = true; btn.setAttribute('aria-disabled', 'true'); }
  btn.dataset.allocation = s ? s.value : 'unknown';
  return btn;
}

/** Switch `cluster.routing.allocation.enable`: the gate, the consequence in words, then the write. */
async function setAllocation(c, v) {
  if (!(await ensureWrites())) return;
  const ok = await confirmDialog(`Switch shard allocation to ${ALLOC_LABEL[v]}?`,
    `cluster.routing.allocation.enable: ${v}\n\n${ALLOCATION_MEANING[v][0].toUpperCase()}${ALLOCATION_MEANING[v].slice(1)}.\n\n`
    + `Written to ${c.name} as a persistent cluster setting; it stays until it is changed again.`,
    { yes: `set ${v}`, danger: v !== 'all' });
  if (!ok) return;
  try {
    const cur = alloc.get(c.id);
    const r = await client(c.id).setAllocationEnable(v, !!(cur && cur.setting && cur.setting.source === 'transient'));
    if (r && r.acknowledged === false) throw new Error('Elasticsearch did not acknowledge it');
    toast(`Shard allocation: ${ALLOC_LABEL[v]}`, 'ok', 5000, { meta: c.name, detail: [`cluster.routing.allocation.enable = ${v}`] });
    await loadAllocation(c, true);
    if (v === 'all') await load(c);
  } catch (e) {
    toast('Could not change shard allocation', 'err', 12000, { meta: c.name, detail: [e.message] });
  }
}

/* -------------------------------- query pressure -------------------------------- */

/**
 * Query pressure: a pill in the header — No pressure / Under pressure, by the one rule in
 * core/node-rates.js pressureState — and four tiles: rejected, breaker trips, search queue,
 * write queue, each with its breakdown in the tooltip. Before two readings exist the card
 * says it is measuring; nothing is shown as zero that was not measured.
 */
function pressureCard(c) {
  const r = nodeRates(c.id);
  const ps = pressureState(r);
  const io = ratesIo.get(c.id);
  const sizes = sizesFor(c.id);
  const nodeCount = ((state.data.get(c.id) || {}).nodes || []).length;
  const fmt = (v) => (v === null || v === undefined ? '–' : num(v));
  const poolText = (pool) => {
    const z = sizes && sizes[pool];
    if (!z || !z.nodes) return 'pool size not read';
    if (z.size === null) return `pool sizes differ across the ${num(z.nodes)} nodes`;
    return `of ${z.size === -1 ? 'an unbounded queue' : num(z.size)} per node · ${num(z.nodes)} node${z.nodes === 1 ? '' : 's'}`;
  };
  const headPill = ps.state === 'unknown' ? pill(r.measured || r.why ? 'not measured' : 'measuring', 'grey')
    : ps.state === 'pressure' ? pill('Under pressure', 'red') : pill('No pressure', 'green');
  const note = r.measured
    ? `between the last two polls, ${Math.round(r.sinceMs / 1000)} s apart${[...ps.why, ...ps.missing].map((x) => ` · ${x}`).join('')}`
    : io && io.error ? `could not read _nodes/stats: ${io.error}`
    : r.why ? `not measured: ${r.why}`
    : measuringText(c);
  const by = r.rejectedBy || {}, tb = r.tripsBy || {};
  return snug(card('Query pressure', 'last two polls',
    h('div',
      h('div.ns-pressure',
        edgeTile(r.searchLatencyMs === null || r.searchLatencyMs === undefined ? '–' : `${num(Math.round(r.searchLatencyMs))} ms`, 'per search', {
          title: `the average time a search took between the last two polls${r.measured ? '' : ' · not measured yet'}` }),
        edgeTile(fmt(r.rejected), 'rejected', { alert: r.rejected > 0,
          title: `rejected between the last two polls — search ${fmt(by.search)} · write ${fmt(by.write)} · bulk ${fmt(by.bulk)}${r.measured ? '' : ' · not measured yet'}` }),
        edgeTile(fmt(r.breakerTrips), 'breaker trips', { alert: r.breakerTrips > 0,
          title: `breaker trips between the last two polls — parent ${fmt(tb.parent)} · request ${fmt(tb.request)} · fielddata ${fmt(tb.fielddata)}${r.measured ? '' : ' · not measured yet'}` }),
        edgeTile(fmt(r.searchQueue), 'search queue', { alert: r.queueSustained && r.searchQueue > 0,
          title: `search requests queued now across the nodes · ${poolText('search')}${nodeCount ? ` · ${num(nodeCount)} nodes in the cluster` : ''}` }),
        edgeTile(fmt(r.writeQueue), 'write queue', { alert: r.queueSustained && r.writeQueue > 0,
          title: `write requests queued now across the nodes · ${poolText('write')}` })),
      h('div.ns-note', note)),
    [headPill]));
}


/* ------------------------------- disk and dangling ------------------------------- */

/**
 * The cluster's disk as one ring (core/nodes-shards.js diskUse): index data, what is in use but is
 * not index data, and free, the share in use in its middle; used, free and total in its line. The
 * dangling indices (which are part of "not index data") are ONE line (0.3.114, the owner: disk
 * details only, no index names by default): their count as a link that opens the dialog listing
 * them, "no dangling indices" as plain text, or why they could not be read.
 */
function diskCard(c, d) {
  const io = diskInfo.get(c.id) || null;
  // The ring and the fullest node: core/nodes-shards.js diskRing, the one definition the Clusters expanded row draws too.
  const { u, known, drawn: ringDrawn, inUse, fullest } = diskRing(d.disk && d.disk.nodes);
  const share = (v) => (u.total && v !== null ? sharePct(v, u.total, 1, ' ') : '');
  const parts = [
    { label: 'Index data', value: u.indices, color: 'var(--chart-info)' },
    { label: 'Not index data', value: u.notIndices, color: 'var(--series-2)' },
    { label: 'Free', value: u.free, color: 'var(--surface-3)' },
  ];
  const drawn = ringDrawn ? parts : [];
  // Two figures, each named (they differ): the cluster's disk (every node's data path summed, the
  // ring) and the fullest node (the Nodes tab's Disk column, highest).
  const sub = [known ? `cluster disk ${bytes(u.used)} of ${bytes(u.total)} in use` : 'cluster disk not known',
    fullest ? `fullest node ${fullest.name} ${pct(fullest.percent, 0, ' ')}` : null].filter(Boolean).join(' · ');
  return focusable(snug(card('Disk & dangling indices', sub,
    h('div.ns-disk',
      // 72 px, the legend beside it (0.3.112): the card stays about as tall as the three beside it.
      ringGauge(drawn, { total: u.total || 0, size: 72, stroke: 13, centre: known ? pct(inUse, 0, '') : '–',
        label: parts.map((p) => `${p.label} ${p.value === null ? 'not known' : bytes(p.value)}`).join(', ') }),
      h('div.ns-disk-legend', ...parts.map((p) => h('div', { title: `${p.label}: ${p.value === null ? 'not known' : `${bytes(p.value)}${share(p.value) ? ` · ${share(p.value)} of the cluster disk` : ''}`}` },
        h('i', { style: { background: p.color } }), h('span', p.label),
        h('b', p.value === null ? '–' : bytes(p.value)), h('span.muted', share(p.value))))),
      h('div.ns-disk-dangling', danglingBody(c, io))),
    [diskHelp(c)])), 'dangling');
}

/** A node's name for a /_dangling node id (its whole id; _cat/nodes gives its first characters): only when exactly one node's id begins it. */
function danglingNodeName(c) {
  const nodes = (state.data.get(c.id) || {}).nodes || [];
  return (id) => { const m = nodes.filter((n) => n.id && String(id).startsWith(n.id)); return m.length === 1 ? m[0].name : id; };
}

/**
 * The dangling indices as a table, for the dialog: Index (its UUID in the tooltip), Created, On
 * node, and the "i" with the fix. `beforeRest` runs before an "i" opens the REST console (the
 * dialog closes itself first, or it would stay over the console).
 */
function danglingTable(c, list, beforeRest = null) {
  const nameOf = danglingNodeName(c);
  const on = (x) => (x.node_ids || []).map(nameOf).join(', ') || '–';
  const rows = list.map((x) => h('tr',
    h('td', h('span.ns-name', { title: `${x.index_name} · UUID ${x.index_uuid}` }, x.index_name)),
    h('td.muted', x.creation_date_millis ? new Date(Number(x.creation_date_millis)).toISOString().slice(0, 10) : '–'),
    h('td', on(x)),
    h('td', danglingHelp(c, x, beforeRest))));
  return table(['Index', 'Created', 'On node', ''], rows);
}

/** Every dangling index of the cluster, in a dialog (the card shows only their count). Fits a phone: no UUID column. */
export function danglingDialog(c, dang = danglingFor(c.id)) {
  const list = (dang && dang.indices) || [];
  let close = null;
  const partly = dang && dang.failed ? ` · ${num(dang.failed)} node${dang.failed === 1 ? '' : 's'} did not answer, so there may be more` : '';
  return modal(`Dangling indices · ${c.name}`,
    `${num(list.length)} on the nodes' disks, not in the cluster state${partly}${dang && dang.at ? ` · checked ${ago(dang.at)}` : ''} · Elasticsearch does not report their size`,
    [h('div.ns-nodes.ns-dangling-all', danglingTable(c, list, () => { if (close) close(null); }))],
    (ctx) => { close = ctx.done; return [h('span', { style: { flex: '1' } }), h('button.btn', { type: 'button', onclick: () => ctx.done(null) }, 'Close')]; },
    { width: '720px', cls: 'ns-dangling-dlg' });
}

/**
 * The dangling line (pure in what it says): a count that opens the dialog; "no dangling indices"
 * as plain text; when some nodes did not answer, that there may be more (or some); and when the
 * list could not be read, that it could not — never "none" (unknown is not zero).
 */
export function danglingLine(dang, io) {
  if (!dang && io && io.inflight) return { kind: 'checking', text: 'Checking for dangling indices…' };
  if (!dang) {
    return io && io.problem ? { kind: 'unread', text: 'Dangling indices could not be read', note: io.problem.why }
      : { kind: 'unchecked', text: 'Dangling indices not checked yet', note: 'press ↻ in the top bar' };
  }
  const n = dang.indices.length;
  const failed = dang.failed ? `${num(dang.failed)} node${dang.failed === 1 ? '' : 's'} did not answer, so there may be ${n ? 'more' : 'some'}` : null;
  if (!n) return { kind: 'none', text: failed ? 'no dangling indices found' : 'no dangling indices', warn: failed };
  return { kind: 'some', count: n, text: `${num(n)} dangling ${n === 1 ? 'index' : 'indices'}`, warn: failed };
}

/** The dangling line, drawn: danglingLine's words, the count as a link to the dialog. */
function danglingBody(c, io) {
  const dang = danglingFor(c.id);
  const say = danglingLine(dang, io);
  const asked = dang ? `${dang.answered === null || dang.answered === undefined ? '' : `${num(dang.answered)} node${dang.answered === 1 ? '' : 's'} answered · `}checked ${ago(dang.at)}` : '';
  const warn = say.warn ? h('b.ns-dangling-warn', ` · ${say.warn}`) : null;
  const when = dang ? h('span.muted', { title: `${asked} · Elasticsearch does not report their size` }, ` · checked ${ago(dang.at)}`) : null;
  if (say.kind === 'checking') return h('div.ns-dangling.muted', { dataset: { dangling: say.kind } }, say.text);
  if (say.kind === 'unread' || say.kind === 'unchecked') {
    return h('div.ns-dangling', { dataset: { dangling: say.kind } }, h('b', say.text), h('span.muted', ` · ${say.note}`));
  }
  if (say.kind === 'none') return h('div.ns-dangling', { dataset: { dangling: say.kind } }, h('span', say.text), warn, when);
  return h('div.ns-dangling', { dataset: { dangling: say.kind } },
    h('button.ns-dangling-link', { type: 'button', 'aria-haspopup': 'dialog',
      title: `The ${say.text} in a dialog: name, created, node, and the fix for each`, onclick: () => danglingDialog(c, dang) }, say.text),
    warn, when);
}

const inRest = (c, method, path, label, title, before = null) => h('button.btn.sm', { title, onclick: () => { if (before) before(); navigateTo('console', { method, path, body: '' }, { cluster: c.id }); } }, label);

/** The "i" of one dangling index: what it is, what importing and deleting do. Both are only prepared in REST. */
function danglingHelp(c, x, beforeRest = null) {
  const path = `/_dangling/${encodeURIComponent(x.index_uuid)}?accept_data_loss=true`;
  return infoButton({ id: `${c.name} · ${x.index_name}`, head: 'dangling index · recommended fix', label: `About dangling index ${x.index_name}`, title: 'What this is, and the recommended fix',
    items: [{
      title: 'On a node\'s disk, not in the cluster',
      cause: 'A node holds this index\'s data, but the cluster state does not list it: it was deleted while the node was away, or the node came from another cluster.',
      fix: 'Import it if its data is still wanted (it may be old or incomplete); delete it if not. A delete cannot be undone.',
      actions: [inRest(c, 'POST', path, 'Prepare the import in REST', 'Opens the request in the REST console; nothing is sent until you run it', beforeRest),
        inRest(c, 'DELETE', path, 'Prepare the delete in REST', 'Opens the request in the REST console; nothing is sent until you run it', beforeRest)],
    }] });
}

/** The card's "i": what "not index data" can be, and where to look. */
function diskHelp(c) {
  // Asked when pressed: the button outlives a redraw that reads the same, and a ↻ may have changed the reason.
  const problemOf = () => (diskInfo.get(c.id) || {}).problem || null;
  return infoButton({ id: c.name, head: 'disk in use that is not index data', label: `About the disk of ${c.name}`, title: 'What is counted, and where to look',
    items: () => [
      { title: 'Not index data', cause: 'Disk in use minus the index data Elasticsearch has open: its translogs, the blocks the file system reserves, and other files on the same disk (logs, the operating system, dangling or orphaned shard directories). Nodes that share one disk each count all of it.',
        fix: 'Elasticsearch cannot list other files. On the node, run du -xsh on the data path and the rest of that mount, and compare.' },
      problemOf() ? { title: 'Dangling indices not known', cause: problemOf().why, fix: problemOf().fix,
        actions: [inRest(c, 'GET', '/_dangling', 'Open GET /_dangling in REST', 'Opens the request in the REST console')] }
        : { title: 'Dangling indices', cause: 'Index data on a node\'s disk that the cluster state does not list. Elasticsearch does not report their size; it is inside “Not index data”.', fix: null,
          actions: [inRest(c, 'GET', '/_dangling', 'Open GET /_dangling in REST', 'Opens the request in the REST console')] },
    ] });
}

/* ---------------------------------- the table ---------------------------------- */

/** _cat gives strings; everything downstream wants the numbers as numbers. */
function normalise(r) {
  return {
    index: r.index,
    shard: Number(r.shard),
    primary: r.prirep === 'p',
    state: String(r.state || '').toUpperCase(),
    node: r.node || '',
    store: Number(r.store) || 0,
    docs: Number(r.docs) || 0,
    reason: r['unassigned.reason'] || '',
  };
}

/**
 * The region below the nodes (0.3.114, the owner: "below shards search, and complete shards
 * page"): every shard of the cluster, always shown — its title with the count, the search box and
 * filters, then the table, which scrolls inside the region under them. The count is the rows the
 * listing has; the unassigned figure is cluster health's one split (shardMix).
 */
function shardsRegion(c, d, all, raw) {
  const mix = shardMix(all, d);
  const count = Array.isArray(raw) ? `${num(all.length)} shard${all.length === 1 ? '' : 's'}` : '';
  const head = built.get(`sbox-h:${c.id}`, `${count}|${mix.unassigned || 0}`, () => h('div.ns-sbox-h',
    h('h2.ns-sbox-t', 'Shards'), count ? h('span.ns-tab-n', count) : null,
    mix.unassigned ? h('span.ns-tab-n.bad', `${num(mix.unassigned)} unassigned`) : null));
  return focusable(keptBox(`sbox:${c.id}`, 'section.card.ns-sbox', { 'aria-label': 'Shards' }, [head, shardsCard(c, d, all, raw)]), 'sbox');
}

function shardsCard(c, d, all, raw) {
  // Every reason the table can be empty, said out loud. "Nothing here" was indisputably
  // the worst of the states this page could be in: it looks the same whether the listing
  // failed, has not been asked for yet, or genuinely came back with no shards.
  const why = loading.has(c.id) ? 'Reading the shard table…'
    : raw && raw.error ? null
    : raw === undefined ? 'The shard table has not been read yet.'
    : !all.length ? 'Elasticsearch returned no shards for this cluster.'
    : null;
  if (raw && raw.error && raw.paused) {
    return h('div.ns-shards-err',
      h('div.banner.warn', { style: { margin: 0 } }, h('div', h('div.ttl', 'Emergency stop'), h('div', raw.error))));
  }
  if (raw && raw.error) {
    return h('div.ns-shards-err',
      h('div', { style: { display: 'grid', gap: '8px' } },
        h('div.banner.err', { style: { margin: 0 } },
          h('div', h('div.ttl', 'The shard listing failed'), h('div.mono', raw.error))),
        h('div', h('button.btn.sm', { onclick: () => load(c) }, '↻ Try again'))));
  }

  const nodeNames = [...new Set(all.map((s) => s.node).filter(Boolean))].sort();
  const states = [...new Set(all.map((s) => s.state))].sort();
  // A filter carried in by a link (core/focus.js) for a state nothing is in: show everything.
  if (all.length && ui.state !== 'all' && !states.includes(ui.state)) ui.state = 'all';

  // Hidden (".") indices are kept out unless asked for — by the box, or by a filter that
  // starts with "." (core/nodes-shards.js). The head counts what was kept out.
  const visible = visibleShards(all, ui.showHidden, ui.index);
  const filtered = visible.rows.filter((s) => {
    if (ui.index && !s.index.toLowerCase().includes(ui.index.toLowerCase())) return false;
    if (ui.node !== 'all' && s.node !== ui.node) return false;
    if (ui.state !== 'all' && s.state !== ui.state) return false;
    return true;
  });
  const sorted = SHARD_SORT.apply(filtered, SHARD_COLS);
  const shown = sorted.slice(0, ui.limit);

  const trs = shown.map((s) => h('tr',
    h('td', { style: { width: '26px' } }, s.state === 'STARTED'
      ? h('input', { type: 'checkbox', checked: picked.has(keyOf(s)),
          title: 'Include this shard in a bulk move',
          onchange: (e) => {
            if (e.target.checked) picked.set(keyOf(s), { ...s, clusterId: c.id }); else picked.delete(keyOf(s));
            draw();
          } })
      : null),
    h('td.mono', { style: { maxWidth: '280px', overflow: 'hidden', textOverflow: 'ellipsis' }, title: s.index }, s.index),
    h('td.num', String(s.shard)),
    h('td', s.primary ? pill('primary', 'blue') : pill('replica', 'grey')),
    h('td', stateCell(s)),
    h('td', s.node || h('span.muted', '–')),
    h('td.num', s.store ? bytes(s.store) : '–'),
    h('td.num', s.docs ? compact(s.docs) : '–'),
    h('td.muted', { style: { fontSize: '11px', maxWidth: '200px', wordBreak: 'break-word' } },
      s.reason ? s.reason.replace(/_/g, ' ').toLowerCase() : ''),
    h('td', h('div', { style: { display: 'flex', gap: '4px', justifyContent: 'flex-end', alignItems: 'center' } },
      s.state === 'STARTED'
        ? h('button.btn.sm', {
            title: writesAllowed() ? 'Move this shard to another node' : 'Move this shard to another node (asks to allow writes first)',
            onclick: () => moveOne(c, d, s),
          }, 'Move…')
        : s.state === 'UNASSIGNED' ? explainButton(c, s) : null))));

  // One line, every control 30 px on one centre line, each label inline to the left of its
  // control; a spacer; then the freshness (text alone — the ↻ at the end is the one reload),
  // Retry failed allocations and the icon. Wraps cleanly when narrow (.ns-filters).
  const fresh = freshnessText('shards', datasetFreshness(c.id, 'shards'));
  const controls = keptBox(`controls:${c.id}`, 'div.toolbar.ns-filters', null, [
    h('label.field', h('span', 'Index'),
      h('input', { id: `shards-filter-${c.id}`, type: 'search', value: ui.index, placeholder: 'filter by name', style: { width: '200px' },
        'aria-label': 'Filter shards by index name', oninput: (e) => { ui.index = e.target.value; draw(); } })),
    h('label.field', h('span', 'Node'), (() => {
      const sel = h('select', { 'aria-label': 'Node', onchange: (e) => { ui.node = e.target.value; draw(); } },
        h('option', { value: 'all' }, 'any node'), ...nodeNames.map((n) => h('option', { value: n }, n)));
      sel.value = ui.node; return sel;
    })()),
    h('label.field', h('span', 'State'), (() => {
      const sel = h('select', { 'aria-label': 'State', onchange: (e) => { ui.state = e.target.value; draw(); } },
        h('option', { value: 'all' }, 'any state'), ...states.map((n) => h('option', { value: n }, n)));
      sel.value = ui.state; return sel;
    })()),
    h('label.field.check', { title: 'Indices whose name starts with "." (.kibana, .security, …) are left out of the table until this is ticked. A name filter that starts with "." shows them too.' },
      h('input', { id: `shards-hidden-${c.id}`, type: 'checkbox', checked: ui.showHidden,
        onchange: (e) => { ui.showHidden = e.target.checked; writeShowHidden(ui.showHidden); draw(); } }),
      'Show hidden (.) indices'),
    h('div.ns-filters-right',
      loading.has(c.id)
        ? h('span.muted.ns-fresh', h('span.spin'), ' Fetching…')
        : h('span.ns-fresh', { class: fresh.stale || fresh.unknown ? 'muted stale ns-fresh' : 'muted ns-fresh', title: fresh.title }, fresh.text),
      h('button.btn.sm', {
        title: 'Ask Elasticsearch to try the allocations it gave up on. Safe: it retries, it does not force.',
        onclick: () => retry(c),
      }, 'Retry failed allocations'))]);

  const mine = [...picked.values()].filter((x) => x.clusterId === c.id);
  const bulkBar = mine.length
    ? h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center', padding: '8px 10px',
                          background: 'var(--accent-soft)', borderRadius: '4px', marginBottom: '6px' } },
        h('b', { style: { fontSize: '12px' } }, `${num(mine.length)} selected`),
        h('span.muted', { style: { fontSize: '11px' } },
          `${bytes(mine.reduce((n, x) => n + (x.store || 0), 0))} in total`),
        h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } },
          h('button.btn.sm.primary', { onclick: () => moveMany(c, d, mine) }, 'Move them…'),
          h('button.btn.sm.ghost', { onclick: () => { mine.forEach((x) => picked.delete(keyOf(x))); draw(); } }, 'Clear')))
    : null;

  const sub = `${num(filtered.length)} of ${num(visible.rows.length)} shard(s)`
    + (visible.hidden ? ` · ${num(visible.hidden)} hidden` : '')
    + (shown.length < filtered.length ? ` · showing the first ${num(shown.length)}` : '');

  return focusable(keptBox(`shards:${c.id}`, 'div.ns-shards', {},
    [controls, h('div.muted.ns-shards-sub', why || sub), bulkBar,
      why ? h('div', { style: { padding: '14px' } }, empty(why)) : null,
      // The head tick works on every started shard the filters match — on every page, not
      // only the rows on screen — and says how many are ticked.
      table([tickAll(sorted.filter((x) => x.state === 'STARTED'), c, mine.length),
           { label: 'Index', sort: 'index' }, { label: 'Shard', num: true, sort: 'shard' },
           { label: 'Type', sort: 'type' }, { label: 'State', sort: 'state' },
           { label: 'Node', sort: 'node' }, { label: 'Store', num: true, sort: 'store' },
           { label: 'Docs', num: true, sort: 'docs' }, { label: 'Unassigned reason', sort: 'reason' }, ''],
        // One order for every cluster's table, but each head its own id (focus comes back to the right one).
        trs, { emptyText: all.length
            ? (visible.hidden && visible.hidden === all.length ? 'Every shard here belongs to a hidden (.) index — tick "Show hidden (.) indices"' : 'No shard matches the filter')
            : 'No shards reported',
          sort: { id: `shards-${c.id}`, get key() { return SHARD_SORT.key; }, get dir() { return SHARD_SORT.dir; }, on: SHARD_SORT.on } }),
      shown.length < filtered.length
        ? h('div', { style: { padding: '10px', textAlign: 'center' } },
            h('button.btn.sm', { onclick: () => { ui.limit += 300; draw(); } },
              `Show more (${num(filtered.length - shown.length)} hidden)`))
        : null]), 'shards');
}

/**
 * The header tick: select every movable shard the current filters match — all pages, not the
 * one on screen — or clear them; "N selected" beside it while any are. Half-ticked when some are.
 */
function tickAll(movable, c, selectedCount) {
  const allOn = movable.length > 0 && movable.every((x) => picked.has(keyOf(x)));
  const box = h('input', { type: 'checkbox', checked: allOn,
    'aria-label': 'Select every started shard the filters match',
    title: allOn ? 'Clear the selection' : `Tick every started shard the filters match (${num(movable.length)}, on every page)`,
    onchange: () => {
      movable.forEach((x) => { if (allOn) picked.delete(keyOf(x)); else picked.set(keyOf(x), { ...x, clusterId: c.id }); });
      draw();
    } });
  box.indeterminate = !allOn && movable.some((x) => picked.has(keyOf(x)));
  return { label: h('span.tick-all', { style: { display: 'inline-flex', alignItems: 'center', gap: '5px', whiteSpace: 'nowrap' } }, box,
    selectedCount ? h('span.muted', { style: { fontWeight: 400, textTransform: 'none' } }, `${num(selectedCount)} selected`) : null) };
}

/**
 * The "i" at the end of an unassigned shard row: why this shard is unassigned, from
 * `POST _cluster/allocation/explain` for that very shard (asked when pressed, through the core
 * like any read), in words (core/shard-fixes.js), with the recommended fix and two buttons —
 * Retry failed allocations (the gated action) and the explain request in the REST console.
 * A failed explain says so; nothing is guessed.
 */
function explainButton(c, s) {
  const id = `${s.index} · shard ${s.shard} · ${s.primary ? 'primary' : 'replica'}`;
  return infoButton({
    id, head: 'why unassigned · recommended fix',
    label: `Why ${s.index}[${s.shard}] is unassigned`, title: 'Why this shard is unassigned, and the recommended fix',
    failed: 'The cluster could not explain it:',
    items: async () => {
      const w = explainInWords(await client(c.id).explainShard(explainBody(s.index, s.shard, s.primary)));
      if (!w) throw new Error('the answer was not an explain answer');
      return [{
        title: `Reason: ${w.title}${w.reason ? ` (${w.reason})` : ''}`,
        cause: h('div', { style: { display: 'grid', gap: '3px' } },
          h('div', w.cause),
          w.explanation ? h('div.muted', `Elasticsearch: “${w.explanation}”`) : null,
          w.details ? h('div.muted.mono', { style: { fontSize: '11px' } }, w.details) : null,
          ...w.deciders.map((dc) => h('div.ld-fixdec', h('b', `${dc.node} · ${dc.decider}: `), dc.explanation))),
        fix: w.fix ? h('span', h('b', `${w.fix.title}. `), w.fix.fix) : 'No fix is known for this reason — read the node decisions above.',
        actions: [
          h('button.btn.sm', { title: 'Ask Elasticsearch to try the allocations it gave up on. Safe: it retries, it does not force.', onclick: () => retry(c) }, 'Retry failed allocations'),
          h('button.btn.sm', { title: 'Open POST _cluster/allocation/explain for this shard in the REST console',
            onclick: () => navigateTo('console', { method: 'POST', path: '/_cluster/allocation/explain', body: JSON.stringify(explainBody(s.index, s.shard, s.primary), null, 2) }) },
            'Open the explain answer in REST'),
        ],
      }];
    },
  });
}

/**
 * Move several shards to one node.
 *
 * Elasticsearch takes a list of reroute commands in a single call and applies them as one
 * decision, which is better than looping: it can refuse the batch as a whole if the
 * result would breach an allocation rule, rather than moving four shards and then
 * discovering the fifth was the one that mattered.
 */
async function moveMany(c, d, list) {
  if (!(await ensureWrites())) return;
  const cl = client(c.id);
  const rows = (d.disk && d.disk.nodes) || [];
  const froms = new Set(list.map((x) => x.node));
  const targets = rows.map((n) => n.node).filter(Boolean);
  if (targets.length < 2) { toast('There is only one node to place shards on', 'warn'); return; }

  const opts = targets.map((n) => {
    const row = rows.find((x) => x.node === n) || {};
    return [n, `${n} — ${bytes(Number(row['disk.avail']) || 0)} free, ${num(Number(row.shards) || 0)} shards`];
  });
  const total = list.reduce((n, x) => n + (x.store || 0), 0);

  const res = await modal(`Move ${list.length} shard(s)`, c.name, [
    h('div.muted', { style: { fontSize: '12px' } },
      `${bytes(total)} in total. Sent as one reroute, so Elasticsearch accepts or refuses the `
      + 'whole set rather than leaving it half done. Shards already on the target are skipped.'),
    field('From', h('span.mono', [...froms].join(', ') || '–')),
    field('To', select('sh-bulk-to', opts[0][0], opts)),
  ], (ctx) => [
    h('button.btn.primary', { onclick: (e) => ctx.run(e.target, async () => {
      const to = val('sh-bulk-to');
      const moving = list.filter((x) => x.node !== to);
      if (!moving.length) throw new Error('Every ticked shard is already on that node.');
      const ok = await confirmDialog(`Move ${moving.length} shard(s) to ${to}?`,
        `${bytes(moving.reduce((n, x) => n + (x.store || 0), 0))} will be copied, then removed from `
        + 'the source. The indices stay available throughout.',
        { yes: `move ${moving.length}`, danger: true });
      if (!ok) return null;
      const r = await cl.reroute(moving.map((x) => ({
        move: { index: x.index, shard: x.shard, from_node: x.node, to_node: to },
      })));
      if (r && r.acknowledged === false) throw new Error('Elasticsearch did not acknowledge it');
      return { to, n: moving.length, list: moving };
    }) }, 'Move'),
    h('button.btn', { onclick: () => ctx.close(null) }, 'Cancel'),
  ], { width: '600px' });

  if (res) {
    list.forEach((x) => picked.delete(keyOf(x)));
    trackTask({ title: `Moving ${res.n} shard${res.n === 1 ? '' : 's'}`, cluster: c,
      detail: [`→ ${res.to}`, res.list.slice(0, 3).map((x) => `${x.index}[${x.shard}]`).join(', ') + (res.list.length > 3 ? ` +${res.list.length - 3} more` : '')],
      poll: shardMovePoll(c, res.list.map((x) => ({ index: x.index, shard: x.shard, to: res.to }))), timeoutMs: 6 * 3600e3 });
    await load(c);
  }
}

function stateCell(s) {
  const st = s.state;
  if (st === 'STARTED') return pill('started', 'green');
  if (st === 'RELOCATING') return pill('relocating', 'yellow');
  if (st === 'INITIALIZING') return pill('initialising', 'yellow');
  if (st === 'UNASSIGNED') return pill('unassigned', 'red');
  return pill(st.toLowerCase(), 'grey');
}

/* ---------------------------------- actions ---------------------------------- */

/**
 * Move one shard to another node.
 *
 * The reroute command is the same one the Indices page uses; only the way in differs.
 * Elasticsearch copies the shard and drops the source once the copy lands, so the index
 * stays readable throughout — which is worth saying, because "move" sounds like downtime.
 */
async function moveOne(c, d, s) {
  if (!(await ensureWrites())) return;
  const cl = client(c.id);
  const rows = (d.disk && d.disk.nodes) || [];
  const targets = rows.map((n) => n.node).filter((n) => n && n !== s.node);
  if (!targets.length) {
    toast('No other node to move this shard to', 'warn');
    return;
  }
  const opts = targets.map((n) => {
    const row = rows.find((x) => x.node === n) || {};
    const avail = Number(row['disk.avail']) || 0;
    return [n, `${n} — ${bytes(avail)} free, ${num(Number(row.shards) || 0)} shards`];
  });

  const res = await modal(`Move ${s.index}[${s.shard}]`, c.name, [
    h('div.muted', { style: { fontSize: '12px' } },
      'Elasticsearch copies the shard to the target and removes the source once the copy is '
      + 'complete. The index stays available throughout.'),
    field('Shard', h('span.mono', `${s.index}[${s.shard}] ${s.primary ? 'primary' : 'replica'} · ${bytes(s.store)}`)),
    field('From', h('span.mono', s.node)),
    field('To', select('sh-to', opts[0][0], opts)),
  ], (ctx) => [
    h('button.btn.primary', { onclick: (e) => ctx.run(e.target, async () => {
      const to = val('sh-to');
      const ok = await confirmDialog('Move this shard?',
        `${s.index}[${s.shard}]  ${bytes(s.store)}\n\n  from  ${s.node}\n  to    ${to}\n\n`
        + 'The copy runs in the background; the shard shows as RELOCATING until it lands.',
        { yes: 'move it' });
      if (!ok) return null;
      const r = await cl.reroute([{ move: { index: s.index, shard: s.shard, from_node: s.node, to_node: to } }]);
      if (r && r.acknowledged === false) throw new Error('Elasticsearch did not acknowledge it');
      return to;
    }) }, 'Move'),
    h('button.btn', { onclick: () => ctx.close(null) }, 'Cancel'),
  ]);

  if (res) {
    trackTask({ title: 'Shard move started', cluster: c,
      detail: [`${s.index}[${s.shard}] ${s.primary ? 'primary' : 'replica'}`, `${s.node} → ${res}`],
      poll: shardMovePoll(c, [{ index: s.index, shard: s.shard, to: res }]), timeoutMs: 6 * 3600e3 });
    await load(c);
  }
}

/** Retry the allocations Elasticsearch gave up on after repeated failures. */
async function retry(c) {
  if (!(await ensureWrites())) return;
  try {
    const r = await client(c.id).retryFailedAllocation();
    if (r && r.acknowledged === false) throw new Error('Elasticsearch did not acknowledge it');
    trackTask({ title: 'Allocation retry started', cluster: c, detail: ['retrying shards Elasticsearch gave up on'],
      poll: allocationPoll(c) });
    await load(c);
  } catch (e) {
    toast('Allocation retry failed', 'err', 12000, { meta: c.name, detail: [e.message] });
  }
}
