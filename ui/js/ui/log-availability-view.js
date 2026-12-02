/**
 * Indices › Log availability (0.3.103; design "Log availability redesign", approved by the
 * owner 2026-11-29), and the pieces the ▦ dialog (ui/log-map.js) draws from the same result.
 *
 * Which days of logs one cluster holds for one index pattern (logstash-* by default): live and
 * backed up (dark green), live only (light green), only in successful snapshots (blue),
 * Missing (grey) or Not known (hatched). Tiles, a timeline band of the periods, the day map
 * (6 months to 5 years, the range menu opens on hover), the periods with people's comments,
 * the missing days and the families inside the pattern. Every figure comes from one
 * logAvailability() result (core/log-availability.js); nothing here counts days again.
 *
 * It follows the cluster chosen in the top bar and has no picker of its own. No warning
 * banner (owner): a gap at the end is a Missing period like any other.
 *
 * Kept between redraws: the Indices page draws on every push from the core, and rebuilding
 * would close the range menu under the mouse and lose a comment being typed.
 */

import { h, mount } from '../lib/dom.js';
import { objId } from '../lib/keyed.js';
import { bytes, num, plural, dt, toCsv, download } from '../lib/fmt.js';
import { refreshButton } from '../lib/freshness.js';
import { state, clusters, fetchIndices, fetchSnapshots, parseIndexName } from '../core/state.js';
import { clusterKind } from '../core/cluster-kind.js';
import { setFocus } from '../core/focus.js';
import { navigateTo } from '../core/intent.js';
import { sumKnown } from '../core/index-figures.js';
import {
  logAvailability, familyRows, patternChoices, mapMonths, heldText, addDay,
  STATES, STATE_LABEL, RANGE_CHOICES, DEFAULT_RANGE, DEFAULT_PATTERN, ALL_DATED, MAP_YEARS_BACK,
} from '../core/log-availability.js';
import { listNotes, setNote, clearNote, matchNotes, mayWriteNotes, noteLine, NOTE_MAX } from '../core/logmap-notes.js';
import { modal } from './modal.js';
import { toast } from './menu.js';

const utcToday = () => new Date().toISOString().slice(0, 10);

/* ------------------------------------ shared reading ------------------------------------ */

/** ULM archives to S3 whenever it is on, snapshots expected or not: this page cannot see S3. */
export function ulmOf(c) {
  try { const k = clusterKind(c); return !!(k.ulm && k.ulm.enabled); } catch (_) { return false; }
}

/**
 * Ask for what the days need: the index list every time (a gap at the end must not be a day
 * old; with the fleet cache a fresh list is answered at once), and the snapshot listing with
 * index names when it is missing. Reads, never writes.
 */
export async function ensureAvailabilityData(c, note) {
  const d = state.data.get(c.id) || {};
  const jobs = [];
  jobs.push(fetchIndices(c.id, '*').catch((e) => note('indices', `Index list: ${e && e.message ? e.message : 'could not be read'}`)));
  const repos = Array.isArray(d.repos) ? d.repos : [];
  const lacking = !Array.isArray(d.repos) || repos.some((rp) => {
    const rows = d.snapshots && d.snapshots[rp.name];
    return !Array.isArray(rows) || rows.some((s) => !Array.isArray(s.indexNames));
  });
  if (lacking && !(d.switchedOff && d.switchedOff.snapshots)) {
    jobs.push(fetchSnapshots(c.id, { force: false }).catch((e) => note('snapshots', `Snapshots: ${e && e.message ? e.message : 'could not be read'}`)));
  }
  await Promise.all(jobs);
}

/** Everything the days are worked out from, as one string: a push that changed none of it changes nothing here. */
export function dataSig(c) {
  const indices = state.indices.get(c.id) || null;
  const d = state.data.get(c.id) || {};
  const repos = Array.isArray(d.repos) ? d.repos : [];
  return [objId(indices), objId(d), objId(d.repos), objId(d.snapshotTotals), d.reposRead, !!(d.switchedOff && d.switchedOff.snapshots),
    ...repos.map((rp) => `${objId(d.snapshots && d.snapshots[rp.name])}${rp.error || ''}`)].join(':');
}

/** The inputs of logAvailability for a cluster as the app holds it now. */
export function availabilityInput(c, pattern) {
  const reSrc = c.indexNameRegex;
  return { indices: state.indices.get(c.id) || null, data: state.data.get(c.id) || {}, dayOf: (n) => parseIndexName(n, reSrc).day, ulm: ulmOf(c), pattern };
}

/* ------------------------------------ shared pieces ------------------------------------ */

const sw = (s) => h(`i.la-sw.la-s-${s}`, { 'aria-hidden': 'true' });
// First → last day of a state. When fewer days are counted than the span holds, it says so: the
// range is where the days lie, not one unbroken run.
const spanDays = (a, b) => Math.round((Date.parse(`${b}T00:00:00Z`) - Date.parse(`${a}T00:00:00Z`)) / 86400000) + 1;
const rangeText = (r) => (r && r.from
  ? `${r.from} → ${r.to}${r.days && r.days < spanDays(r.from, r.to) ? ' (not every day between)' : ''}` : 'none');

