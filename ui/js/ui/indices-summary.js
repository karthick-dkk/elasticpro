/**
 * Indices › Summary (0.3.71; design "Indices › Summary", approved 2026-11-17): how much the
 * cluster's indices took per day — five tiles, the size per day as columns or rows, and the
 * same days by tag1 value.
 *
 * Nothing is searched for it. The figures are the daily volume record the core already keeps
 * (docs/VOLUME.md; the Daily volume collection job): VOLUME_DAILY for the days, and the core's
 * breakdown (VOLUME_BREAKDOWN, field `tag`) for the tag1 values — once over the whole window
 * for their ranking, and once per day for each day's documents per value. Every figure goes
 * through core/indices-summary.js: one average (avgPerDay) for the tiles, the line, its tooltip
 * and the CSV; one share rule (tagShareBytes) for a tag1 value's size. A day the record does not
 * have is said so, never drawn as 0; a record never collected says why (recordEmptyWhy) and
 * offers Collect now.
 *
 * Kept between redraws: the Indices page draws on every push from the core, and rebuilding this
 * would close the tooltip under the mouse. The view is one element for as long as the cluster is
 * the same; when its own state changes (`rev`) its pieces are built again and only the ones that
 * read differently are put in place (lib/keyed.js), so the chart and the table stay where they
 * are unless their figures moved.
 *
 * Collect now (0.3.104, the owner: "the page flickers"): while a run is followed the record is
 * read every POLL_MS, and an answer is drawn only when it differs from the one on screen — the
 * days and their figures, not the fact that it arrived. When the run ends nothing is forgotten:
 * the old figures stay until the new ones are here, and only the tag1 breakdowns of days whose
 * figures changed are asked again (changedDays). Figures kept while they are read again say so:
 * "Updating… (figures from HH:MM)" until the new answer is here, and a read that failed says the
 * figures on screen are from before it (auditors read this page: old figures never pass as current).
 *
 * A run is followed per cluster, for as long as its view is on screen; leaving it (another tab,
 * another cluster) lets go of the reading, and the view takes the run up again when it is back
 * (drawView). A run that ended meanwhile is read once more, so the view comes back to its end.
 */

import { h, svg, tooltip, mount } from '../lib/dom.js';
import { nodeCache } from '../lib/keyed.js';
import { bytes, num, toCsv, download } from '../lib/fmt.js';
import { refreshButton } from '../lib/freshness.js';
import { runBounded } from '../core/fleet.js';
import { navigateTo } from '../core/intent.js';
import { empty, unreadable, configErrorBanner } from '../pages/common.js';
import { toast } from './menu.js';
import {
  volumeDaily, volumeBreakdown, configErrorOf, recordEmptyWhy, utcDay, addDays, hhmm,
  basisOf, dayBasis, BASIS_LABEL, NEEDS_VERSION, backfillLine, keptFiguresNote, withKeptNote,
} from '../core/volume-daily.js';
import {
  DAY_CHOICES, DEFAULT_DAYS, AVG_TILES, LINE_AVG_DAYS, TOP_VALUES, RECORD_DAYS, SUMMARY_CSV, TAG_ESTIMATE, tagColumnName,
  dayWindow, avgPerDay, basisPoints, tagShareBytes, valueDocsOn, restDocsOn, rankedValues,
  sizeDayStatus, dayMonth, monthSpans, labelStep, labelledBars, niceScale,
} from '../core/indices-summary.js';
import { collectNow, collecting, collectOf, reportStatus, onCollect, FOLLOW_LIMIT_MS } from '../reports/collect.js';

const POLL_MS = 3000;
/** Values asked per day: every value the record keeps (topValues is 5..100). */
const BREAKDOWN_TOP = 100;
const DIR_KEY = 'elasticpro.indices.summary.chart';

const S = { days: DEFAULT_DAYS, chosen: [], more: false, rev: 0 };
/** id → { loading, reply, error } */
const daily = new Map();
/**
 * `${id}|${from}|${to}` → { loading, reply, error, stale }: the window's ranking. `stale`: a day
 * of the window changed in the record since it was asked; it is asked again, and its old answer
 * is shown until the new one is here.
 */
const ranking = new Map();
/** `${id}|${day}` → { loading, reply, error, stale }: one day's documents per value. */
const perDay = new Map();
let unsupported = false;
let noStore = false;
/**
 * The view on screen: one element per cluster, filled in place. `sig` is the state it was last
 * drawn from; `c` and `tabs` what the page last handed it, read by its buttons when pressed.
 */
let root = { id: null, c: null, tabs: null, node: null, sig: null };
/** The view's pieces, kept while they read the same (lib/keyed.js). */
const parts = nodeCache();
let pending = false;
/** The runs followed, per cluster: id → { until, timer }. */
const polls = new Map();
/**
 * Per cluster, the run followed and since when: id → { run, since }. A run is followed for
 * FOLLOW_LIMIT_MS from the first time it was, however often the view is drawn, left or taken up
 * again; a new run (Collect now, another run id) counts afresh. After that the view stops reading
 * and no longer says "Collecting…" (lastKnown).
 */
const followed = new Map();
/** The run collect.js follows for this cluster, else its status: what the limit belongs to. */
const runKeyOf = (id) => { const e = collectOf(id); return (e && e.runId) || 'status'; };
function followUntil(id) {
  const key = runKeyOf(id);
  let f = followed.get(id);
  if (!f || f.run !== key) { f = { run: key, since: Date.now() }; followed.set(id, f); }
  return f.since + FOLLOW_LIMIT_MS;
}
/** This cluster's run has been followed for the whole limit. */
const pastLimit = (id) => { const f = followed.get(id); return !!(f && f.run === runKeyOf(id) && Date.now() >= f.since + FOLLOW_LIMIT_MS); };
/** When each answer was read (the "figures from" of a line that says they are being read again). */
const readAt = new WeakMap();

