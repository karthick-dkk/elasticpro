/**
 * Reports › Overview (docs/REPORTS.md, board 1): the fleet, one line per cluster.
 *
 * Sizes: event_logsize from each cluster's daily record (core/volume-daily.js —
 * fleetEventTotals for the tiles, eventYesterday / perDayEventBytes / eventVsAvgPct /
 * eventMonthSoFar per row). Disk: data nodes only (core/volume.js dataNodeDisk). Fits /
 * short by: core/volume.js storagePlanRow, the same row the Storage plan draws.
 */

import { h, svg } from '../lib/dom.js';
import { bytes, num, toCsv, download, downloadBytes, plural } from '../lib/fmt.js';
import { card, statTile, empty } from '../pages/common.js';
import { hhmm, utcDay, shortDay, eventYesterday, eventWindow, eventVsAvgPct, vsAvgWords, eventMonthSoFar, fleetEventTotals, notFinalDay, notFinalText, daysCoverText, recordEmptyWhy, NEEDS_VERSION,
  periodVolume, VOLUME_PERIODS, DEFAULT_VOLUME_PERIOD, avgChange, topChanges, dayRange } from '../core/volume-daily.js';
import { DISK_LASTS_BASIS } from '../core/volume.js';
import { noRepository } from '../core/snapshot-restorable.js';
import { workbook, XLSX_MIME } from '../lib/xlsx.js';
import { clusterFigures, recordEntry, recordState, RATE_DAYS } from './record.js';
import { layoutOf, setLocalLayout, layoutNote, canShare, shareWhy, shareLayout } from './layouts.js';
import { layoutTable, layoutCsv, layoutSortCols } from './table.js';
import { tableSort } from '../lib/table-sort.js';
import { columnsMenu } from '../lib/columns.js';
import { amber, muted, tag, loading, sizeOr, change, changeText, daysText, runwayLevel, gbCell, clustersOf } from './cells.js';

const TABLE = 'overview';
const PILL = { red: 'red', yellow: 'yellow', green: 'green' };

/**
 * Where a cluster's record stands (pure; `ent` is record.js recordEntry): still coming, the error of
 * the last read — which may sit beside an older record kept from before (a forced re-read that
 * failed) — and when the record shown was read.
 */
export function recordStatus(record, ent) {
  return { waiting: !record && (!ent || ent.loading), recordError: ent && ent.error ? ent.error : null,
    recordAt: record && ent && ent.at ? ent.at : null };
}

/** One line per cluster: the figures every column reads. */
function rowOf(c) {
  const f = clusterFigures(c);
  const ent = recordEntry(c.id);
  const today = utcDay();
  const y = f.record ? eventYesterday(f.record, { today }) : null;
  return {
    ...f,
    ...recordStatus(f.record, ent),
    // Why there is no event_logsize to show for it (unknown is not zero): one definition with Daily.
    why: f.record ? recordEmptyWhy(f.record, { event: true }) : null,
    yesterday: y ? y.value : null,
    yesterdayFinal: y && y.value !== null ? !notFinalDay(y.row) : null,
    vsAvg: f.record ? eventVsAvgPct(f.record, y.day, RATE_DAYS, { today }) : null,
    vsWords: f.record ? vsAvgWords(f.record, y.day, RATE_DAYS, { today }) : null,
    window: f.record ? eventWindow(f.record, RATE_DAYS, { today }) : null,
    month: f.record ? eventMonthSoFar(f.record, { today }) : null,
  };
}

/** Why a cluster's line has no figure, in one sentence: what the record says, else what it could be. */
const whyText = (r) => (r.recordError ? `The daily record could not be read: ${r.recordError}`
  : r.why ? `${r.why.reason} ${r.why.detail}` : 'No event_logsize in the record: the field is not in the mapping, or nothing was collected yet.');
const unknownSize = (r) => (r.waiting ? loading() : amber('not measured', whyText(r)));
const size = (r, v) => (typeof v === 'number' ? bytes(v) : unknownSize(r));
/** A size over several days, with how many of them were measured when not all, and how many may still move. */
function daysSize(r, v, measured, of, notFinal) {
  if (typeof v !== 'number' || (measured >= of && !notFinal)) return size(r, v);
  const short = [measured < of ? `${measured}/${of} d` : null, notFinal ? 'not final' : null].filter(Boolean).join(' · ');
  return h('span', { title: [`${daysCoverText(measured, of)} measured`, notFinalText(notFinal)].filter(Boolean).join(' · ') }, bytes(v), ' ', h('span.muted', short));
}
/** Why this cluster's backups cannot be judged ('' when they can, or are ULM's). */
function backupUnknown(r) {
  const p = r.plan;
  if (p.ulm) return '';
  if (noRepository(r.data)) return 'no repository';
  if (p.backupWhy === 'not set') return 'no snapshotRetention';
  if (p.backupWhy === 'no capacity') return 'no backupCapacity';
  return p.backupShortfall === null ? 'no event_logsize per day' : '';
}

function liveFit(r) {
  const p = r.plan;
  if (p.liveWhy === 'not set') return { text: 'not set', node: amber('not set', 'Set liveRetention on the cluster (Edit cluster › Live retention)') };
  if (p.liveShortfall === null) return { text: 'not measured', node: r.waiting ? loading() : amber('not measured', p.liveWhy === 'disk not measured' ? r.disk.reason : 'No event_logsize per day yet') };
  if (p.liveShortfall > 0) return { text: `short by ${bytes(p.liveShortfall)}`, node: tag(`short by ${bytes(p.liveShortfall)}`, 'red') };
  return { text: 'fits', node: tag('fits', 'green') };
}