/** The five tiles: Live, Backed up, Live + backup, Missing, Not known — each with from → to and days. */
export function tilesView(av) {
  const t = (state, label, r, foot, extra = '') => h(`div.stat.la-tile${extra}`, { dataset: { state } },
    h('div.k', sw(state), label), h('div.v', plural(r.days, 'day')), h('div.d.mono', rangeText(r)), foot ? h('div.d', foot) : null);
  const missingPeriods = av.periods.filter((p) => p.state === 'none').length;
  const g = av.gap;
  return h('div.la-tiles',
    t('live', av.pattern === ALL_DATED ? 'Live' : `Live · ${av.pattern}`, av.ranges.live,
      `${plural(av.liveIndices, 'index', 'indices')}${g && g.newest ? ` · newest ${g.newest === av.today ? 'today' : g.newest}` : ''}`),
    t('ok', 'Backed up', av.ranges.backed, `every index of the day in a successful snapshot${av.counts.unknown ? ` · ${plural(av.counts.unknown, 'day')} not known` : ''}`),
    t('both', 'Live + backup', { days: av.counts.both, from: av.ranges.both.from, to: av.ranges.both.to }, 'every live index also in a successful snapshot'),
    t('none', 'Missing', { days: av.counts.none, from: av.ranges.none.from, to: av.ranges.none.to },
      missingPeriods > 1 ? `in ${missingPeriods} periods · no live index, no successful snapshot` : 'no live index, no successful snapshot', av.counts.none ? '.bad' : ''),
    t('unknown', 'Not known', { days: av.counts.unknown, from: av.ranges.unknown.from, to: av.ranges.unknown.to },
      av.counts.unknown ? 'why and fix: Missing days card' : av.reasons.length ? 'no day without a live index or backup' : 'every snapshot read'));
}

/** The timeline band: one segment per period, its width the period's days. */
export function bandView(av) {
  const total = av.periods.reduce((n, p) => n + p.days, 0) || 1;
  return h('div.la-band', { role: 'img', 'aria-label': `${plural(av.periods.length, 'period')} from ${av.from} to ${av.lastDay}` },
    ...av.periods.map((p) => h(`div.la-seg.la-s-${p.state}`, {
      dataset: { state: p.state, from: p.from }, style: { flexGrow: String(p.days) },
      title: `${p.from} → ${p.to} · ${plural(p.days, 'day')} · ${STATE_LABEL[p.state]}`,
    }, p.days / total >= 0.12 ? `${STATE_LABEL[p.state]} · ${p.days} d` : '')));
}

const HEAD = Array.from({ length: 31 }, (_, i) => i + 1);
const CELL_WORD = { ...STATE_LABEL, future: 'after today', pre: 'before the first day of this pattern' };

/**
 * The Day map: a range menu (opens on hover, and on click or the keyboard), the legend with
 * the day counts, and one square per day for the last `range` months.
 */
export function dayMapView(av, { range, onRange, onDay }) {
  const rows = mapMonths(av, range);
  const pick = h('div.la-pick', { 'aria-live': 'polite' }, h('span.muted', 'Hover a day for what is there; click it to open the day.'));
  const show = (day) => mount(pick, h('pre.la-pick-t', av.describe(day)));
  const pre = rows.some((r) => r.cells.some((c) => c.state === 'pre'));
  const legend = h('div.la-legend',
    ...STATES.filter((s) => s !== 'unknown' || av.counts.unknown || av.reasons.length)
      .map((s) => h('span.la-key', sw(s), STATE_LABEL[s], s === 'none' ? h('span.muted', ' (no live index, no successful snapshot)') : null,
        h('span.muted', ` ${plural(av.counts[s], 'day')}`))),
    pre ? h('span.la-key', sw('pre'), `Before the first ${av.pattern === ALL_DATED ? 'dated' : av.pattern} day`) : null);
  const grid = h('div.la-grid', { role: 'group', 'aria-label': `Days of the last ${range} months` },
    h('div.la-mrow.la-head', h('span.la-ym'), ...HEAD.map((n) => h('span.la-dn', n === 1 || n % 5 === 0 ? String(n) : ''))),
    ...rows.map((r) => h('div.la-mrow', { dataset: { ym: r.ym } }, h('span.la-ym', r.ym),
      ...r.cells.map((cell) => (cell.state === 'pre' || cell.state === 'future' || cell.state === 'pending')
        ? h(`span.la-c.la-s-${cell.state}`, { title: `${cell.day} · ${CELL_WORD[cell.state]}` })
        : h(`button.la-c.la-s-${cell.state}${cell.day === av.today ? '.la-today' : ''}`, {
          type: 'button', dataset: { day: cell.day }, 'aria-label': `${cell.day}: ${CELL_WORD[cell.state]}`,
          title: `${cell.day} · ${CELL_WORD[cell.state]}`,
          onmouseenter: () => show(cell.day), onfocus: () => show(cell.day),
          onclick: () => onDay(cell.day),
        })))));
  return h('div.la-mapwrap', h('div.la-maphead', legend, rangeMenu(range, onRange)), grid, pick);
}