const alive = () => !!(root.node && root.node.isConnected);
/** Something this view shows changed: drawn again on the next tick, once for a burst of answers. */
function bump() {
  S.rev++;
  if (pending) return;
  pending = true;
  setTimeout(() => { pending = false; if (alive()) drawView(); }, 30);
}

/**
 * Whether the cluster on screen is collecting, as reports/collect.js follows its run: the
 * toolbar's "Collecting…" and the Collect now button follow it the moment it changes, not only
 * when the record's answer does (a run's last answer often reads the same as the one before).
 */
let collectingSeen = null;
onCollect(() => {
  const now = root.id ? collecting(root.id) : null;
  if (now === collectingSeen) return;
  const ended = collectingSeen === true && !now;
  collectingSeen = now;
  // Ended while nobody read the record along with it (the view was away): its last days are read
  // now. Drawn whether or not the view is on screen: one that comes back must not show the run.
  // On screen the view reads the end itself (its poll's last read); away, a poll is let go of at its
  // next tick, so it is not waited for. Not when a read is out already: its answer is the end.
  const ent = daily.get(root.id);
  if (ended && root.c && !alive() && !(ent && ent.loading)) loadDaily(root.c, true);
  bump();
});

/** Whether this cluster's run is going, as collect.js or the record's own status says. */
const runningFor = (c, reply) => collecting(c.id) || !!(reply && reply.status && reply.status.running);

/** An answer as one string: two answers that read the same draw the same. */
const answerSig = (ent) => JSON.stringify([ent ? ent.reply : null, ent ? ent.error : null]);

/**
 * The days whose row differs between two answers of the record (a day added, gone or with any
 * figure moved), or null when every day must be taken as changed (no earlier answer, or the
 * settings the breakdowns are read with changed).
 */
function changedDays(before, after) {
  if (!before || !after) return null;
  if (JSON.stringify(before.settings || null) !== JSON.stringify(after.settings || null)) return null;
  const rowsOf = (r) => new Map((r.days || []).filter((d) => d && d.day).map((d) => [d.day, JSON.stringify(d)]));
  const a = rowsOf(before);
  const b = rowsOf(after);
  const out = new Set();
  for (const [d, s] of a) if (b.get(d) !== s) out.add(d);
  for (const d of b.keys()) if (!a.has(d)) out.add(d);
  return out;
}

/** The breakdowns of these days (null: all of this cluster's) are asked again on the next draw. */
function staleDays(id, days) {
  for (const [k, ent] of perDay) {
    if (!k.startsWith(`${id}|`)) continue;
    if (!days || days.has(k.slice(id.length + 1))) ent.stale = true;
  }
  for (const [k, ent] of ranking) {
    if (!k.startsWith(`${id}|`)) continue;
    const [from, to] = k.slice(id.length + 1).split('|');
    if (!days || [...days].some((d) => d >= from && d <= to)) ent.stale = true;
  }
}

/** Columns or Rows, remembered in this browser (a private window may refuse: then this visit only). */
let dirMemo = null;
function chartDir() {
  if (dirMemo) return dirMemo;
  try { const v = localStorage.getItem(DIR_KEY); dirMemo = v === 'rows' ? 'rows' : 'columns'; } catch (_) { dirMemo = 'columns'; }
  return dirMemo;
}
function setChartDir(d) {
  dirMemo = d;
  try { localStorage.setItem(DIR_KEY, d); } catch (_) { /* this visit only */ }
  bump();
}

/** Forget every answer (the page opened again, or Refresh): the record is read as it is now. */
export function resetIndicesSummary(id = null) {
  for (const m of [daily, ranking, perDay]) for (const k of [...m.keys()]) if (!id || k === id || k.startsWith(`${id}|`)) m.delete(k);
  if (!id) { unsupported = false; noStore = false; }
  S.rev++;
}

/* --------------------------------------- loading --------------------------------------- */

/**
 * Read the record. The answer on screen stays while the next one is asked; the view is drawn
 * again only when the new one reads differently, and then the tag1 breakdowns of the days that
 * changed are marked to be asked again.
 */
async function loadDaily(c, force = false) {
  const had = daily.get(c.id);
  if (!force && had) return had;
  const ent = { loading: true, reply: had ? had.reply : null, error: had ? had.error : null };
  daily.set(c.id, ent);
  const before = answerSig(had);
  // Figures on screen read again with no run going (the run's last read, Try again): the view
  // says they are being updated now, and draws again when the answer is here, the same or not.
  // While a run goes, "Collecting…" already says it, and an answer that reads the same draws nothing.
  const updating = !!(had && had.reply) && !runningFor(c, had.reply);
  if (updating) bump();
  let res;
  try { res = await volumeDaily(c.id, { days: RECORD_DAYS, avgDays: LINE_AVG_DAYS }); } catch (e) { res = { ok: false, message: e && e.message }; }
  ent.loading = false;
  if (res.unsupported) { unsupported = true; bump(); return ent; }
  if (res.kind === 'no_store') { noStore = true; bump(); return ent; }
  if (!res.ok) ent.error = res.message || res.kind || 'no answer';
  else {
    const old = ent.reply;
    ent.reply = res; ent.error = null; readAt.set(res, Date.now()); reportStatus(c.id, res.status);
    // Forgotten in between (Refresh, the page opened again): nothing of the old answer is left to keep.
    if (daily.get(c.id) === ent) staleDays(c.id, changedDays(old, res));
  }
  if (updating || !had || answerSig(ent) !== before) bump();
  return ent;
}