function backupFit(r) {
  const p = r.plan;
  if (p.ulm) return { text: 'ULM · S3', node: tag('ULM · S3', 'grey', r.kind.ulm.bucket ? `Archived to S3 by ULM (bucket ${r.kind.ulm.bucket})` : 'Archived to S3 by ULM') };
  if (backupUnknown(r) === 'no repository') return { text: 'not measured · no repository', node: amber('not measured', 'No snapshot repository is registered on this cluster') };
  if (p.backupWhy === 'not set') return { text: 'not set', node: amber('not set', 'Set snapshotRetention on the cluster') };
  if (p.backupWhy === 'no capacity') return { text: 'not measured · no backupCapacity', node: amber('not measured', 'Set backupCapacity on the cluster: Elasticsearch cannot say how big a repository is') };
  if (p.backupShortfall === null) return { text: 'not measured', node: r.waiting ? loading() : amber('not measured') };
  if (p.backupShortfall > 0) return { text: 'does not fit', node: tag('does not fit', 'red', `short by ${bytes(p.backupShortfall)}`) };
  return { text: 'fits', node: tag('fits', 'green') };
}

/** The By cluster columns. Keys are what the shared layout (VOLUME_LAYOUT_SET table `overview`) stores. */
export function overviewDefs(openDaily) {
  return [
    { key: 'cluster', label: 'Cluster', locked: true, cell: (r) => h('b', r.cluster.name), csv: (r) => r.cluster.name },
    { key: 'type', label: 'Type', cell: (r) => tag(r.kind.label), csv: (r) => r.kind.label },
    { key: 'yesterday', label: 'Yesterday', num: true, title: 'event_logsize yesterday', cell: (r) => (r.yesterdayFinal === false ? daysSize(r, r.yesterday, 1, 1, 1) : size(r, r.yesterday)), csv: (r) => gbCell(r.yesterday), csvLabel: (n) => `${n} (GB)` },
    { key: 'avg7', label: `${RATE_DAYS}-day avg`, num: true, title: `event_logsize per day, mean of the last ${RATE_DAYS} finished days`, cell: (r) => daysSize(r, r.perDay, r.window ? r.window.measured : 0, RATE_DAYS, r.window ? r.window.notFinal : 0), csv: (r) => gbCell(r.perDay), csvLabel: (n) => `${n} (GB)` },
    { key: 'vsAvg', label: 'vs avg', num: true, title: `Yesterday against the ${RATE_DAYS} days before it`, cell: (r) => (r.vsAvg === null ? change(r.vsAvg) : h('span', { title: `Yesterday against ${r.vsWords}` }, change(r.vsAvg))), csv: (r) => changeText(r.vsAvg), csvLabel: (n) => `${n} (%)` },
    { key: 'monthSoFar', label: 'Month so far', num: true, title: 'event_logsize of this month\'s finished days',
      cell: (r) => (r.month && r.month.days === 0 ? muted('—', 'No finished day this month yet') : r.month ? daysSize(r, r.month.value, r.month.measured, r.month.days, r.month.notFinal) : size(r, null)),
      csv: (r) => gbCell(r.month ? r.month.value : null), csvLabel: (n) => `${n} (GB)` },
    { key: 'diskUsed', label: 'Data-node disk used', num: true, title: 'Disk on data nodes only, used of total',
      cell: (r) => (r.disk.measured ? h('span', { title: `${bytes(r.disk.used)} of ${bytes(r.disk.total)} on ${plural(r.disk.nodes, 'data node')}` }, `${r.disk.percent.toFixed(1)} %`) : amber('not measured', r.disk.reason)),
      csv: (r) => (r.disk.measured ? Math.round(r.disk.percent * 10) / 10 : null), csvLabel: (n) => `${n} (%)` },
    { key: 'diskLasts', label: 'Disk lasts', num: true, title: `${DISK_LASTS_BASIS.charAt(0).toUpperCase()}${DISK_LASTS_BASIS.slice(1)}`,
      cell: (r) => (r.lasts === null ? (r.waiting ? loading() : amber('not measured', !r.disk.measured ? r.disk.reason : 'No event_logsize per day yet'))
        : tag(daysText(r.lasts), PILL[runwayLevel(r.lasts)])),
      csv: (r) => (r.lasts === null ? null : Math.floor(r.lasts)), csvLabel: (n) => `${n} (days)` },
    { key: 'liveRetention', label: 'Live retention', cell: (r) => liveFit(r).node, csv: (r) => liveFit(r).text },
    { key: 'backups', label: 'Backups', cell: (r) => backupFit(r).node, csv: (r) => backupFit(r).text },
    { key: 'daily', label: 'Daily record', title: 'Open this cluster\'s daily record',
      cell: (r) => h('button.linkish', { type: 'button', onclick: () => openDaily(r.cluster.id), 'aria-label': `Daily record of ${r.cluster.name}` }, 'Daily ›'),
      csv: () => null, sort: false },
  ];
}

/** Keys of the By cluster table, in their default order: what the core must accept for `overview`. */
export const OVERVIEW_KEYS = overviewDefs(() => {}).map((d) => d.key);

/* ------------------------------------- tiles ------------------------------------- */

/**
 * The tiles' figures, each with how many of the clusters it covers (pure; `rows` are rowOf's):
 *   totals   fleetEventTotals over the records read
 *   disk     {known, within6, within2}
 *   backups  {ulm, of, known, noFit, why: {reason: clusters}}; `of` is the clusters not archived by ULM
 */