/** The range menu: opens when the mouse is over it, on a click, or ArrowDown; Escape closes it. */
export function rangeMenu(current, onPick) {
  const labelOf = (n) => (RANGE_CHOICES.find(([m]) => m === n) || RANGE_CHOICES[0])[1];
  let list = null, btn = null;
  const opts = () => [...list.querySelectorAll('.la-opt')];
  const open = (focus) => {
    list.hidden = false; btn.setAttribute('aria-expanded', 'true');
    if (focus) { const o = opts(); (o.find((x) => x.getAttribute('aria-selected') === 'true') || o[0]).focus(); }
  };
  const close = (refocus = false) => { list.hidden = true; btn.setAttribute('aria-expanded', 'false'); if (refocus) btn.focus(); };
  const nav = (e) => {
    const o = opts(), i = o.indexOf(e.target);
    if (e.key === 'ArrowDown') { e.preventDefault(); o[Math.min(o.length - 1, i + 1)].focus(); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); o[Math.max(0, i - 1)].focus(); }
    else if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); close(true); }
    else if (e.key === 'Tab') close();
  };
  list = h('div.la-range-list#la-range-list', { role: 'listbox', 'aria-label': 'Day map range', hidden: true },
    ...RANGE_CHOICES.map(([n, label]) => h('button.la-opt', {
      type: 'button', role: 'option', 'aria-selected': n === current ? 'true' : 'false', dataset: { months: String(n) },
      onclick: (e) => { e.stopPropagation(); close(); if (n !== current) onPick(n); }, onkeydown: nav,
    }, h('span.la-tick', { 'aria-hidden': 'true' }, n === current ? '✓' : ''), label)));
  btn = h('button.btn.sm.la-range-btn#la-range-btn', {
    type: 'button', 'aria-haspopup': 'listbox', 'aria-expanded': 'false', title: 'How many months the day map shows',
    // A click opens it (the mouse has usually opened it already by hovering); Escape, a choice,
    // leaving it or moving the focus away closes it.
    onclick: () => { if (list.hidden) open(false); },
    onkeydown: (e) => { if (e.key === 'ArrowDown') { e.preventDefault(); open(true); } else if (e.key === 'Escape') close(); },
  }, `${labelOf(current)} ▾`);
  const wrap = h('div.la-range', { onmouseenter: () => open(false), onmouseleave: () => close(),
    onfocusout: (e) => { if (e.relatedTarget && !wrap.contains(e.relatedTarget)) close(); } }, btn, list);
  return wrap;
}

/**
 * The periods table. `cols` 'full' (the page: Why, Live indices, Held in successful
 * snapshots, Comment) or 'short' (the dialog). `onDay(day)` opens a period's first day.
 * `comment(p)` draws the Comment cell (the page only).
 */
export function periodsTable(av, { cols = 'full', onDay, comment = null }) {
  const full = cols === 'full';
  return h('div.tbl-wrap.la-scroll', h('table.tbl.la-ptbl#la-periods',
    h('thead', h('tr', h('th', 'From'), h('th', 'To'), h('th.num', 'Days'), h('th', 'Where the logs are'),
      full ? [h('th', 'Why (worked out)'), h('th.num', 'Live indices'), h('th', 'Held in successful snapshots'), h('th', 'Comment (people)')] : null)),
    h('tbody', ...av.periods.map((p) => h('tr', { dataset: { from: p.from, to: p.to, state: p.state } },
      h('td.mono', p.from), h('td.mono', p.to),
      h('td.num', h('button.btn.sm.ghost.la-days', { type: 'button', title: `Open ${p.from}, the first day of this period`, onclick: () => onDay(p.from) }, String(p.days))),
      h('td', sw(p.state), STATE_LABEL[p.state]),
      full ? [
        h('td.la-why', p.why),
        h('td.num', num(p.live)),
        h('td.la-held', { title: p.held.length > 2 ? p.held.slice(0, 60).map((e) => `${e.repo}/${e.name}`).join('\n') + (p.held.length > 60 ? `\n… ${p.held.length - 60} more` : '') : '' }, heldText(p.held)),
        h('td.la-cmt', comment ? comment(p) : null),
      ] : null)))));
}