/** The window's ranking: asked once, and again when a day of the window changed (its old answer shown meanwhile). */
async function loadRanking(c, from, to) {
  const key = `${c.id}|${from}|${to}`;
  const had = ranking.get(key);
  if (had && (had.loading || !had.stale)) return;
  const ent = { loading: true, reply: had ? had.reply : null, error: had ? had.error : null, stale: false };
  ranking.set(key, ent);
  let res;
  try { res = await volumeBreakdown(c.id, { field: 'tag', from, to, top: BREAKDOWN_TOP }); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (ranking.get(key) !== ent) return;
  ent.loading = false;
  if (res.ok) { ent.reply = res; ent.error = null; readAt.set(res, Date.now()); } else ent.error = res.message || res.kind || 'no answer';
  // Marked stale while it was out: drawn (and so asked again) rather than left waiting for a draw.
  // Old figures were shown meanwhile: drawn again, so the line saying they are updated goes.
  if (!had || had.reply || ent.stale || answerSig(ent) !== answerSig(had)) bump();
}

/** One breakdown per day not asked yet (or changed since), four at a time; an answer that reads the same draws nothing. */
function loadDays(c, days) {
  const want = days.filter((d) => { const e = perDay.get(`${c.id}|${d}`); return !e || (e.stale && !e.loading); });
  if (!want.length) return;
  const was = new Map();
  const kept = new Set();
  for (const d of want) {
    const key = `${c.id}|${d}`;
    const had = perDay.get(key);
    was.set(d, had ? answerSig(had) : null);
    if (had && had.reply) kept.add(d);
    perDay.set(key, { loading: true, reply: had ? had.reply : null, error: had ? had.error : null, stale: false });
  }
  runBounded(want, async (d) => {
    const ent = perDay.get(`${c.id}|${d}`);
    let res;
    try { res = await volumeBreakdown(c.id, { field: 'tag', from: d, to: d, top: BREAKDOWN_TOP }); } catch (e) { res = { ok: false, message: e && e.message }; }
    if (!ent || perDay.get(`${c.id}|${d}`) !== ent) return;
    ent.loading = false;
    if (res.ok) { ent.reply = res; ent.error = null; readAt.set(res, Date.now()); } else ent.error = res.message || res.kind || 'no answer';
    // Old figures were shown meanwhile: drawn again, so the line saying they are updated goes.
    if (was.get(d) === null || kept.has(d) || ent.stale || answerSig(ent) !== was.get(d)) bump();
  }, { limit: 4 }).catch(() => {});
}

/** Not answered yet, and nothing earlier to show meanwhile. */
const waiting = (ent) => !ent || (ent.loading && !ent.reply && !ent.error);

function refresh(c) {
  resetIndicesSummary(c.id);
  loadDaily(c, true);
}

/** Collect now: the core's daily collection for this cluster (reports/collect.js), its record read again while it runs. */
async function collect(c) {
  if (collecting(c.id)) return;
  const res = await collectNow([c.id]);
  if (res.unsupported) { unsupported = true; bump(); return; }
  if (res.noStore) { noStore = true; bump(); return; }
  if (!res.ok) { toast(res.message, res.level === 'warn' ? 'warn' : 'err', 6000); return; }
  if (res.level === 'warn') toast(res.message, 'warn', 6000);
  // A run asked for now: its limit counts from here.
  if (res.started.length) followed.delete(c.id);
  if (res.started.length || res.already.length) follow(c);
  bump();
}

function follow(c) {
  if (polls.has(c.id) || pastLimit(c.id)) return;
  const p = { until: followUntil(c.id), timer: null };
  polls.set(c.id, p);
  const tick = async () => {
    p.timer = null;
    if (polls.get(c.id) !== p) return;
    // Not on screen (another tab, another cluster): let go. drawView takes the run up again.
    if (!alive() || root.id !== c.id) { polls.delete(c.id); return; }
    const ent = await loadDaily(c, true);
    if (polls.get(c.id) !== p) return;
    if (runningFor(c, ent && ent.reply) && Date.now() < p.until) { p.timer = setTimeout(tick, POLL_MS); return; }
    polls.delete(c.id);
    // Ended: a later run counts afresh. At the limit the entry stays, so nothing takes the run up again.
    if (!runningFor(c, ent && ent.reply)) followed.delete(c.id);
    bump();
    // One last read, so the days the run wrote last are on screen. Nothing is forgotten first:
    // the figures shown stay until these arrive, and only the days that changed are asked again.
    loadDaily(c, true);
  };
  p.timer = setTimeout(tick, 1000);
}

/** The page was left: stop reading the record along with a run (the run goes on in the core). */
export function leaveIndicesSummary() {
  for (const p of polls.values()) if (p.timer) clearTimeout(p.timer);
  polls.clear();
  tooltip.hide();
}

/* --------------------------------------- drawing --------------------------------------- */

/**
 * The Summary for one cluster. `tabs()` draws the page's Indices | Templates | Summary switch,
 * which sits at the left of this view's toolbar. The same element comes back for as long as the
 * cluster is the same: the page mounts it as it is.
 */
export function indicesSummary(c, { tabs }) {
  if (!root.node || root.id !== c.id) {
    root = { id: c.id, c, tabs, node: h('div.isum'), sig: null };
    parts.clear();
    collectingSeen = collecting(c.id);
  }
  root.c = c;
  root.tabs = tabs;
  drawView();
  return root.node;
}

/**
 * Fill the view in place: its pieces are built again only when this view's state changed, and
 * a piece that reads the same as the one on screen is left exactly where it is (mount keeps an
 * element that is already in place).
 */
function drawView() {
  const { c, node } = root;
  if (!c || !node) return;
  // Asked here, not only when the page draws: the view also draws itself, and an answer that
  // arrives after its record was forgotten (the page opened again, Refresh) must ask again.
  if (!daily.has(c.id) && !unsupported && !noStore) loadDaily(c);
  // A run going that nothing reads along with (Collect now pressed before the view was left, or
  // on another page): followed from here, so the days fill in and the end is seen.
  const ent = daily.get(c.id);
  if (!polls.has(c.id) && runningFor(c, ent && ent.reply)) follow(c);
  const today = utcDay();
  const sig = `${S.rev}|${today}`;
  if (root.sig === sig) return;
  root.sig = sig;
  node.dataset.days = String(S.days);
  parts.begin();
  try { mount(node, ...keepSame(view(c, today, root.tabs))); } finally { parts.end(); }
}

/**
 * The view's pieces, each swapped for the one on screen when it reads the same. Keyed by what the
 * piece is (its id, else its class), not its place: a banner that comes or goes above the chart
 * must not make the chart and the table count as new.
 */
function keepSame(nodes) {
  const n = new Map();
  return nodes.flat(Infinity).filter((x) => x !== null && x !== undefined && x !== false).map((x) => {
    if (x.nodeType !== 1) return x;
    const base = x.id || String(x.className || x.tagName);
    n.set(base, (n.get(base) || 0) + 1);
    return parts.same(`isum:${base}:${n.get(base)}`, x);
  });
}

function view(c, today, tabs) {
  const ent = daily.get(c.id);
  const reply = ent && ent.reply;
  let bar = toolbar(c, reply, tabs, updatingSince([ent]));
  if (unsupported) return [bar, empty('This server does not keep a daily volume record yet.', { detail: `The size per day needs ElasticPro ${NEEDS_VERSION} or later on the server.` })];
  if (noStore) return [bar, empty('This server keeps no daily volume record.', { detail: 'It was started without a data directory. Set ELASTICPRO_DATA_DIR (the hosted image sets /app/data) and restart it.' })];
  if (ent && ent.error && !reply) return [bar, unreadable('The daily volume record', ent.error, [h('button.btn.sm', { type: 'button', onclick: () => refresh(root.c) }, 'Try again')])];
  if (!reply) return [bar, h('div.tbl-empty', 'Reading the daily record…')];
  const out = [bar, configErrorBanner(configErrorOf(reply)), readFailed(ent)];
  const st = reply.status || {};
  const rows = reply.days || [];
  if (st.lastError && rows.length) out.push(h('div.banner.warn', h('div', h('div.ttl', 'The last collection did not finish'), h('div.mono', String(st.lastError)))));
  const why = recordEmptyWhy(reply);
  if (why) return [...out, emptyWhy(c, why)];
  const basis = basisOf(reply.settings);
  const points = basisPoints(reply);
  if (!points.some((p) => p.value !== null)) {
    return [...out, empty('Index size is not measured on this cluster.', {
      detail: 'Its indices are split into days by the time field, and Elasticsearch reports size per index, not per day. Indices dated by name are measured per day: see Day from and the index pattern in Config-Management › Reports › Indices & volume fields.',
      actions: [settingsButton('indexFormat')] })];
  }
  const days = dayWindow(S.days, today);
  // The tag1 values: the window's ranking, then each day's documents per value (and, while a
  // filter is on, the 7 days before the first bar too, for the filtered line's average).
  loadRanking(c, days[0], today);
  const rk = ranking.get(`${c.id}|${days[0]}|${today}`);
  const ranked = rankedValues(rk && rk.reply);
  const rowOf = new Map(points.map((p) => [p.day, p.row]));
  const wanted = (S.chosen.length ? [...dayWindow(S.days + LINE_AVG_DAYS, today).slice(0, LINE_AVG_DAYS), ...days] : days).filter((d) => rowOf.has(d));
  loadDays(c, wanted);
  // A value chosen earlier that this window does not have is let go of.
  if (rk && rk.reply && !rk.error) S.chosen = S.chosen.filter((v) => ranked.values.includes(v));
  // The breakdowns are asked above: the toolbar says so when kept figures are being read again.
  out[0] = bar = toolbar(c, reply, tabs, updatingSince([ent, rk, ...wanted.map((d) => perDay.get(`${c.id}|${d}`))]));
  const series = seriesFor(c, points, rowOf, basis, today, wanted);
  out.push(tiles(reply, points, basis, today));
  out.push(chartCard(c, reply, days, series, basis, ranked, rk, today));
  out.push(tagCard(c, reply, days, rowOf, basis, ranked, rk, today));
  return out;
}

const settingsButton = (field) => h('button.btn.sm', { type: 'button', onclick: () => navigateTo('settings', { section: 'volume', field }) }, 'Config-Management › Reports');

function emptyWhy(c, why) {
  const actions = [];
  if (why.fix === 'collect') {
    actions.push(h('button#isum-collect.btn.sm', { type: 'button', disabled: collecting(c.id), onclick: () => collect(root.c) }, collecting(c.id) ? 'Collecting…' : '↻ Collect now'));
  }
  if (why.fix === 'pattern' || why.fix === 'collect') actions.push(settingsButton('indexFormat'));
  return h('div.isum-empty', empty(why.reason, { detail: why.detail, actions }));
}

/**
 * Figures on screen whose new answer is not here yet: `{ at }`, when the oldest of them was read
 * (null if not known), or null when there are none. Null too while a run goes ("Collecting…" says it).
 */
function updatingSince(ents) {
  if (root.c && runningFor(root.c, (daily.get(root.c.id) || {}).reply)) return null;
  let kept = false;
  let at = null;
  for (const e of ents) {
    if (!e || !e.loading || !e.reply) continue;
    kept = true;
    const t = readAt.get(e.reply);
    if (t && (at === null || t < at)) at = t;
  }
  return kept ? { at } : null;
}

/** A read of the record that failed while older figures stay on screen: said, with when those are from. */
function readFailed(ent) {
  if (!ent || !ent.error || !ent.reply) return null;
  const at = hhmm(readAt.get(ent.reply));
  return h('div.banner.err#isum-read-failed', { role: 'status' },
    h('div', h('div.ttl', `Could not read the daily record: the figures below are from ${at || 'an earlier read'}`), h('div.mono', String(ent.error))),
    h('div.acts', h('button.btn.sm', { type: 'button', onclick: () => loadDaily(root.c, true) }, 'Try again')));
}

/**
 * A run the view can no longer vouch for: followed for the whole limit, or the latest read of the
 * record failed. "Collecting…" would claim what is not known; this says what was known, and when.
 */
function lastKnown(c, reply) {
  const ent = daily.get(c.id);
  const failed = !!(ent && ent.error && ent.reply);
  if (!failed && !pastLimit(c.id)) return null;
  const at = reply ? hhmm(readAt.get(reply)) : '';
  return `Last known: collecting at ${at || 'an earlier read'}; ${failed ? 'could not be read since' : `not followed after ${Math.round(FOLLOW_LIMIT_MS / 3600000)} hours`}`;
}

function toolbar(c, reply, tabs, since = null) {
  const running = runningFor(c, reply);
  const known = running ? lastKnown(c, reply) : null;
  const dayBtn = (n) => h('button.btn.sm', {
    type: 'button', 'aria-pressed': S.days === n ? 'true' : 'false', dataset: { days: String(n) },
    title: `The ${n} days ending today`,
    onclick: () => { if (S.days !== n) { S.days = n; bump(); } },
  }, `${n}d`);
  return h('div.isum-toolbar',
    tabs ? tabs() : null,
    h('span.isum-gap'),
    known ? h('span.vs-progress.isum-last-known', { role: 'status' }, known)
      : running ? h('span.vs-progress', { role: 'status' }, 'Collecting…')
      : since ? h('span.vs-progress.isum-updating', { role: 'status' }, `Updating… (figures from ${(since.at && hhmm(since.at)) || 'an earlier read'})`) : null,
    h('div.seg', { role: 'group', 'aria-label': 'Days shown' }, ...DAY_CHOICES.map(dayBtn)),
    h('button#isum-csv.btn.sm', { type: 'button', disabled: !(reply && (reply.days || []).length),
      title: 'The days shown as CSV, one row per day, with the tag1 values shown',
      onclick: () => exportCsv(root.c, utcDay()) }, 'Export CSV'),
    refreshButton(() => refresh(root.c), { id: 'isum-refresh', title: 'read the daily record again' }));
}

/**
 * What the chart draws per day: the day's size on the basis (All), or — with tag1 values
 * chosen — the sum of their shares of it. `[{day, value|null, row|null, pending}]`, over every
 * day `wanted` holds plus the record's own days for the line's average.
 */
function seriesFor(c, points, rowOf, basis, today, wanted) {
  if (!S.chosen.length) return points.map((p) => ({ day: p.day, value: p.value, row: p.row, pending: false }));
  return wanted.map((d) => {
    const row = rowOf.get(d) || null;
    const ent = perDay.get(`${c.id}|${d}`);
    if (waiting(ent)) return { day: d, value: null, row, pending: true };
    // Its last read failed: a gap, as the table says — never the figures of the read before it.
    if (ent.error) return { day: d, value: null, row, pending: false, failed: String(ent.error) };
    let sum = 0;
    for (const v of S.chosen) {
      const b = tagShareBytes(valueDocsOn(ent.reply, v), row && row.docs, row && dayBasis(row, basis));
      if (b === null) return { day: d, value: null, row, pending: false };
      sum += b;
    }
    return { day: d, value: sum, row, pending: false };
  });
}

/* ---------------------------------------- tiles ---------------------------------------- */

function tile(k, v, d, id) {
  return h(`div.stat#isum-${id}`, h('div.k', k), h('div.v', v), d ? h('div.d', d) : null);
}
const notRecorded = (title) => h('span.vs-notm', { title }, 'not recorded');

function tiles(reply, points, basis, today) {
  const rowOf = new Map(points.map((p) => [p.day, p]));
  const yday = addDays(today, -1);
  const y = rowOf.get(yday);
  const t = rowOf.get(today);
  const st = reply.status || {};
  const out = [];
  out.push(tile('Yesterday',
    y && y.value !== null ? bytes(y.value) : notRecorded(y ? 'Index size is not measured for this day.' : `The record has no figure for ${yday}.`),
    `${yday} (UTC day)${y ? ` · ${num(y.row.indices)} indices · ${typeof y.row.docs === 'number' ? `${num(y.row.docs)} docs` : 'docs not counted yet'}${y.row.final === false ? ' · not final' : ''}` : ''}`, 'yesterday'));
  for (const n of AVG_TILES) {
    const a = avgPerDay(points, n, { today });
    out.push(tile(`Avg ${n} days`, a.value === null ? notRecorded(`No day of the last ${n} is in the record.`) : bytes(a.value),
      a.measured < a.of ? `per day · ${a.measured} of ${a.of} days recorded` : 'per day', `avg${n}`));
  }
  const asOf = t ? hhmm(t.row.totalsAt ?? t.row.aggregatedAt ?? st.lastRunAt) : '';
  out.push(tile('Today so far',
    t && t.value !== null ? bytes(t.value) : notRecorded('Today has not been collected yet.'),
    t ? `${asOf ? `as of ${asOf} · ` : ''}not final` : 'not collected yet today', 'today'));
  return h('div.isum-tiles', { title: BASIS_LABEL[basis] }, ...out);
}

/* ---------------------------------------- chart ---------------------------------------- */

const ICON_COLS = () => svg('svg', { 'aria-hidden': 'true', width: 16, height: 16, viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', 'stroke-width': 2, 'stroke-linecap': 'round' },
  svg('line', { x1: 6, y1: 20, x2: 6, y2: 12 }), svg('line', { x1: 12, y1: 20, x2: 12, y2: 5 }), svg('line', { x1: 18, y1: 20, x2: 18, y2: 9 }));
const ICON_ROWS = () => svg('svg', { 'aria-hidden': 'true', width: 16, height: 16, viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', 'stroke-width': 2, 'stroke-linecap': 'round' },
  svg('line', { x1: 4, y1: 6, x2: 14, y2: 6 }), svg('line', { x1: 4, y1: 12, x2: 20, y2: 12 }), svg('line', { x1: 4, y1: 18, x2: 11, y2: 18 }));

function dirButtons() {
  const b = (id, label, title, icon) => h(`button.btn.sm.icon.isum-dir#isum-dir-${id}`, {
    type: 'button', 'aria-pressed': chartDir() === id ? 'true' : 'false', 'aria-label': label, title,
    onclick: () => { if (chartDir() !== id) setChartDir(id); },
  }, icon());
  return h('div.seg.isum-dirs', { role: 'group', 'aria-label': 'Chart direction' },
    b('columns', 'Columns', 'Columns: a bar per day', ICON_COLS), b('rows', 'Rows', 'Rows: a row per day', ICON_ROWS));
}

function chips(ranked, rk, field) {
  if (waiting(rk)) return [h('span.muted.isum-chips-wait', `${field}…`)];
  if (rk.error || ranked.error || !ranked.values.length) return [];
  const all = ranked.values;
  const top = all.slice(0, TOP_VALUES);
  const rest = all.slice(TOP_VALUES);
  const open = S.more || S.chosen.some((v) => rest.includes(v));
  const chip = (label, pressed, onclick, extra = {}) => h('button.isum-chip', { type: 'button', 'aria-pressed': pressed ? 'true' : 'false', onclick, ...extra }, label);
  const toggle = (v) => () => { S.chosen = S.chosen.includes(v) ? S.chosen.filter((x) => x !== v) : [...S.chosen, v]; bump(); };
  return [
    h('span.isum-chips-k', field),
    chip('All', !S.chosen.length, () => { if (S.chosen.length) { S.chosen = []; bump(); } }, { title: `Every index, whatever its ${field}` }),
    ...(open ? all : top).map((v) => chip(v, S.chosen.includes(v), toggle(v), { title: v, dataset: { value: v } })),
    rest.length ? chip(open ? 'fewer' : `+ ${rest.length} more`, false, () => { S.more = !open; bump(); },
      { id: 'isum-more', 'aria-expanded': open ? 'true' : 'false', title: open ? `Only the top ${TOP_VALUES}` : `The other ${rest.length} ${field} values` }) : null,
  ];
}

function chartCard(c, reply, days, series, basis, ranked, rk, today) {
  const field = tagField(reply, rk);
  const title = `${basis === 'eventSize' ? 'Event bytes per day' : 'Index size per day'}${S.chosen.length ? ` · ${field} ${TAG_ESTIMATE}` : ''}`;
  const byDay = new Map(series.map((p) => [p.day, p]));
  const shown = days.map((d) => byDay.get(d) || { day: d, value: null, row: null, pending: false });
  const avgOf = (d) => avgPerDay(series, LINE_AVG_DAYS, { today, before: d }).value;
  tipFrom = { byDay: new Map(shown.map((p) => [p.day, p])), today, avgOf };
  // No day of the window recorded: said in words, never an empty axis (unknown is not zero).
  const none = !shown.some((p) => p.value !== null || p.pending);
  const newest = [...series].reverse().find((p) => p.value !== null);
  const body = none
    ? h('div.isum-none', h('b', `No day in the last ${shown.length} days is recorded.`),
        h('span.muted', newest ? ` The newest recorded day is ${dayMonth(newest.day)} ${newest.day.slice(0, 4)}: a longer range shows it.` : ' Nothing is recorded yet for this cluster.'))
    : chartDir() === 'rows' ? rowsChart(shown, today, avgOf) : columnsChart(shown, today, avgOf);
  // Why a day of the range may be missing (docs/VOLUME.md "Backfill"), in one line under the chart.
  const bf = backfillLine(reply && reply.status);
  return h('section.card.isum-chart',
    h('header', h('h2', title), dirButtons(), h('span.isum-gap'), ...chips(ranked, rk, field)),
    h('div.body', body, bf ? h('div.muted.vs-backfill', { role: 'status', title: bf.title }, bf.text) : null));
}

/** The tooltip of one day, the same in Columns and Rows. */
function dayTip(p, today, avgOf) {
  const r = (k, v) => h('div.r', h('span', k), h('b', { style: { display: 'inline', margin: 0 } }, v));
  const st = p.day === today ? 'today so far' : p.row && p.row.final === false ? 'not final' : p.row ? 'final' : 'not recorded';
  const avg = avgOf(p.day);
  const est = p.value !== null && S.chosen.length ? ' (estimated)' : '';
  return h('div',
    h('b', `${dayMonth(p.day)} ${p.day.slice(0, 4)} · ${st}`),
    r('Size', p.value !== null ? `${bytes(p.value)}${est}` : p.pending ? 'Loading…' : p.failed ? `could not be read: ${p.failed}` : 'not recorded'),
    p.row ? r('Indices', num(p.row.indices)) : null,
    r(`${LINE_AVG_DAYS}-day avg`, avg !== null ? bytes(avg) : 'no earlier day'));
}
/**
 * What the chart was last drawn from, read when a tooltip opens: a chart left in place because it
 * draws the same still tells the figures of the newest answer (a day's indices are not drawn).
 */
let tipFrom = { byDay: new Map(), today: '', avgOf: () => null };
const hover = (p) => ({
  onmousemove: (e) => {
    const q = tipFrom.byDay.get(p.day);
    if (q) tooltip.show(dayTip(q, tipFrom.today, tipFrom.avgOf), e.clientX, e.clientY);
  },
  onmouseleave: () => tooltip.hide(),
});

function columnsChart(shown, today, avgOf) {
  const W = 1000, H = 236, padL = 58, padR = 8, padT = 10, padB = 46;
  const iw = W - padL - padR, ih = H - padT - padB;
  const n = shown.length;
  const avgs = shown.map((p) => avgOf(p.day));
  const { max, step: yStep } = niceScale(Math.max(1, ...shown.map((p) => p.value || 0), ...avgs.map((v) => v || 0)));
  const slot = iw / n;
  const bw = Math.max(2, slot * 0.66);
  const xc = (i) => padL + slot * i + slot / 2;
  const y = (v) => padT + ih - (v / max) * ih;
  const s = svg('svg', { viewBox: `0 0 ${W} ${H}`, class: 'isum-cols', role: 'img', 'aria-label': `Index size per day, last ${n} days` });
  for (let k = 0; k <= 4; k++) {
    const yy = y(yStep * k);
    s.append(svg('line', { x1: padL, x2: W - padR, y1: yy, y2: yy, class: 'grid-line' }),
      svg('text', { x: padL - 6, y: yy + 3.5, 'text-anchor': 'end', class: 'isum-ax' }, bytes(yStep * k)));
  }
  shown.forEach((p, i) => {
    if (p.value === null) {
      s.append(svg('line', { x1: xc(i), x2: xc(i), y1: padT + ih - 14, y2: padT + ih, class: `isum-nobar${p.failed ? ' failed' : ''}`, 'data-day': p.day }));
      return;
    }
    s.append(svg('rect', { x: xc(i) - bw / 2, y: y(p.value), width: bw, height: Math.max(0.5, padT + ih - y(p.value)), rx: Math.min(3, bw / 4),
      class: `isum-bar${p.day === today ? ' today' : ''}`, 'data-day': p.day }));
  });
  // The 7-day average, in runs between the days that have none.
  let run = [];
  const flush = () => { if (run.length > 1) s.append(svg('polyline', { points: run.join(' '), class: 'isum-avg' })); run = []; };
  avgs.forEach((v, i) => { if (v === null) flush(); else run.push(`${xc(i).toFixed(1)},${y(v).toFixed(1)}`); });
  flush();
  // A date under the bars, thinned so they never collide; the month once under its days.
  const step = labelStep(n, iw, 46);
  // A date near either end is anchored to it, so it is never cut off by the edge.
  for (const i of labelledBars(n, step)) {
    const x = xc(i);
    const anchor = x > W - padR - 22 ? 'end' : x < padL + 22 ? 'start' : 'middle';
    s.append(svg('text', { x: anchor === 'end' ? W - padR : anchor === 'start' ? padL : x, y: H - padB + 16, 'text-anchor': anchor, class: 'isum-x' }, dayMonth(shown[i].day)));
  }
  for (const m of monthSpans(shown.map((p) => p.day))) {
    const mid = (xc(m.first) + xc(m.last)) / 2;
    s.append(svg('text', { x: Math.min(W - padR - 50, Math.max(padL + 50, mid)), y: H - 8, 'text-anchor': 'middle', class: 'isum-month' }, m.label));
  }
  // Hover: the whole height of each day.
  shown.forEach((p, i) => s.append(svg('rect', { x: padL + slot * i, y: padT, width: slot, height: ih, class: 'isum-hit', 'data-day': p.day, ...hover(p) })));
  return h('div.isum-plot', s,
    h('div.legend.vs-legend', h('span', h('i.isum-sw-bar'), 'size per day'), h('span', h('i.isum-sw-avg'), `${LINE_AVG_DAYS}-day average`),
      h('span', h('i.isum-sw-bar.today'), 'today, not final')));
}

function rowsChart(shown, today, avgOf) {
  const max = Math.max(1, ...shown.map((p) => p.value || 0));
  return h('div.isum-rows', { role: 'list', 'aria-label': `Index size per day, last ${shown.length} days` },
    ...shown.map((p) => h(`div.isum-row${p.day === today ? '.today' : ''}`, { role: 'listitem', dataset: { day: p.day }, ...hover(p) },
      h('span.isum-row-d', dayMonth(p.day)),
      h('span.isum-track', p.value !== null ? h('i', { style: { width: `${Math.max(0.3, (p.value / max) * 100).toFixed(2)}%` } }) : null),
      h('span.isum-row-v', p.value !== null ? bytes(p.value) : p.pending ? '…'
        : p.failed ? h('span.vs-notm', { title: `could not be read: ${p.failed}` }, 'could not be read') : h('span.vs-notm', 'not recorded')))));
}

/* -------------------------------------- per tag1 --------------------------------------- */

/** The tag field's name as the record resolved it ("tag1"), else as the settings name it. */
function tagField(reply, rk) {
  const res = rk && rk.reply && rk.reply.resolved;
  const set = reply && reply.settings && Array.isArray(reply.settings.tag) && reply.settings.tag[0];
  return String(res || set || 'tag1').replace(/\.keyword$/, '');
}

const tagInfo = (field) => `Elasticsearch does not store size per ${field} value: a value's size is its share of the day's documents × the day's index size. ${S.chosen.length ? 'The chosen values shown.' : `Top ${TOP_VALUES} values shown.`}`;

function infoButton(field) {
  const text = tagInfo(field);
  const show = (e) => { const r = e.currentTarget.getBoundingClientRect(); tooltip.show(h('div', text), r.left, r.bottom); };
  // Its own class: `button.ld-ibtn` is claimed by a document-wide handler (ui/fix-popover.js).
  return h('button#isum-tag-i.isum-i', { type: 'button', 'aria-label': `How ${field} sizes are worked out`, title: text,
    onclick: show, onfocus: show, onmouseenter: show, onblur: () => tooltip.hide(), onmouseleave: () => tooltip.hide() }, 'i');
}

/** The table's value columns: the chosen values, else the top ones and the rest as "other". */
function tagColumns(ranked) {
  if (S.chosen.length) return { values: ranked.values.filter((v) => S.chosen.includes(v)), other: false };
  return { values: ranked.values.slice(0, TOP_VALUES), other: ranked.values.length > 0 };
}

/** A value's size on a day, or why there is none (title). `undefined` docs: not asked yet. */
function tagCell(c, row, basis, d, value, named) {
  const ent = perDay.get(`${c.id}|${d}`);
  if (!row) return { v: null, why: 'not recorded' };
  if (waiting(ent)) return { v: null, why: 'reading', pending: true };
  if (ent.error) return { v: null, why: `could not be read: ${ent.error}` };
  if (ent.reply && ent.reply.error) return { v: null, why: String(ent.reply.error) };
  const docs = value === null ? restDocsOn(ent.reply, named) : valueDocsOn(ent.reply, value);
  if (docs === null) return { v: null, why: 'not among the values the record kept for this day' };
  const b = tagShareBytes(docs, row.docs, dayBasis(row, basis));
  return b === null ? { v: null, why: 'the day\'s size or documents are not measured' } : { v: b };
}

function tagCard(c, reply, days, rowOf, basis, ranked, rk, today) {
  const field = tagField(reply, rk);
  const head = h('header', h('h2', `Per day by ${field} · ${TAG_ESTIMATE}`), infoButton(field));
  let body;
  if (waiting(rk)) body = h('div.tbl-empty', `Reading the ${field} values…`);
  else if (rk.error) body = unreadable(`The ${field} values`, rk.error);
  else if (ranked.error || !ranked.values.length) {
    const tried = reply.settings && Array.isArray(reply.settings.tag) && reply.settings.tag.length ? reply.settings.tag.join(', ') : 'tag1';
    body = empty(ranked.error ? `These indices have no ${field} field.` : `No ${field} value recorded in these days.`, {
      detail: `${ranked.error ? `${ranked.error}. ` : ''}Tried ${tried}. Set the tag field in Config-Management › Reports › Indices & volume fields.`,
      actions: [settingsButton('tag')] });
  } else {
    const cols = tagColumns(ranked);
    const th = (t, num) => h(`th${num ? '.num' : ''}`, t);
    const statusCls = { ok: 'green', today: 'grey', warn: 'yellow', na: 'grey' };
    const trs = [...days].reverse().map((d) => {
      const row = rowOf.get(d) || null;
      const all = row ? dayBasis(row, basis) : null;
      const cell = (x) => (x.v !== null ? h('td.num', bytes(x.v)) : h('td.num', { title: x.why }, x.pending ? h('span.muted', '…') : h('span.muted', '—')));
      const s = sizeDayStatus(row && { ...row, day: d }, basis, { today });
      return h(`tr${d === today ? '.today' : ''}`, { dataset: { day: d } },
        h('td.mono', d),
        all !== null ? h('td.num.isum-all', bytes(all)) : h('td.num', h('span.vs-notm', { title: s.title || null }, 'not measured')),
        ...cols.values.map((v) => cell(tagCell(c, row, basis, d, v, null))),
        cols.other ? cell(tagCell(c, row, basis, d, null, cols.values)) : null,
        h('td', h(`span.pill.${statusCls[s.kind] || 'grey'}`, { title: s.title || null }, s.text)));
    });
    body = h('div.tbl-wrap', h('table.tbl.isum-tbl#isum-tag-table',
      h('thead', h('tr', th('Day'), th('All indices', true), ...cols.values.map((v) => h('th.num', { title: v }, v)), cols.other ? th('other', true) : null, th('Status'))),
      h('tbody', ...trs)));
  }
  return h('section.card.isum-tags', head, h('div.body', body));
}

/* ----------------------------------------- CSV ----------------------------------------- */

/**
 * One row per day shown, newest first, as the table reads: the size on the basis and its
 * 7-day average (avgPerDay, the tiles' and the line's function), and each tag1 value shown.
 * A figure not recorded stays empty — never a 0 in a spreadsheet.
 */
export function summaryCsv(c, today = utcDay()) {
  const ent = daily.get(c.id);
  const reply = ent && ent.reply;
  if (!reply) return null;
  const basis = basisOf(reply.settings);
  const points = basisPoints(reply);
  const rowOf = new Map(points.map((p) => [p.day, p.row]));
  const days = dayWindow(S.days, today);
  const rk = ranking.get(`${c.id}|${days[0]}|${today}`);
  const ranked = rankedValues(rk && rk.reply);
  const field = tagField(reply, rk);
  const cols = tagColumns(ranked);
  const tagHeads = [...cols.values.map((v) => tagColumnName(field, v)), ...(cols.other ? [tagColumnName(field, 'other')] : [])];
  const rows = [...days].reverse().map((d) => {
    const row = rowOf.get(d) || null;
    const avg = avgPerDay(points, LINE_AVG_DAYS, { today, before: d });
    const o = {
      cluster: c.name, day: d, status: sizeDayStatus(row && { ...row, day: d }, basis, { today }).text,
      indices: row && typeof row.indices === 'number' ? row.indices : null,
      docs: row && typeof row.docs === 'number' ? row.docs : null,
      size_basis: basis, size_bytes: row ? dayBasis(row, basis) : null,
      avg_7d_bytes: avg.value === null ? null : Math.round(avg.value),
      avg_7d_days_recorded: `${avg.measured} of ${avg.of}`,
    };
    cols.values.forEach((v, i) => { const x = tagCell(c, row, basis, d, v, null); o[tagHeads[i]] = x.v === null ? null : Math.round(x.v); });
    if (cols.other) { const x = tagCell(c, row, basis, d, null, cols.values); o[tagHeads[tagHeads.length - 1]] = x.v === null ? null : Math.round(x.v); }
    o.note = null;
    return o;
  });
  // Figures kept from an earlier read because the latest one failed: every row says so, and when
  // they were read (the file goes to auditors). A day whose own breakdown failed is already empty.
  const kept = withKeptNote(rows,
    ent.error ? keptFiguresNote(readAt.get(reply), ent.error) : null,
    rk && rk.error && rk.reply ? keptFiguresNote(readAt.get(rk.reply), rk.error, `${field} values`) : null);
  return toCsv(kept, [...SUMMARY_CSV, ...tagHeads, 'note']);
}

function exportCsv(c, today) {
  const text = summaryCsv(c, today);
  if (text) download(`indices-summary-${c.name}-${today}.csv`, text, 'text/csv');
}