export function fleetTiles(rows, { today = utcDay() } = {}) {
  const lasts = rows.map((r) => r.lasts).filter((v) => v !== null && v !== undefined);
  const own = rows.filter((r) => !r.plan.ulm);
  const why = {};
  for (const r of own) { const w = backupUnknown(r); if (w) why[w] = (why[w] || 0) + 1; }
  const known = own.filter((r) => !backupUnknown(r));
  return {
    of: rows.length, totals: fleetEventTotals(rows.map((r) => r.record).filter(Boolean), { today, days: RATE_DAYS }),
    disk: { known: lasts.length, within6: lasts.filter((v) => v < 42).length, within2: lasts.filter((v) => v < 14).length },
    backups: { ulm: rows.length - own.length, of: own.length, known: known.length, noFit: known.filter((r) => r.plan.backupShortfall > 0).length, why },
  };
}

/** What each tile says: `{value, detail}` as text (value null = not measured). */
export function tileTexts(f) {
  const t = f.totals, of = f.of;
  const join = (...a) => a.filter(Boolean).join(' · ');
  const range = t.monthDays === 1 ? shortDay(t.monthFrom) : `${Number(t.monthFrom.slice(8, 10))}–${shortDay(t.monthTo)}`;
  const monthOf = t.monthDays * of;
  const whys = Object.entries(f.backups.why).map(([w, n]) => `${plural(n, 'cluster')} with ${w}`).join(' · ');
  const b = f.backups;
  return {
    yesterday: { value: t.yesterday === null ? null : bytes(t.yesterday),
      detail: join(t.vsAvgPct !== null ? `vs the ${RATE_DAYS} days before it${t.vsN < t.yesterdayN ? ` (${plural(t.vsN, 'cluster')})` : ''}` : 'event_logsize',
        clustersOf(t.yesterdayN, of), t.yesterdayNotFinal ? `${plural(t.yesterdayNotFinal, 'cluster')} not final` : null) },
    avg: { value: t.avg === null ? null : bytes(t.avg), detail: join('event_logsize', clustersOf(t.avgN, of)) },
    month: !t.monthDays ? { value: '—', detail: 'no finished day this month yet' }
      : t.month === null ? { value: null, detail: `0 of ${plural(of, 'cluster')}` }
        : { value: bytes(t.month), detail: join(range, t.monthMeasured < monthOf ? `${t.monthMeasured} of ${monthOf} cluster-days measured` : plural(t.monthDays, 'day'),
          clustersOf(t.monthN, of), notFinalText(t.notFinal)) },
    disk: !f.disk.known ? { value: null, detail: `0 of ${plural(of, 'cluster')} measured` }
      : { value: plural(f.disk.within6, 'cluster'), detail: join(`${num(f.disk.within2)} within 2 weeks`, `${clustersOf(f.disk.known, of)} measured`) },
    backups: !b.of ? { value: '—', detail: of ? 'every cluster archives to S3 (ULM)' : '' }
      : !b.known ? { value: null, detail: whys }
        : { value: num(b.noFit), detail: join(`${clustersOf(b.known, b.of)} measured`, whys) },
  };
}

function tiles(rows) {
  const f = fleetTiles(rows);
  const x = tileTexts(f);
  const v = (t, why) => (t.value === null ? (rows.some((r) => r.waiting) ? loading() : amber('not measured', why)) : t.value);
  const noEvents = 'No cluster has event_logsize in its record for these days';
  return h('div.grid.c5.rp-tiles',
    statTile('Ingested yesterday', v(x.yesterday, noEvents),
      f.totals.vsAvgPct === null ? x.yesterday.detail : h('span', change(f.totals.vsAvgPct), ` ${x.yesterday.detail}`)),
    statTile(`${RATE_DAYS}-day daily average`, v(x.avg, noEvents), x.avg.detail),
    statTile('Month so far', v(x.month, noEvents), x.month.detail),
    h(`div.stat${f.disk.within2 ? '.bad' : ''}`, { title: `Disk lasts: ${DISK_LASTS_BASIS}` }, h('div.k', 'Disk runs out within 6 weeks'),
      h(`div.v${f.disk.within6 && !f.disk.within2 ? '.rp-warn' : ''}`, v(x.disk, 'No cluster has both its data-node disk and its event_logsize per day measured')),
      h('div.d', x.disk.detail)),
    statTile('Backups that do not fit', v(x.backups, 'Set backupCapacity and snapshotRetention on the clusters'), x.backups.detail));
}

/* ------------------------------------- charts ------------------------------------- */

/**
 * A cluster's colour in the Daily volume ring: its own, from its id, whatever its rank — the same
 * cluster is the same colour on every visit and in every period (board 4: colour follows the
 * cluster, never its rank). Light chart colours (app.css --series-*), never the status colours.
 */
export const SLICE_COLOURS = Object.freeze(['var(--series-1)', 'var(--series-2)', 'var(--series-3)', 'var(--series-4)',
  'var(--series-5)', 'var(--series-6)', 'var(--series-7)', 'var(--series-8)']);
export function sliceColour(id) {
  let x = 2166136261;
  for (const ch of String(id || '')) { x ^= ch.codePointAt(0); x = Math.imul(x, 16777619) >>> 0; }
  return SLICE_COLOURS[x % SLICE_COLOURS.length];
}

/** The period the ring shows (7 d / 30 d / Month), for the visit. */
let period = DEFAULT_VOLUME_PERIOD;
/** How many slices are named on leader lines; every one is named on hover. */
export const NAMED_SLICES = 8;

/**
 * The ring's slices (pure; `rows` are rowOf's): one per cluster that measured event_logsize in the
 * period — NEVER grouped into "others" (the owner: a hundred clusters, each its own slice) —
 * largest first, with its share of the bytes measured; and the clusters with no figure, named apart
 * (no daily record, or none in the period: never a zero slice).
 *   { slices: [{ id, name, value, share, rank, measured, of, notFinal, colour }], total, of, from, to,
 *     none: [{ name, why }], waiting }
 * The figure is core/volume-daily.js periodVolume — the windows the By cluster table reads.
 */