/** The day panel's content for one day; `nav` holds its footer controls. */
function dayBody(c, av, day) {
  const info = av.dayInfo(day);
  const size = sumKnown(info.live, 'size'), docs = sumKnown(info.live, 'docs');
  const parts = [
    h('div.la-day-h', sw(info.state), h('div', h('div.la-day-t', `${day} · ${info.label}`), h('div.muted', `${c.name} · ${av.pattern} · day in UTC`))),
    h('div.la-day-sec', h('h3', `Live indices · ${info.live.length}`),
      info.live.length ? h('span.muted', [size.sum !== null ? bytes(size.sum) : null, docs.sum !== null ? `${num(docs.sum)} docs` : null,
        size.missing || docs.missing ? `${plural(Math.max(size.missing, docs.missing), 'index', 'indices')} not counted (closed or red)` : null].filter(Boolean).join(' · ')) : null,
      info.live.length ? h('span.muted', ` · ${info.backed} of ${info.live.length} in a successful snapshot`) : null),
  ];
  if (info.live.length) {
    parts.push(h('div.tbl-wrap.la-scroll', h('table.tbl.la-day-live', h('thead', h('tr', h('th', 'Index'), h('th.num', 'Docs'), h('th.num', 'Size'), h('th', 'Health'))),
      h('tbody', ...info.live.map((r) => h('tr', h('td.mono', r.index), h('td.num', r.docs === null || r.docs === undefined ? 'not reported' : num(r.docs)),
        h('td.num', r.size === null || r.size === undefined ? 'not reported' : bytes(r.size)), h('td', r.health ? h(`span.pill.${r.health}`, r.health) : (r.status || '–'))))))));
  } else if (info.heldOnly.length) {
    parts.push(h('div.muted.la-day-note', `No live index. Held only in successful snapshots: ${plural(info.heldOnly.length, 'index', 'indices')}.`),
      h('div.tbl-wrap.la-scroll', h('table.tbl.la-day-held', h('thead', h('tr', h('th', 'Index (in successful snapshots)'))),
        h('tbody', ...info.heldOnly.map((n) => h('tr', h('td.mono', n)))))));
  }
  parts.push(h('div.la-day-sec', h('h3', `In successful snapshots · ${info.snaps.length}`), h('span.muted', 'snapshots that hold this day’s indices')));
  if (info.snaps.length) {
    parts.push(h('div.tbl-wrap.la-scroll', h('table.tbl.la-day-snaps', h('thead', h('tr', h('th', 'Snapshot'), h('th', 'Repository'), h('th', 'State'), h('th.num', 'Holds'))),
      h('tbody', ...info.snaps.map((s) => h('tr', h('td.mono', s.name), h('td.mono', s.repo), h('td', h('span.pill.green', s.state)), h('td.num', `${s.holds} of ${s.of}`)))))));
  } else parts.push(h('div.muted.la-day-note', info.reasons.length ? 'None among the snapshots read; not every snapshot could be read (below).' : 'No successful snapshot holds this day.'));
  if (info.notCounted.length) {
    parts.push(h('div.la-day-sec', h('h3', `Not counted · ${info.notCounted.length}`), h('span.muted', 'partial, failed or running snapshots are not backup')),
      h('div.tbl-wrap.la-scroll', h('table.tbl.la-day-nc', h('thead', h('tr', h('th', 'Snapshot'), h('th', 'Repository'), h('th', 'State'), h('th.num', 'Names'))),
        h('tbody', ...info.notCounted.map((s) => h('tr', h('td.mono', s.name), h('td.mono', s.repo), h('td', h('span.pill.yellow', s.state)), h('td.num', `${s.holds} of ${s.of}`)))))));
  }
  if (info.reasons.length) parts.push(h('ul.la-reasons', ...info.reasons.map((r) => h('li', r.why, ' ', h('span.muted', `Fix: ${r.fix}`)))));
  return h('div.la-day', ...parts);
}

/** The day as text, for Copy list. */
function dayText(c, av, day) {
  const info = av.dayInfo(day);
  const lines = [`${day} · ${info.label} · ${c.name} · ${av.pattern} (day in UTC)`, `Live indices: ${info.live.length}`];
  for (const r of info.live) lines.push(`  ${r.index}\t${r.docs ?? 'not reported'} docs\t${r.size ?? 'not reported'} bytes\t${r.health || r.status || ''}`);
  for (const n of info.heldOnly) lines.push(`  (in snapshots only) ${n}`);
  lines.push(`In successful snapshots: ${info.snaps.length}`);
  for (const s of info.snaps) lines.push(`  ${s.repo}/${s.name}\t${s.state}\tholds ${s.holds} of ${s.of}`);
  if (info.notCounted.length) lines.push(`Not counted: ${info.notCounted.length}`);
  for (const s of info.notCounted) lines.push(`  ${s.repo}/${s.name}\t${s.state}\tnames ${s.holds} of ${s.of}`);
  for (const r of info.reasons) lines.push(`Not known: ${r.why} Fix: ${r.fix}`);
  return lines.join('\n');
}

async function copyText(text, what) {
  try {
    if (!navigator.clipboard || !navigator.clipboard.writeText) throw new Error('this window has no clipboard access');
    await navigator.clipboard.writeText(text);
    toast(`${what} copied`, 'ok', 1600);
  } catch (e) { toast(`Could not copy: ${e && e.message ? e.message : 'refused'}`, 'err', 4000); }
}

/** Indices › Indices, filtered to the day and the pattern. */
function openInIndices(c, av, day) {
  setFocus('indices', { day, pattern: av.pattern === ALL_DATED ? '' : av.pattern });
  navigateTo('indices', null, { cluster: c.id });
}

/**
 * The day panel. `inline` puts it in `host` (the ▦ dialog, with ‹ Back) instead of a modal of
 * its own. ‹ previous / next › walk the days from the pattern's first day to today.
 */