/** A cluster drawn from a record kept from before, whose last read failed: `{name, at, error}`, or null. */
const staleOf = (r) => (r.record && r.recordError ? { name: r.cluster.name, at: r.recordAt, error: r.recordError } : null);
/**
 * The line under the ring and under Top 10 for those: the figures are the old record's, said with its
 * time and why the newer read is not there. One wording for both.
 */
export function staleLine(list) {
  if (!list || !list.length) return null;
  return list.map((x) => `${x.name}: showing the record read at ${x.at ? hhmm(x.at) : 'an earlier time'}; the last read failed: ${x.error}`).join(' · ');
}
/** Why a cluster has no record to read from: the read failed (with its error), or there is none. */
const recordMissingWhy = (r) => (r.recordError ? `the daily record could not be read: ${r.recordError}` : 'no daily record');
const someNames = (l, n) => `${l.slice(0, n).map((x) => x.name).join(', ')}${l.length > n ? ` and ${l.length - n} more` : ''}`;

/**
 * The line under the ring naming the clusters with no slice: those whose record could not be read
 * (with the error), apart from those with no figure for the period. Never "no record" for a failed read.
 */
export function noneNote(none) {
  const unread = none.filter((x) => x.unread);
  const absent = none.filter((x) => !x.unread);
  const parts = [];
  if (unread.length === 1) parts.push(`${unread[0].name}: ${unread[0].why}`);
  else if (unread.length) parts.push(`${plural(unread.length, 'cluster')}: the daily record could not be read (${someNames(unread, 6)})`);
  if (absent.length) parts.push(`${absent.length === 1 ? `${absent[0].name} has` : `${plural(absent.length, 'cluster')} have`} no daily record for this period${absent.length > 1 ? `: ${someNames(absent, 6)}` : ''}`);
  return `${parts.join(' · ')} — not in the ring, never 0.`;
}

export function donutSlices(rows, which = period, { today = utcDay() } = {}) {
  const got = [];
  const none = [];
  const stale = [];
  let of = null, from = null, to = null, waiting = 0;
  for (const r of rows) {
    if (r.waiting) { waiting += 1; continue; }
    const old = staleOf(r);
    if (old) stale.push(old);
    const p = r.record ? periodVolume(r.record, which, { today }) : null;
    if (p) { of = p.of; from = p.from; to = p.to; }
    if (!p || p.value === null) { none.push({ name: r.cluster.name, unread: !r.record && !!r.recordError, why: !r.record ? recordMissingWhy(r) : 'nothing measured in this period' }); continue; }
    got.push({ id: r.cluster.id, name: r.cluster.name, value: p.value, measured: p.measured, of: p.of, notFinal: p.notFinal, colour: sliceColour(r.cluster.id) });
  }
  if (of === null) { const p = periodVolume(null, which, { today }); of = p.of; from = p.from; to = p.to; }
  got.sort((a, b) => b.value - a.value || String(a.name).localeCompare(String(b.name)));
  const total = got.reduce((a, s) => a + s.value, 0);
  got.forEach((s, i) => { s.rank = i + 1; s.share = total > 0 ? (s.value / total) * 100 : 0; });
  return { slices: got, total, of, from, to, none, waiting, stale };
}

const sharePctText = (v) => `${v >= 10 ? Math.round(v) : v >= 1 ? v.toFixed(1) : v > 0 ? '<1' : '0'} %`;
const partText = (s) => (s.measured < s.of ? `${s.measured} of ${s.of} days` : '');
/** The words a slice is named by on hover. */
export function sliceTitle(s, count) {
  return `${s.name}, ${bytes(s.value)} · ${sharePctText(s.share)} of total · rank ${s.rank} of ${count}, measured ${s.measured} of ${s.of} days`
    + `${s.measured < s.of ? ', missing days not counted, never 0' : ''}${s.notFinal ? ` · ${notFinalText(s.notFinal)}` : ''}`;
}

/** An annular sector, angles in radians from 12 o'clock, clockwise. */
function sector(cx, cy, R, r, a0, a1) {
  const p = (rad, a) => `${(cx + rad * Math.sin(a)).toFixed(2)},${(cy - rad * Math.cos(a)).toFixed(2)}`;
  const large = a1 - a0 > Math.PI ? 1 : 0;
  if (a1 - a0 >= 2 * Math.PI - 1e-6) a1 = a0 + 2 * Math.PI - 1e-4;
  return `M${p(R, a0)}A${R},${R} 0 ${large} 1 ${p(R, a1)}L${p(r, a1)}A${r},${r} 0 ${large} 0 ${p(r, a0)}Z`;
}