export function openDayPanel(c, av, day, { inline = null } = {}) {
  const holder = h('div.la-dayhold');
  const prev = h('button.btn.sm#la-day-prev', { type: 'button' });
  const next = h('button.btn.sm#la-day-next', { type: 'button' });
  const copy = h('button.btn.sm#la-day-copy', { type: 'button', onclick: () => copyText(dayText(c, av, cur), 'Day list') }, 'Copy list');
  let cur = day;
  let after = () => {};
  const openIx = h('button.btn.sm#la-day-open', { type: 'button', title: 'Indices › Indices, filtered to this day and pattern', onclick: () => { after(); openInIndices(c, av, cur); } }, 'Open in Indices');
  const go = (d) => {
    cur = d;
    mount(holder, dayBody(c, av, d));
    const p = addDay(d, -1), n = addDay(d, 1);
    prev.textContent = `‹ ${p}`; prev.disabled = !av.from || p < av.from; prev.onclick = () => go(p);
    next.textContent = `${n} ›`; next.disabled = n > av.lastDay; next.onclick = () => go(n);
  };
  go(day);
  if (inline) {
    const { host, onBack, onLeave } = inline;
    if (onLeave) after = onLeave;
    mount(host, h('div.la-dayinline', h('div.la-dayback', h('button.btn.sm#la-day-back', { type: 'button', onclick: onBack }, '‹ Back')), holder,
      h('div.la-dayfoot', prev, next, h('span.la-grow'), copy, openIx)));
    return null;
  }
  return modal('One day of logs', null, [holder], (ctx) => {
    after = () => ctx.done(null);
    return [prev, next, h('span.la-grow'), copy, openIx, h('button.btn.sm', { type: 'button', onclick: () => ctx.done(null) }, 'Close')];
  }, { width: '720px', cls: 'la-day-modal' });
}

/* ---------------------------------------- the page ---------------------------------------- */

const S = { pattern: DEFAULT_PATTERN, range: DEFAULT_RANGE, clusterId: null, rev: 0, edit: null, problems: new Map(), settled: false, tabs: null };
/** cluster id → { state: 'loading'|'ok'|'error', list, why } */
const notes = new Map();
let built = { sig: null, ui: null, node: null };
let calc = { key: null };
let redrawPage = () => {};
let pending = false;

/** Forget the visit (the Indices page opened again): logstash-*, 6 months, comments read again. */
export function resetAvailability() {
  S.pattern = DEFAULT_PATTERN; S.range = DEFAULT_RANGE; S.clusterId = null; S.edit = null; S.problems.clear(); S.settled = false;
  notes.clear(); built = { sig: null, ui: null, node: null }; calc = { key: null }; S.rev++;
}

function bump() {
  S.rev++;
  if (pending) return;
  pending = true;
  setTimeout(() => { pending = false; if (built.node && built.node.isConnected) redrawPage(); }, 0);
}

async function loadNotes(c) {
  notes.set(c.id, { state: 'loading', list: null, why: '' });
  const r = await listNotes(c.id);
  notes.set(c.id, r.ok ? { state: 'ok', list: r.notes, why: '' } : { state: 'error', list: null, why: r.why });
  bump();
}

function start(c) {
  S.problems.clear(); S.settled = false;
  ensureAvailabilityData(c, (what, text) => { S.problems.set(what, text); bump(); }).then(() => { S.settled = true; bump(); });
  loadNotes(c);
}

function refresh(c) {
  S.problems.clear(); S.settled = false;
  bump();
  Promise.all([
    fetchIndices(c.id, '*', { force: true }).catch((e) => S.problems.set('indices', `Index list: ${e && e.message ? e.message : 'could not be read'}`)),
    (state.data.get(c.id) || {}).switchedOff && state.data.get(c.id).switchedOff.snapshots ? null
      : fetchSnapshots(c.id, { force: true }).catch((e) => S.problems.set('snapshots', `Snapshots: ${e && e.message ? e.message : 'could not be read'}`)),
  ]).then(() => { S.settled = true; bump(); });
  loadNotes(c);
}

/** The worked-out result for the pattern shown, the pattern menu and the families: once per data and pattern. */
function computed(c) {
  const key = `${c.id}|${dataSig(c)}|${S.pattern}|${utcToday()}`;
  if (calc.key === key) return calc;
  const input = availabilityInput(c, S.pattern);
  const av = logAvailability(input);
  calc = { key, av, choices: av ? patternChoices(input) : [DEFAULT_PATTERN, ALL_DATED], fams: av ? familyRows(input, av) : [] };
  return calc;
}

/**
 * Indices › Log availability. `tabs` draws the Indices | Templates | Summary | Log availability
 * tabs at the toolbar's left; `redraw` asks the page to draw again.
 */
export function availabilityView(c, { tabs, redraw }) {
  redrawPage = redraw || (() => {});
  S.tabs = tabs;
  if (state.selected === 'all' && clusters().length > 1) {
    return h('div.la#la-page', h('div.la-bar', tabs ? tabs() : null),
      h('div.tbl-empty', 'Log availability shows one cluster: choose one cluster in the top bar.'));
  }
  if (S.clusterId !== c.id) { S.clusterId = c.id; S.pattern = DEFAULT_PATTERN; S.edit = null; built = { sig: null, ui: null, node: null }; start(c); }
  const ns = notes.get(c.id);
  const ui = `${S.pattern}|${S.range}|${S.rev}`;
  const sig = `${c.id}|${dataSig(c)}|${ui}|${objId(ns)}|${utcToday()}|${[...S.problems.values()].join('|')}|${S.settled}`;
  if (built.node && built.node.isConnected && (built.sig === sig || (S.edit && built.ui === ui))) return built.node;
  const node = h('div.la#la-page', ...pageView(c));
  built = { sig, ui, node };
  return node;
}