/** Daily volume as a ring: every cluster its own slice, the eight largest named on leader lines (board 4). */
function dailyVolume(rows) {
  const d = donutSlices(rows, period);
  if (!d.slices.length) return noVolume(rows);
  const W = 700, H = 340, cx = W / 2, cy = H / 2, R = 112, r = 70;
  const count = d.slices.length;
  const centreBig = svg('text', { x: cx, y: cy - 4, 'text-anchor': 'middle', class: 'rp-dv-big' }, bytes(d.total));
  const centreSmall = svg('text', { x: cx, y: cy + 16, 'text-anchor': 'middle', class: 'rp-dv-small' }, `${num(count)} cluster${count === 1 ? '' : 's'}`);
  const say = (s) => {
    centreBig.textContent = s ? bytes(s.value) : bytes(d.total);
    centreSmall.textContent = s ? `${s.name} · ${sharePctText(s.share)}` : `${num(count)} cluster${count === 1 ? '' : 's'}`;
  };
  let a = 0;
  const arcs = d.slices.map((s) => {
    const span = d.total > 0 ? (s.value / d.total) * 2 * Math.PI : 0;
    const out = { s, a0: a, a1: a + span };
    a += span;
    return out;
  });
  const slicePaths = arcs.map(({ s, a0, a1 }) => svg('path', { d: sector(cx, cy, R, r, a0, a1), fill: s.colour, stroke: 'var(--surface-1, #fff)', 'stroke-width': 1,
    class: 'rp-dv-slice', 'data-cluster': s.id }, svg('title', {}, sliceTitle(s, count))));
  // A slice too thin to point at still answers: a hit area at least 1.5° wide over it, the thinnest on top.
  const MIN = (1.5 * Math.PI) / 180;
  const hits = arcs.slice().reverse().map(({ s, a0, a1 }) => {
    const mid = (a0 + a1) / 2, half = Math.max(MIN, a1 - a0) / 2;
    return svg('path', { d: sector(cx, cy, R + 4, r - 4, mid - half, mid + half), fill: 'transparent', class: 'rp-dv-hit', 'data-cluster': s.id,
      tabindex: 0, role: 'img', 'aria-label': sliceTitle(s, count),
      onmouseenter: () => say(s), onmouseleave: () => say(null), onfocus: () => say(s), onblur: () => say(null) }, svg('title', {}, sliceTitle(s, count)));
  });
  // The eight largest, named on leader lines: each side's labels kept at least 30 px apart.
  const named = arcs.slice(0, Math.min(NAMED_SLICES, count)).map(({ s, a0, a1 }) => {
    const mid = (a0 + a1) / 2;
    const right = Math.sin(mid) >= 0;
    return { s, mid, right, y: cy - (R + 18) * Math.cos(mid) };
  });
  for (const side of [true, false]) {
    const list = named.filter((n) => n.right === side).sort((x, y) => x.y - y.y);
    for (let i = 1; i < list.length; i += 1) if (list[i].y - list[i - 1].y < 30) list[i].y = list[i - 1].y + 30;
    const over = list.length ? list[list.length - 1].y - (H - 14) : 0;
    if (over > 0) list.forEach((n) => { n.y -= over; });
    for (let i = list.length - 2; i >= 0; i -= 1) if (list[i + 1].y - list[i].y < 30) list[i].y = list[i + 1].y - 30;
  }
  const leaders = named.map(({ s, mid, right, y }) => {
    const ox = cx + (R + 2) * Math.sin(mid), oy = cy - (R + 2) * Math.cos(mid);
    const ex = cx + (R + 18) * Math.sin(mid);
    const tx = right ? Math.max(ex + 8, cx + R + 40) : Math.min(ex - 8, cx - R - 40);
    const anchor = right ? 'start' : 'end';
    const lx = right ? tx + 4 : tx - 4;
    const part = partText(s);
    return svg('g', { class: 'rp-dv-lead', 'data-cluster': s.id },
      svg('polyline', { points: `${ox.toFixed(1)},${oy.toFixed(1)} ${ex.toFixed(1)},${y.toFixed(1)} ${tx.toFixed(1)},${y.toFixed(1)}`, fill: 'none', stroke: 'var(--border-strong)', 'stroke-width': 1 }),
      svg('text', { x: lx.toFixed(1), y: (y - 3).toFixed(1), 'text-anchor': anchor, class: 'rp-dv-name' }, s.name),
      svg('text', { x: lx.toFixed(1), y: (y + 11).toFixed(1), 'text-anchor': anchor, class: 'rp-dv-fig' }, `${bytes(s.value)} · ${sharePctText(s.share)}${part ? ` · ${part}` : ''}`));
  });
  const ring = svg('svg', { class: 'rp-dv', viewBox: `0 0 ${W} ${H}`, role: 'group',
    'aria-label': `event_logsize of each cluster from ${shortDay(d.from)} to ${shortDay(d.to)}: ${num(count)} clusters, ${bytes(d.total)} in all` },
  ...slicePaths, svg('g', { class: 'rp-dv-leads' }, ...leaders), ...hits, centreBig, centreSmall);
  const days = d.of;
  const partial = d.slices.filter((s) => s.measured < s.of).length;
  // Days in the period that are not final yet (they may still grow): said, with the clusters they are in.
  const unsettled = d.slices.filter((s) => s.notFinal > 0);
  const unsettledDays = unsettled.reduce((n, s) => n + s.notFinal, 0);
  return h('div.rp-dvw',
    h('div.rp-dv-total', h('b', bytes(d.total)), ` from ${shortDay(d.from)} to ${shortDay(d.to)} (${plural(days, 'day')}) · today is not final, so it is left out`,
      unsettled.length ? h('span', { dataset: { notFinal: String(unsettledDays) }, title: unsettled.map((s) => `${s.name}: ${notFinalText(s.notFinal)}`).join('\n') },
        ` · ${notFinalText(unsettledDays)} in ${plural(unsettled.length, 'cluster')}, still counted as they stand`) : null,
      ' · every cluster is its own slice, none merged into “others”'),
    ring,
    phoneList(d),
    h('div.muted.rp-dv-notes',
      h('div', `Shares are of the bytes measured${partial ? `; ${plural(partial, 'cluster')} measured only part of the period (missing days not counted, never 0)` : ''}. Thin slices are still drawn: rest the pointer on one to name it.`),
      d.waiting ? h('div', `${plural(d.waiting, 'cluster')}: reading the daily record…`) : null,
      d.stale.length ? h('div.rp-stale', staleLine(d.stale)) : null,
      d.none.length ? h('div.rp-dv-none', { title: d.none.map((x) => `${x.name}: ${x.why}`).join('\n') }, noneNote(d.none)) : null));
}