function toolbar(c, choices, tabs) {
  const sel = h('select#la-pattern', { 'aria-label': 'Index pattern', onchange: (e) => { S.pattern = e.target.value; S.edit = null; bump(); } },
    ...choices.map((p) => h('option', { value: p }, p)));
  if (!choices.includes(S.pattern)) sel.append(h('option', { value: S.pattern }, S.pattern));
  sel.value = S.pattern;
  return h('div.la-bar',
    tabs ? tabs() : null,
    h('label.la-pat', 'Indices', sel),
    h('span.muted.la-note', `${S.pattern === DEFAULT_PATTERN ? 'logstash-* by default · ' : ''}days in UTC, read from the index names`),
    h('span.la-grow'),
    refreshButton(() => refresh(c), { id: 'la-refresh', title: 'read the index list and the snapshots again' }),
    h('span.la-cl', { title: 'Follows the cluster chosen in the top bar' }, 'Cluster ', h('b', c.name), ' · from the top bar'));
}

const section = (id, title, sub, body, actions = null) => h(`section.card.la-card#${id}`,
  h('header', h('h2', title), sub ? h('span.sub', sub) : null, actions ? h('div.la-acts', ...actions) : null), h('div.body', body));

function pageView(c) {
  const { av, choices, fams } = computed(c);
  const bar = toolbar(c, choices, S.tabs);
  const problems = [...S.problems.values()];
  const prob = problems.length ? h('div.la-problem', { role: 'status' }, problems.join(' · ')) : null;
  if (!av) return [bar, prob, h('div.tbl-empty', S.settled ? 'The index list could not be read, so there are no days to show.' : 'Reading the index list…')];
  if (!av.from) {
    return [bar, prob, h('div.tbl-empty.rich', h('div.why', `No ${S.pattern === ALL_DATED ? '' : `${S.pattern} `}index, live or in a snapshot read, carries a date in its name.`),
      h('div.detail', [av.undated ? `${plural(av.undated, 'live index', 'live indices')} with no date in the name. ` : '',
        av.reasons.length ? `Not every snapshot could be read: ${av.reasons.map((r) => r.why).join(' ')}` : ''].join(''))),
    fams.length > 1 ? familiesCard(fams) : null];
  }
  const openDay = (day) => openDayPanel(c, av, day);
  const total = av.periods.reduce((n, p) => n + p.days, 0);
  return [
    bar, prob,
    tilesView(av),
    section('la-timeline', 'Timeline', `${av.pattern} · ${av.from} → ${av.lastDay} · ${plural(total, 'day')} · each band is one period below`,
      [bandView(av), h('div.la-ends.mono', h('span', av.from), h('span', av.lastDay === av.today ? `today ${av.today}` : av.lastDay))]),
    section('la-map', 'Day map', 'one square per day · hover for what is there, click to open the day',
      dayMapView(av, { range: S.range, onRange: (n) => { S.range = n; bump(); }, onDay: openDay })),
    h('div.la-row',
      periodsCard(c, av, openDay),
      missingCard(av)),
    familiesCard(fams),
  ];
}

/* ------------------------------------ periods + comments ------------------------------------ */

function notesFor(c, av) {
  const ns = notes.get(c.id);
  if (!ns || ns.state !== 'ok') return { ns, match: null };
  return { ns, match: matchNotes(ns.list, av.periods, { cluster: c.id, family: av.pattern }) };
}

function periodsCard(c, av, openDay) {
  const { ns, match } = notesFor(c, av);
  const may = mayWriteNotes(state.caller);
  const comment = (p) => commentCell(c, av, p, ns, match, may);
  const status = !ns || ns.state === 'loading' ? h('div.muted.la-cmt-note', 'Reading comments…')
    : ns.state === 'error' ? h('div.la-cmt-err', { role: 'status' }, `Comments could not be read: ${ns.why}. This is not "no comments".`)
      : match && match.orphans.length ? h('div.muted.la-cmt-note', `${plural(match.orphans.length, 'comment')} written for days no longer in any period: `,
        match.orphans.map((n) => `${n.from} → ${n.to}: “${n.text}” (${n.by || 'unknown'})`).join(' · ')) : null;
  return section('la-pcard', 'Periods', 'consecutive days with the same availability, oldest first · Days opens the first day',
    [periodsTable(av, { onDay: openDay, comment }), status,
      h('div.muted.la-cmt-note', 'Comments are what people wrote, with name and time, kept apart from what ElasticPro worked out. They go into Copy table and CSV; an edit keeps the earlier text.')],
    [h('button.btn.sm#la-copy', { type: 'button', onclick: () => copyText(tableText(c, av, '\t'), 'Table') }, 'Copy table'),
      h('button.btn.sm#la-csv', { type: 'button', onclick: () => exportCsv(c, av) }, 'CSV')]);
}