/** On a phone (board 4 phone): the clusters as a short ranked list under the ring, a finder, and "Show all". */
let phoneAll = false;
let phoneFind = '';
const PHONE_ROWS = 8;
function phoneList(d) {
  const q = phoneFind.trim().toLowerCase();
  const list = q ? d.slices.filter((s) => s.name.toLowerCase().includes(q)) : d.slices;
  const shown = q || phoneAll ? list : list.slice(0, PHONE_ROWS);
  const rowsEl = h('div.rp-dv-plist', ...shown.map((s) => h('div.rp-dv-prow', { title: sliceTitle(s, d.slices.length) },
    h('span.muted.rp-dv-rank', `#${s.rank}`), h('i', { style: { background: s.colour } }), h('span.rp-dv-pn', s.name),
    h('span.rp-dv-pv', bytes(s.value)), h('span.muted.rp-dv-ps', sharePctText(s.share)))));
  const box = h('div.rp-dv-phone',
    h('input.rp-dv-find', { type: 'search', placeholder: 'Find a cluster', value: phoneFind, 'aria-label': 'Find a cluster in the ring',
      oninput: (e) => { phoneFind = e.target.value; const nb = phoneList(d); box.replaceWith(nb); const i = nb.querySelector('input'); if (i) { i.focus(); i.setSelectionRange(i.value.length, i.value.length); } } }),
    rowsEl,
    !q && list.length > PHONE_ROWS ? h('div.rp-dv-pmore',
      phoneAll ? null : h('span.muted', `#${PHONE_ROWS + 1} to #${list.length} continue below`),
      h('button.btn.sm', { type: 'button', onclick: () => { phoneAll = !phoneAll; const nb = phoneList(d); box.replaceWith(nb); } },
        phoneAll ? `Show the first ${PHONE_ROWS}` : `Show all ${num(list.length)} clusters`)) : null);
  return box;
}

/**
 * No event_logsize in the period: why, per cluster (core/volume-daily.js recordEmptyWhy),
 * not a bare "nothing". One cluster shown: its reason. Several: the first three, by name.
 */
function noVolume(rows) {
  const generic = 'The daily record fills this in once a day; Collect now on Daily & monthly asks for it at once.';
  if (rows.some((r) => r.waiting)) return empty('Reading the daily record…');
  const said = rows.map((r) => ({ name: r.cluster.name, text: r.recordError ? `the daily record could not be read: ${r.recordError}` : r.why ? r.why.reason : null, why: r.why }))
    .filter((x) => x.text);
  if (rows.length === 1 && said.length === 1) {
    return empty(said[0].why ? said[0].why.reason : 'The daily record could not be read.', { detail: said[0].why ? said[0].why.detail : said[0].text });
  }
  if (!said.length) return empty(`No ${rows.length === 1 ? '' : 'cluster has '}event_logsize recorded in this period.`, { detail: generic });
  const shown = said.slice(0, 3).map((x) => `${x.name}: ${x.text}`).join(' · ');
  return empty('No event_logsize recorded in this period.', { detail: `${shown}${said.length > 3 ? ` · and ${plural(said.length - 3, 'more cluster')}` : ''}` });
}

/** The ring's period switch: 7 d · 30 d · Month. */
function periodSeg(ctx) {
  return h('div.seg.rp-dv-seg', { role: 'group', 'aria-label': 'Period' }, ...VOLUME_PERIODS.map((p) => h(`button${p.id === period ? '.on' : ''}`, {
    type: 'button', 'aria-pressed': String(p.id === period), dataset: { period: p.id },
    onclick: () => { if (period !== p.id) { period = p.id; ctx.redraw(); } } }, p.label)));
}

/* ----------------------------- Top 10 changes in the 7-day average ----------------------------- */

/** Every ranked cluster instead of the ten (the ⤢), for the visit. */
let changesAll = false;
const TOP_CHANGES = 10;
/**
 * "▲ +18.4 GB" / "▼ −7.30 MB": a change a day with its direction, in the page's one byte unit
 * (`bytes`: 1024-based, the unit chosen by size) — the same figures as the average beside it, and
 * a small change is never written as "0.00 GB".
 */
export function changePerDayText(bytesPerDay) {
  const n = Number(bytesPerDay);
  if (!Number.isFinite(n)) return '–';
  const fig = bytes(Math.abs(n));
  return n > 0 ? `▲ +${fig}` : n < 0 ? `▼ −${fig}` : '0 B';
}
/** "+22 %" / "−9.5 %" / "–" when the earlier week averaged 0. */
export function changePctText(p) {
  if (p === null || p === undefined || !Number.isFinite(p)) return '–';
  const a = Math.abs(p);
  const fig = a >= 10 ? Math.round(a).toString() : a.toFixed(1);
  return p > 0 ? `+${fig} %` : p < 0 ? `−${fig} %` : '0 %';
}

/**
 * The clusters whose 7-day average moved most (the owner, 2026-12-04, in place of "How long the
 * free disk lasts", which stays as the By cluster "Disk lasts" column and on Capacity): rises and
 * falls together, by how many GB a day, biggest first. Fewer than 14 complete days: not ranked, and
 * named under the list (never 0, never a change over part of a week).
 */
export function changeItems(rows, today = utcDay()) {
  return rows.filter((r) => !r.waiting).map((r) => ({ id: r.cluster.id, name: r.cluster.name, unread: !r.record && !!r.recordError, stale: staleOf(r),
    why: r.record ? null : recordMissingWhy(r), ch: r.record ? avgChange(r.record, { days: RATE_DAYS, today }) : null }));
}