function commentCell(c, av, p, ns, match, may) {
  if (!ns || ns.state === 'loading') return h('span.muted', '…');
  if (ns.state !== 'ok') return h('span.muted', { title: `Comments could not be read: ${ns.why}` }, 'not read');
  const here = (match && match.byPeriod.get(p.n)) || [];
  const editing = S.edit && S.edit.from === p.from && S.edit.to === p.to ? S.edit : null;
  const out = [];
  for (const m of here) {
    if (editing && editing.id === m.note.id) { out.push(editor(c, av, p, editing)); continue; }
    const hist = Array.isArray(m.note.history) ? m.note.history : [];
    out.push(h('div.la-note', { dataset: { id: String(m.note.id) } },
      h('div.la-note-t', m.note.text),
      h('div.la-note-by.muted', `${m.note.by || 'unknown'} · ${m.note.at ? dt(m.note.at) : 'time not known'}`,
        hist.length ? h('span', { title: hist.map((x) => `${x.by || 'unknown'} · ${x.at ? dt(x.at) : ''}: ${x.text}`).join('\n') }, ` · edited (${plural(hist.length, 'earlier text')})`) : null),
      m.changed ? h('div.la-note-moved', `written for ${m.note.from} → ${m.note.to}, the period has changed since`) : null,
      may ? h('button.btn.sm.ghost.la-cmt-edit', { type: 'button', onclick: () => { S.edit = { from: p.from, to: p.to, id: m.note.id, nfrom: m.note.from, nto: m.note.to, draft: m.note.text }; bump(); } }, 'Edit') : null));
  }
  if (editing && !editing.id) out.push(editor(c, av, p, editing));
  else if (may && !here.some((m) => !m.changed) && !editing) {
    out.push(h('button.btn.sm.ghost.la-cmt-add', { type: 'button', onclick: () => { S.edit = { from: p.from, to: p.to, id: null, nfrom: p.from, nto: p.to, draft: '' }; bump(); } }, '+ Add comment'));
  }
  return out.length ? out : h('span.muted', '—');
}

function editor(c, av, p, ed) {
  const input = h('input.la-cmt-in', { type: 'text', maxLength: NOTE_MAX, value: ed.draft, placeholder: 'What happened on these days?',
    'aria-label': `Comment for ${p.from} to ${p.to}`, oninput: (e) => { ed.draft = e.target.value; },
    onkeydown: (e) => { if (e.key === 'Enter') { e.preventDefault(); save(); } else if (e.key === 'Escape') { e.preventDefault(); S.edit = null; bump(); } } });
  const busy = (b) => { for (const el of [input, saveBtn, cancelBtn, removeBtn]) if (el) el.disabled = b; };
  async function save() {
    const text = ed.draft.trim();
    if (!text) { if (ed.id) return remove(); S.edit = null; bump(); return; }
    busy(true);
    const r = await setNote({ cluster: c.id, family: av.pattern, from: ed.nfrom, to: ed.nto, text, id: ed.id });
    busy(false);
    if (!r.ok) { toast(`Comment not saved: ${r.why}`, 'err', 6000); return; }
    toast('Comment saved', 'ok', 1600);
    S.edit = null;
    if (r.notes) notes.set(c.id, { state: 'ok', list: r.notes, why: '' }); else loadNotes(c);
    bump();
  }
  async function remove() {
    busy(true);
    const r = await clearNote(ed.id);
    busy(false);
    if (!r.ok) { toast(`Comment not removed: ${r.why}`, 'err', 6000); return; }
    toast('Comment removed', 'ok', 1600);
    S.edit = null;
    if (r.notes) notes.set(c.id, { state: 'ok', list: r.notes, why: '' }); else loadNotes(c);
    bump();
  }
  const saveBtn = h('button.btn.sm.primary.la-cmt-save', { type: 'button', onclick: save }, 'Save');
  const cancelBtn = h('button.btn.sm.ghost', { type: 'button', onclick: () => { S.edit = null; bump(); } }, 'Cancel');
  const removeBtn = ed.id ? h('button.btn.sm.ghost.la-cmt-remove', { type: 'button', onclick: remove }, 'Remove') : null;
  setTimeout(() => { if (input.isConnected) input.focus(); }, 0);
  return h('div.la-cmt-ed', input, saveBtn, cancelBtn, removeBtn);
}

const COLS = ['Cluster', 'Pattern', 'From', 'To', 'Days', 'Where the logs are', 'Why (worked out)', 'Live indices', 'Live indices in a successful snapshot',
  'Held in successful snapshots', 'Named in snapshots not counted', 'Comment (people)'];

function tableRows(c, av) {
  const { ns, match } = notesFor(c, av);
  return av.periods.map((p) => ({
    Cluster: c.name, Pattern: av.pattern, From: p.from, To: p.to, Days: p.days, 'Where the logs are': STATE_LABEL[p.state],
    'Why (worked out)': p.why, 'Live indices': p.live, 'Live indices in a successful snapshot': p.backed,
    'Held in successful snapshots': p.held.map((e) => `${e.repo}/${e.name}`).join(' '),
    'Named in snapshots not counted': p.notCounted.map((e) => `${e.repo}/${e.name} (${e.state})`).join(' '),
    'Comment (people)': !ns || ns.state !== 'ok' ? `comments could not be read${ns && ns.why ? `: ${ns.why}` : ''}`
      : ((match.byPeriod.get(p.n) || []).map((m) => noteLine(m)).join(' | ')),
  }));
}

function tableText(c, av, sep) {
  const rows = tableRows(c, av);
  const cell = (v) => String(v ?? '').replace(/[\t\n\r]+/g, ' ');
  return [COLS.join(sep), ...rows.map((r) => COLS.map((k) => cell(r[k])).join(sep))].join('\n');
}

function exportCsv(c, av) {
  const safe = (s) => String(s).replace(/[^A-Za-z0-9._-]+/g, '_');
  download(`log-availability-${safe(c.name)}-${safe(av.pattern === ALL_DATED ? 'all-dated' : av.pattern)}-${av.today}.csv`, toCsv(tableRows(c, av), COLS), 'text/csv');
}

/* ------------------------------------- missing days ------------------------------------- */

export function missingCard(av) {
  const none = av.periods.filter((p) => p.state === 'none');
  const unk = av.periods.filter((p) => p.state === 'unknown');
  const body = [];
  if (!none.length) {
    body.push(h('div.la-allgood', h('div.la-allgood-t', 'No missing day'),
      h('div.muted', `every ${av.pattern === ALL_DATED ? 'dated' : av.pattern} day from ${av.from} to ${av.lastDay === av.today ? 'today' : av.lastDay} is live or in a successful snapshot${unk.length ? ', or not known (below)' : ''}`)));
  } else {
    for (const p of none) {
      body.push(h('div.la-miss', { dataset: { from: p.from } },
        h('div.la-miss-h', sw('none'), h('span.mono', `${p.from} → ${p.to}`), h('span.la-grow'), h('b', plural(p.days, 'day'))),
        h('div.la-miss-why', p.why)));
    }
  }
  if (unk.length) {
    body.push(h('h3.la-h3', `Not known · ${plural(av.counts.unknown, 'day')}`));
    body.push(h('div.la-unk', ...unk.map((p) => h('div.mono', sw('unknown'), `${p.from} → ${p.to} · ${plural(p.days, 'day')}`)),
      h('div.muted', 'These days are not counted as missing.'),
      h('ul.la-reasons', ...av.reasons.map((r) => h('li', r.why, ' ', h('b', 'Fix: '), r.fix)))));
  } else if (av.reasons.length) {
    body.push(h('h3.la-h3', 'Not every snapshot could be read'),
      h('ul.la-reasons', ...av.reasons.map((r) => h('li', r.why, ' ', h('b', 'Fix: '), r.fix))),
      h('div.muted', 'Every day without a live index is held in a successful snapshot read, so no day is left not known.'));
  }
  const g = av.gap;
  body.push(h('h3.la-h3', 'Newest live index'),
    h('div.la-newest', !g || !g.newest ? `no live ${av.pattern === ALL_DATED ? '' : `${av.pattern} `}index carries a date up to today`
      : g.days === 0 ? `today, ${g.newest} · no gap at the end`
        : `${g.newest} · ${plural(g.days, 'day')} ago${g.days === 1 ? ' (today has no index yet)' : ''}`));
  const notes = [];
  if (av.undated) notes.push(`${plural(av.undated, 'live index', 'live indices')} ${av.pattern === ALL_DATED ? '' : `matching ${av.pattern} `}carry no date in the name and are on no day.`);
  if (av.badDates) notes.push(`${plural(av.badDates, 'live index', 'live indices')} carry a date that does not exist and are on no day.`);
  if (av.ahead) notes.push(`${plural(av.ahead, 'day')} dated after today ${av.today} (an index name with a future date, often a device clock).`);
  if (av.outside.before) notes.push(`${plural(av.outside.before, 'day')} dated before ${av.outside.window.from} (the oldest ${av.outside.first}) are left out: days reach ${MAP_YEARS_BACK} years back.`);
  if (av.outside.after) notes.push(`${plural(av.outside.after, 'day')} dated after ${av.outside.window.to} (the latest ${av.outside.last}) are left out.`);
  if (notes.length) body.push(h('ul.la-notes.muted', ...notes.map((t) => h('li', t))));
  return section('la-missing', `Missing days · ${av.counts.none}`, null, body);
}

/* -------------------------------------- families -------------------------------------- */

function familiesCard(fams) {
  const r = (x) => (x && x.from ? `${x.from} → ${x.to}` : 'none');
  return section('la-fams-card', 'By index family', 'the index name without its date · a row switches the page to that family',
    h('div.tbl-wrap.la-scroll', h('table.tbl#la-fams',
      h('thead', h('tr', h('th', 'Family'), h('th', 'Live from → to'), h('th.num', 'Live days'), h('th', 'Backed up from → to'),
        h('th.num', 'Backed-up days'), h('th.num', 'Missing'), h('th.num', 'Not known'), h('th', 'Newest live'))),
      h('tbody', ...fams.map((f) => h(`tr${f.shown ? '.la-shown' : ''}`, { dataset: { family: f.family } },
        h('td.mono', f.shown ? h('b', f.family) : h('button.btn.sm.ghost.la-fam', { type: 'button', title: `Show ${f.family}`, onclick: () => { S.pattern = f.family; S.edit = null; bump(); } }, f.family),
          f.shown ? h('span.la-tag', ' shown') : null),
        h('td.mono', r(f.live)), h('td.num', f.live ? String(f.live.days) : '–'),
        h('td.mono', r(f.backed)), h('td.num', f.backed ? String(f.backed.days) : '–'),
        h(`td.num${f.missing ? '.la-bad' : ''}`, f.missing === null ? '–' : String(f.missing)),
        h('td.num', f.unknown === null ? '–' : String(f.unknown)),
        h('td.mono', f.newest || 'none')))))));
}