/**
 * The line under Top 10 naming the clusters not ranked: a record that could not be read (with the
 * error, in the tooltip), apart from those with fewer than 14 complete days (each with its count).
 * `{text, title}`, or null when every cluster is ranked.
 */
export function notRankedNote(items) {
  const out = items.filter((x) => !x.ch || !x.ch.ranked).sort((a, b) => String(a.name).localeCompare(String(b.name)));
  if (!out.length) return null;
  const unread = out.filter((x) => x.unread);
  const none = out.filter((x) => !x.unread && !x.ch);
  const short = out.filter((x) => !x.unread && x.ch);
  const need = 2 * RATE_DAYS;
  const parts = [];
  if (unread.length) parts.push(`${unread.length === 1 ? '1 cluster is' : `${plural(unread.length, 'cluster')} are`} not ranked because the daily record could not be read: ${someNames(unread, 8)}`);
  if (none.length) parts.push(`${none.length === 1 ? '1 cluster has' : `${plural(none.length, 'cluster')} have`} no daily record: ${someNames(none, 8)}`);
  if (short.length) {
    const named = short.map((x) => ({ name: `${x.name} (${x.ch.have} of ${need})` }));
    parts.push(`${short.length === 1 ? '1 cluster has' : `${plural(short.length, 'cluster')} have`} fewer than ${need} complete days and ${short.length === 1 ? 'is' : 'are'} not ranked: ${someNames(named, 8)}`);
  }
  return { text: `${parts.join(' · ')} · By cluster below lists every one`, title: out.map((x) => `${x.name}: ${x.ch ? x.ch.why : x.why}`).join('\n') };
}

const leftOutText = (l) => (l.length > 4 ? `${l.length} days` : l.map(shortDay).join(', '));
/** The days a ranked cluster's change compares, in words (its row's tooltip). */
const changeDays = (c) => `${dayRange(c.curFrom, c.curTo)} against ${dayRange(c.prevFrom, c.prevTo)}`
  + `${c.leftOut.length ? ` · ${leftOutText(c.leftOut)} left out (not measured or not final)` : ''}`;
/**
 * The line over Top 10 saying which days are compared: one span when every ranked cluster uses the
 * same days, else that each uses its own newest 14 complete days. Null when none is ranked.
 */
const windowKey = (c) => `${c.curFrom}|${c.curTo}|${c.prevFrom}|${c.prevTo}|${c.leftOut.join(',')}`;
/** Whether every ranked cluster compares the same days (one line says them), or each its own (each row does). */
const sameWindows = (items) => { const r = items.filter((x) => x.ch && x.ch.ranked); return r.every((x) => windowKey(x.ch) === windowKey(r[0].ch)); };
export function daysUsedLine(items) {
  const r = items.filter((x) => x.ch && x.ch.ranked);
  if (!r.length) return null;
  if (!sameWindows(items)) {
    return 'Each cluster: its newest 7 complete days against the 7 complete days before them; a row that left days out says how many (its tooltip names them). A day not measured or not final is left out, never 0.';
  }
  return `Complete days ${changeDays(r[0].ch)}.`;
}
/** What the Top 10 average column is, and why it can differ from By cluster's 7-day avg. */
export const TOP_AVG_TITLE = `The mean a day of the newest ${RATE_DAYS} complete days (measured and final). By cluster's ${RATE_DAYS}-day avg is the last ${RATE_DAYS} days as they are, so the two differ while one of those days is not final or not measured.`;

export function changesCard(rows, today = utcDay()) {
  const items = changeItems(rows, today);
  const t = topChanges(items, changesAll ? Infinity : TOP_CHANGES);
  const max = Math.max(1, ...t.top.map((x) => Math.abs(x.ch.change)));
  const more = '#5b9bea', less = '#74c67e';
  const head = h('div.rp-ch.rp-ch-h', h('span', 'Cluster'), h('span'),
    h('span.n', { title: TOP_AVG_TITLE }, `${RATE_DAYS} complete days avg`),
    h('span.n', 'Change per day'), h('span.n', '%'));
  const own = !sameWindows(items);
  const lines = t.top.map((x) => h('div.rp-ch', { dataset: { cluster: x.id }, title: `${x.name}: ${bytes(x.ch.cur)} a day over ${dayRange(x.ch.curFrom, x.ch.curTo)} against ${bytes(x.ch.prev)} a day over ${dayRange(x.ch.prevFrom, x.ch.prevTo)}${x.ch.leftOut.length ? ` · ${leftOutText(x.ch.leftOut)} left out (not measured or not final)` : ''}` },
    h('span.mono.rp-ch-n', x.name,
      own && x.ch.leftOut.length ? h('span.muted.rp-ch-left', ` · ${plural(x.ch.leftOut.length, 'day')} left out`) : null),
    h('span.rp-ch-bar', h('i', { style: { width: `${Math.max(2, (Math.abs(x.ch.change) / max) * 100)}%`, background: x.ch.change >= 0 ? more : less } })),
    h('span.n', bytes(x.ch.cur)),
    h('b.n', changePerDayText(x.ch.change)),
    h('span.n.muted', changePctText(x.ch.pct))));
  const waiting = rows.filter((r) => r.waiting).length;
  const nr = notRankedNote(items);
  const used = daysUsedLine(items);
  return h('div.rp-chw',
    used ? h('div.muted.rp-ch-days', used) : null,
    t.top.length ? h('div.rp-ch-list', head, ...lines)
      : empty(waiting ? 'Reading the daily record…' : 'No cluster has 14 complete days yet', { detail: waiting ? null : `A change needs 14 complete days (measured and final) in the last ${4 * RATE_DAYS} finished days: the newest 7 against the 7 before them.` }),
    nr ? h('div.muted.rp-ch-nr', { title: nr.title }, nr.text) : null,
    items.some((x) => x.stale) ? h('div.rp-stale', staleLine(items.filter((x) => x.stale).map((x) => x.stale))) : null,
    h('div.legend', h('span', h('i', { style: { background: more } }), 'more per day'), h('span', h('i', { style: { background: less } }), 'less per day')));
}
const expandChanges = (ctx) => h('button.linkish.rp-ch-x', { type: 'button', 'aria-pressed': String(changesAll),
  'aria-label': changesAll ? 'Show the top 10 only' : 'Show every ranked cluster', title: changesAll ? 'Show the top 10 only' : 'Show every ranked cluster',
  onclick: () => { changesAll = !changesAll; ctx.redraw(); } }, changesAll ? '⤡' : '⤢');

/* ------------------------------------- section ------------------------------------- */

let menuState = null;
let menuBtn = null;

/**
 * @param ctx { clusters, redraw, openDaily(id), goSection(id) }
 */
export function overviewSection(ctx) {
  const defs = overviewDefs(ctx.openDaily);
  // The clusters in the order the header asks for (none: the order they are picked in).
  const rows = tableSort('reports.overview', { onChange: ctx.redraw }).apply(ctx.clusters.map(rowOf), layoutSortCols(defs));
  const layout = layoutOf(TABLE);
  if (!menuState) {
    menuState = { defs, layout, id: 'rp-cols-overview',
      onChange: (next) => setLocalLayout(TABLE, menuState.defs, next),
      onSave: (l) => shareLayout(TABLE, menuState.defs, l) };
  }
  Object.assign(menuState, { defs, layout, note: layoutNote(TABLE), canSave: canShare(TABLE), saveWhy: shareWhy(TABLE) });
  const banner = recordState.unsupported
    ? h('div.banner.warn', h('div', h('div.ttl', 'This server does not keep a daily volume record yet'),
      h('div', `Sizes need ElasticPro ${NEEDS_VERSION} or later on the server; they read "not measured" until then.`)))
    : recordState.noStore
      ? h('div.banner.warn', h('div', h('div.ttl', 'This server keeps no daily volume record'),
        h('div', 'It was started without a data directory. Set ELASTICPRO_DATA_DIR (the hosted image sets /app/data) and restart it.')))
      : null;
  return h('div.rp-section',
    banner,
    tiles(rows),
    h('div.grid.c2',
      // Board 4 (0.3.106): a ring, every cluster its own slice; beside it the ten biggest changes in
      // the 7-day average (the owner, 2026-12-04). "Disk lasts" stays in By cluster and on Capacity.
      card('Daily volume', 'event_logsize · share of each cluster', dailyVolume(rows),
        [periodSeg(ctx), h('button.linkish', { type: 'button', onclick: () => ctx.goSection('daily') }, 'Open daily ›')]),
      card(`Top ${TOP_CHANGES} changes in the ${RATE_DAYS}-day average`, `last ${RATE_DAYS} days vs the ${RATE_DAYS} days before · biggest change first`, changesCard(rows),
        [expandChanges(ctx)])),
    card('By cluster', `${plural(rows.length, 'cluster')} · one line each`,
      layoutTable({ defs, layout, rows, emptyText: 'No cluster is selected', sort: tableSort('reports.overview') }),
      [menuBtn || (menuBtn = columnsMenu(menuState)),
        h('button#rp-overview-csv.btn.sm', { type: 'button', onclick: () => exportOverview(defs, layout, rows) }, 'Export CSV')]));
}

/** What the file says beside the columns chosen: the days each average covers, and why a figure is not there. */
const NOTE_HEADS = ['Yesterday final', `${RATE_DAYS}-day avg days measured`, 'Month days measured', 'Not measured because'];
const noteCells = (r) => ({
  'Yesterday final': r.yesterdayFinal === null || r.yesterdayFinal === undefined ? null : r.yesterdayFinal ? 'yes' : 'not final',
  [NOTE_HEADS[1]]: r.window ? daysCoverText(r.window.measured, r.window.of) : null,
  'Month days measured': r.month && r.month.days ? daysCoverText(r.month.measured, r.month.days) : null,
  'Not measured because': typeof r.yesterday === 'number' && typeof r.perDay === 'number' ? null : r.waiting ? 'the daily record was not read yet' : whyText(r),
});

/** The By cluster table as a file: the columns as arranged, then the notes. */
export function overviewFile(defs, layout, rows) {
  const { headers, rows: out } = layoutCsv(defs, layout, rows);
  return { headers: [...headers, ...NOTE_HEADS], rows: out.map((o, i) => ({ ...o, ...noteCells(rows[i]) })) };
}

export function overviewCsv(ctx) {
  const rows = ctx.clusters.map(rowOf);
  const defs = overviewDefs(() => {});
  return overviewFile(defs, layoutOf(TABLE), rows);
}

function exportOverview(defs, layout, rows) {
  const { headers, rows: out } = overviewFile(defs, layout, rows);
  download(`reports-overview-${utcDay()}.csv`, toCsv(out, headers), 'text/csv');
}

/** The same lines as an .xlsx (Exports › Fleet overview). */
export function exportOverviewXlsx(ctx) {
  const { headers, rows } = overviewCsv(ctx);
  const bytesOut = workbook([{ name: 'Fleet overview', rows: [headers, ...rows.map((o) => headers.map((k) => o[k]))] }]);
  downloadBytes(`reports-overview-${utcDay()}.xlsx`, bytesOut, XLSX_MIME);
}

export function exportOverviewCsv(ctx) {
  const { headers, rows } = overviewCsv(ctx);
  download(`reports-overview-${utcDay()}.csv`, toCsv(rows, headers), 'text/csv');
}
