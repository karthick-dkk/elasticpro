/**
 * Log Delay › Reports (0.3.106, docs/LOGDELAY.md "Reports"; canvas 3VEPzAfxMDLDEErVncK96z):
 * Date-wise, Weekly, Trend and All reports. Every figure is the core's (core/logdelay-late.js
 * names the messages); this file draws them and asks.
 *
 * - Date-wise: one IST day, the devices late that day in the owner's eleven columns; Day with a
 *   calendar (a dot = built), "+ Generate new report", ⤓ .xlsx (whole report, or clusters ticked),
 *   the green "built" pill; the clusters with no reading at all at the END, never as zero late.
 * - Weekly: Thu 00:00 → Thu 00:00 IST; the day-by-day graph, By day, By device.
 * - Trend: delay % per cluster over 2 h / 6 h / 12 h / a day / a week; a cluster's details.
 * - All reports: the schedules and every kept file; a file no longer kept gets no Download.
 * Every graph has ⤢: a big view with Find, up to 8 clusters, the step, 8/30/90 days, full screen, .xlsx.
 */

import { h, svg, mount } from '../lib/dom.js';
import { nodeCache } from '../lib/keyed.js';
import { pageSlice, pagerBar } from '../lib/pager.js';
import { downloadBytes } from '../lib/fmt.js';
import { toast } from '../ui/menu.js';
import { modal } from '../ui/modal.js';
import { bus, clusters, state } from '../core/state.js';
import { navigateTo, canOpenPage } from '../core/intent.js';
import { todoTarget } from '../core/job-detail.js';
import { base64ToBytes, reportJobs } from '../core/reports.js';
import { saveReportFile } from '../ui/report-jobs.js';
import { ldHash } from '../core/logdelay-report.js';
import {
  istDay, dmy, addDays, weekOf, weekText, monthTitle, monthStep, calendarGrid, canPick, pctText, ofText, minutesText, trendText,
  COLUMNS, cellText, findRows, withDaysNotMeasured, findClusters, niceMax, countMax, loneIndexes, lineRuns, xAt, labelsThatFit, tickIndexes, lineStyle, DELAY_COLOUR, CRITICAL_COLOUR,
  STEPS, RANGES, MAX_LINES, ldrDay, ldrWeek, ldrTrend, ldrList, ldrFile, ldrGenerate, ldrXlsx, ldrReindex,
  mayGenerate, mayReindex, mailText, notListedText, noneMeasured, clustersText, soFarText,
} from '../core/logdelay-late.js';
import { pickId } from './boards.js';

const P = nodeCache();
const PER_PAGE = 50;
const SEG_LABELS = [['datewise', 'Date-wise'], ['weekly', 'Weekly'], ['trend', 'Trend'], ['all', 'All reports']];

const S = {
  repaint: () => {},
  day: null, week: null, calOpen: false, calMonth: null,
  res: {}, asked: {}, loading: {},
  find: '', page: 0, weekFind: '', weekPage: 0, devPage: 0,
  step: 'day', days: 8, detail: null, trendPage: 0,
  show: 'all', jobs: null,
};

const today = () => istDay(Date.now());
const scope = () => { const id = pickId(); return id ? [id] : []; };
const fmtDate = (ms) => { const d = new Date(ms + 330 * 60_000); return `${d.toUTCString().slice(0, 3)} ${d.getUTCDate()} ${d.toUTCString().slice(8, 11)} ${String(d.getUTCHours()).padStart(2, '0')}:${String(d.getUTCMinutes()).padStart(2, '0')}`; };

/** Ask once per question; the answer redraws. */
function ask(key, sig, fn) {
  if (S.asked[key] === sig) return;
  S.asked[key] = sig;
  S.loading[key] = true;
  Promise.resolve(fn()).then((res) => {
    if (S.asked[key] !== sig) return;
    S.res[key] = res;
    S.loading[key] = false;
    S.repaint();
  });
}
const forget = (key) => { delete S.asked[key]; };

/**
 * A card of rows with a Find box (Date-wise, Weekly By day). Typing refills the rows only: the box
 * is the same element throughout, never rebuilt on a keystroke (0.3.109), and keeps the caret.
 * `find.set(v)` keeps what was typed; `body()` draws the rows from it. Kept per `key`.
 */
const finds = {};
function findCard(key, data, head, find, body) {
  const box = P.get(`${key}:rows`, '', () => h('div.ldr-findrows'));
  finds[key] = { set: find.set, fill: () => mount(box, ...body().filter(Boolean)) };
  const input = P.get(`${key}:find`, '', () => h(`input.ldr-find#${find.id}`, { type: 'search', placeholder: 'Find', 'aria-label': 'Find in the rows',
    oninput: (e) => { const f = finds[key]; f.set(e.target.value); f.fill(); } }));
  if (input.value !== find.value) input.value = find.value;
  finds[key].fill();
  return h('section.card.ldr-rows', { dataset: data }, h('div.card-h', ...head, input), box);
}

export function reportsBusy() { return Object.values(S.loading).some(Boolean); }
export function reportsLeave() { S.calOpen = false; S.asked = {}; }

/* ------------------------------------ shared pieces ------------------------------------ */

function segNav(seg) {
  return h('nav.ldr-segs', { 'aria-label': 'Log Delay reports' },
    ...SEG_LABELS.map(([id, label]) => h('a.btn.sm', { href: ldHash('reports', null, null, { seg: id }), dataset: { seg: id }, 'aria-current': seg === id ? 'page' : null }, label)));
}

function failNote(res) {
  if (!res || res.ok !== false) return null;
  return h('div.banner.warn.ldr-fail', { style: { margin: '6px 0' } }, res.message || res.kind || 'The core refused');
}

function pill(built, until) {
  // A day or week not over: no Built pill — every figure on the page is so far.
  if (until) return h('span.ldr-pill.ldr-pill-sofar', { dataset: { built: '0', sofar: '1' }, title: 'The period is not over (or a run is still writing it): its figures will change' }, soFarText(until));
  if (!built) return h('span.ldr-pill.ldr-pill-none.muted', { dataset: { built: '0' } }, 'not built yet');
  return h('span.ldr-pill.ldr-pill-built', { dataset: { built: '1' }, title: built.scheduled ? 'Built by the schedule' : `Built by ${built.by}` },
    `✓ Built ${fmtDate(built.at)} IST`);
}

/** "20,000 of 23,412 rows shown here; the .xlsx has them all." — only when the page has fewer than there are. */
function shownNote(shown, total, what) {
  return typeof total === 'number' && total > shown
    ? h('p.muted', { dataset: { ldr: 'shown' } }, `${shown.toLocaleString()} of ${total.toLocaleString()} ${what} shown here; the .xlsx has them all.`) : null;
}

function tile(label, value, sub, cls = '') {
  return h(`div.ldr-tile${cls}`, h('div.ldr-tile-label', label), h('div.ldr-tile-value', value === null || value === undefined ? '—' : String(value)), sub ? h('div.ldr-tile-sub.muted', sub) : null);
}

/**
 * The owner's eleven columns, in the owner's order (the .xlsx's too); the cluster is in the row's
 * tooltip and Find. A phone reads each row as a card (CSS).
 */
/** A header: a field name may break after its underscores (src_<wbr>hostname), never inside a word. */
function th(label) {
  const parts = String(label).split('_');
  return h('th', ...parts.flatMap((p, i) => (i < parts.length - 1 ? [`${p}_`, h('wbr')] : [p])));
}

function lateTable(rows) {
  return h('table.tbl.ldr-table',
    h('thead', h('tr', ...COLUMNS.map(([label]) => th(label)))),
    h('tbody', ...rows.map((r) => (r.notMeasuredDay ? notMeasuredDayRow(r) : h('tr', { dataset: { level: r.level || '', cluster: r.cluster || '' }, title: `Cluster: ${r.clusterName || r.cluster}` },
      ...COLUMNS.map(([label, key]) => (key === 'delayMin' ? minCell(r.delayMin, r.level, label, r.otherTz) : h('td', { dataset: { label } }, cellText(r, key)))))))));
}

/** A day of the week with nothing measured: one line saying so, never a missing day or 0. */
function notMeasuredDayRow(d) {
  const who = d.clusters.length ? `no reading from ${d.clusters.join(', ')}` : 'no device was measured';
  return h('tr.ldr-day-nm', { dataset: { ldr: 'day-not-measured', day: d.day } },
    h('td', { dataset: { label: COLUMNS[0][0] } }, d.date),
    h('td.muted', { colspan: COLUMNS.length - 1, dataset: { label: 'Late' } }, `not measured — ${who}: whether any device was late is not known, never 0`));
}

/** delay_min as a pill: yellow at the delay level, red at critical (the .xlsx's colours). */
function minCell(n, level, label, otherTz) {
  return h('td.num.ldr-min', { dataset: { label } },
    h('span.ldr-minpill', { dataset: { level: level || '' }, title: otherTz ? 'raw minutes: the device is in another time zone' : '' }, minutesText(n)));
}

/** The clusters with readings but too many failed tries: listed, not counted as fully measured. */
function partlyCard(list, when) {
  if (!list || !list.length) return null;
  return h('section.card.ldr-nm', { dataset: { ldr: 'partly' } },
    h('div.card-h', h('h3', `Clusters partly measured ${when}`), h('span.muted', `${list.length} · their late devices are listed; their count may be short`)),
    h('table.tbl.ldr-table.ldr-nm-table',
      h('thead', h('tr', h('th', 'Cluster'), h('th', 'Runs'), h('th', 'Tries failed'), h('th', 'Why the rest failed'))),
      h('tbody', ...list.map((n) => h('tr',
        h('td', { dataset: { label: 'Cluster' } }, n.name || n.cluster),
        h('td', { dataset: { label: 'Runs' } }, n.when || ''),
        h('td', { dataset: { label: 'Tries failed' } }, n.tries === null || n.tries === undefined ? 'no try recorded' : `${n.failed} of ${n.tries}`),
        h('td', { dataset: { label: 'Why' } }, n.reason || ''))))));
}

/** The clusters with no reading at all, at the end of the page — never as zero late. */
function notMeasuredCard(list, when) {
  if (!list || !list.length) return null;
  const link = (n) => {
    const t = todoTarget(n, canOpenPage);
    if (!t) return '—';
    if (!t.page) return h('span', { title: t.text }, t.label);
    return h('a', { href: '#', title: t.text, onclick: (e) => { e.preventDefault(); navigateTo(t.page, { cluster: n.cluster }); } }, `${t.label} ›`);
  };
  return h('section.card.ldr-nm', { dataset: { ldr: 'not-measured' } },
    h('div.card-h', h('h3', `Clusters with no reading ${when}`), h('span.muted', `${list.length} · not counted above: unknown is not zero`)),
    h('table.tbl.ldr-table.ldr-nm-table',
      h('thead', h('tr', h('th', 'Cluster'), h('th', 'When'), h('th', 'Tries failed'), h('th', 'Reason'), h('th', 'Fix'))),
      h('tbody', ...list.map((n) => h('tr',
        h('td', { dataset: { label: 'Cluster' } }, n.name || n.cluster),
        h('td', { dataset: { label: 'When' } }, n.when || ''),
        h('td', { dataset: { label: 'Tries failed' } }, n.tries === null || n.tries === undefined ? 'no try recorded' : `${n.failed} of ${n.tries}`),
        h('td', { dataset: { label: 'Reason' } }, n.reason || ''),
        h('td', { dataset: { label: 'Fix' } }, link(n)))))));
}

function footnote(before, levels) {
  return h('p.muted.ldr-foot', { dataset: { ldr: 'footnote' } },
    'delay_min is the average of the day’s late readings of a device and log type, in minutes corrected for the device’s time zone (as the Live tab shows them). ',
    'A device whose logs carry another zone’s time that could not be corrected is a row of its own with its raw minutes — 330.059 is about 5 h 30 min. ',
    `Levels: ${levels || 'each cluster’s own (Settings › Log delay)'}. `,
    'Days are IST (00:00–24:00); event_created is the event time of the day’s newest late reading, IST; it shows — when that time came from a fallback field (when the log was stored, not when the event happened). ',
    'A field not in the logs shows —.',
    before ? ` ${before.toLocaleString()} readings were stored before ElasticPro 0.3.106 read company, branch, device_ip, device and device_status: their rows show — for those fields.` : '');
}

/* ------------------------------------ export ------------------------------------ */

async function saveXlsx(o) {
  const res = await ldrXlsx(o);
  if (!res.ok) { toast(`Not exported: ${res.message || res.kind || 'refused'}`, 'err', 6000); return res; }
  downloadBytes(res.name, base64ToBytes(res.base64), res.mime);
  return res;
}

/**
 * ⤓ .xlsx asks first: the whole report, or the clusters ticked (Find, Select all, Clear). One
 * file either way; its About sheet names the clusters chosen.
 */
export function exportDialog(o) {
  const per = (o.perCluster || []).slice().sort((a, b) => (b.lateRows || 0) - (a.lateRows || 0) || String(a.name).localeCompare(String(b.name)));
  const total = per.reduce((n, c) => n + (c.lateRows || 0), 0);
  const picked = new Set();
  let mode = 'whole';
  let q = '';
  const list = h('div.ldr-ticks');
  const count = h('span.muted');
  const drawList = () => {
    const shown = findClusters(per, q);
    mount(list, ...shown.map((c) => h('label.ldr-tick', h('input', { type: 'checkbox', checked: picked.has(c.cluster), onchange: (e) => { if (e.target.checked) picked.add(c.cluster); else picked.delete(c.cluster); mode = 'some'; sync(); } }),
      h('span', c.name), h('span.muted', c.measured === false ? 'no reading' : `${c.lateRows} late${c.coverage === 'partly' ? ' · partly measured' : ''}`),
      c.runs ? h('span.muted', ` · ${c.runs}`) : null)));
  };
  const rows = () => per.filter((c) => picked.has(c.cluster)).reduce((n, c) => n + (c.lateRows || 0), 0);
  const whole = h('input', { type: 'radio', name: 'ldr-x', checked: true, onchange: () => { mode = 'whole'; sync(); } });
  const some = h('input', { type: 'radio', name: 'ldr-x', onchange: () => { mode = 'some'; sync(); } });
  const sync = () => {
    whole.checked = mode === 'whole'; some.checked = mode === 'some';
    count.textContent = ` · ${picked.size} chosen · ${rows()} late rows`;
    list.hidden = mode !== 'some';
  };
  const find = h('input.ldr-find#ldr-find-x', { type: 'search', placeholder: 'Find a cluster', 'aria-label': 'Find a cluster', oninput: (e) => { q = e.target.value; mode = 'some'; drawList(); sync(); } });
  drawList(); sync();
  return modal('Export .xlsx', o.title, [
    h('label.ldr-choice', whole, h('b', 'Whole report'), h('span.muted', ` · ${o.scopeText} · ${total} late rows`)),
    h('label.ldr-choice', some, h('b', 'Specific clusters'), count),
    h('div.ldr-pick', find,
      h('div.ldr-pick-btns', h('button.btn.sm', { type: 'button', onclick: () => { findClusters(per, q).forEach((c) => picked.add(c.cluster)); mode = 'some'; drawList(); sync(); } }, 'Select all'),
        h('button.btn.sm', { type: 'button', onclick: () => { picked.clear(); drawList(); sync(); } }, 'Clear'),
        h('span.muted', 'clusters with late devices first')), list),
    h('p.muted', 'One .xlsx file; its About sheet names the clusters chosen.'),
  ], (ctx) => [
    h('button.btn', { type: 'button', onclick: () => ctx.done(null) }, 'Cancel'),
    h('button.btn.primary', { type: 'button', dataset: { ldr: 'download' }, onclick: (e) => ctx.run(e.currentTarget, async () => {
      if (mode === 'some' && !picked.size) { ctx.msg('Tick at least one cluster, or choose Whole report.'); return; }
      const res = await saveXlsx({ ...o.msg, chosen: mode === 'some' ? [...picked] : null, scope: o.msg.scope });
      if (res.ok) ctx.done(true);
    }) }, '⤓ Download'),
  ], { width: '560px', cls: 'ldr-export' });
}

/* ------------------------------------ Date-wise ------------------------------------ */

function calendar(builtSet) {
  const t = today();
  const ym = S.calMonth || (S.day || t).slice(0, 7);
  const weeks = calendarGrid(ym, t, builtSet);
  const pick = (key) => { S.day = key; S.calOpen = false; S.page = 0; S.repaint(); };
  return h('div.ldr-cal', { role: 'dialog', 'aria-label': 'Pick a day' },
    h('div.ldr-cal-head',
      h('button.btn.sm', { type: 'button', 'aria-label': 'Previous month', onclick: () => { S.calMonth = monthStep(ym, -1); S.repaint(); } }, '‹'),
      h('b', monthTitle(ym)),
      h('button.btn.sm', { type: 'button', 'aria-label': 'Next month', onclick: () => { S.calMonth = monthStep(ym, 1); S.repaint(); } }, '›')),
    h('div.ldr-cal-grid', ...['Mo', 'Tu', 'We', 'Th', 'Fr', 'Sa', 'Su'].map((d) => h('span.ldr-cal-dow', d)),
      ...weeks.flat().map((c) => h('button.ldr-cal-day', {
        type: 'button', disabled: !c.pick, dataset: { day: c.key, built: c.built ? '1' : '0', out: c.inMonth ? '0' : '1', today: c.today ? '1' : '0', on: c.key === S.day ? '1' : '0' },
        title: c.built ? `${dmy(c.key)} · report already built` : dmy(c.key), onclick: () => pick(c.key),
      }, String(c.day), c.built ? h('i.ldr-dot') : null))),
    h('div.ldr-cal-foot', h('span.muted', h('i.ldr-dot'), ' report already built'), h('button.btn.sm', { type: 'button', onclick: () => pick(t) }, 'Today')));
}

async function generate(report, period) {
  const res = await ldrGenerate(report, period);
  if (!res.ok) { toast(`Not built: ${res.message || res.kind || 'refused'}`, 'err', 7000); return; }
  toast(`Built and kept: ${res.report ? res.report.label : period}`, 'ok', 4000);
  forget('datewise'); forget('weekly'); forget('all');
  S.repaint();
}

function datewise() {
  const day = S.day || (S.day = addDays(today(), -1));
  const sc = scope();
  ask('datewise', `${day}|${sc.join(',')}`, () => ldrDay(day, sc));
  const res = S.res.datewise;
  const r = res && res.ok && res.day === day ? res : null;
  const builtSet = new Set((res && res.builtPeriods) || []);
  const controls = h('div.ldr-controls',
    h('span.ldr-ctl-label', 'Day'),
    h('div.ldr-daypick',
      h('button.btn.sm', { type: 'button', dataset: { ldr: 'day' }, 'aria-expanded': String(S.calOpen), onclick: () => { S.calOpen = !S.calOpen; S.calMonth = null; S.repaint(); } }, `▦ ${dmy(day)} ▾`),
      S.calOpen ? calendar(builtSet) : null),
    pill(r && r.built, r && r.until),
    mayGenerate(state.caller) ? h('button.btn.sm', { type: 'button', dataset: { ldr: 'generate' }, title: r && r.until ? `Build this day’s report ${soFarText(r.until)} and keep it (All reports); not mailed` : 'Build this day’s report and keep it (All reports); not mailed', onclick: (e) => { e.currentTarget.disabled = true; generate('datewise', day); } }, '+ Generate new report') : null,
    h('button.btn.sm', { type: 'button', dataset: { ldr: 'xlsx' }, disabled: !r, onclick: () => exportDialog({
      title: `Date-wise · ${dmy(day)}`, perCluster: r.perCluster, scopeText: sc.length ? 'the cluster chosen' : `all ${r.tiles.clusters} clusters`,
      msg: { report: 'datewise', period: day, scope: sc } }) }, '⤓ .xlsx'));
  if (!r) return [controls, failNote(res), res ? null : h('p.muted', 'Loading…')];
  const t = r.tiles;
  const none = noneMeasured(t);
  const tiles = h('div.ldr-tiles',
    tile(`Devices late on ${dmy(day)}${r.until ? ` · ${soFarText(r.until)}` : ''}`, none ? null : t.devicesLate,
      none ? `nothing measured · not known, never 0 · ${clustersText(t)}` : `of ${t.devicesMeasured.toLocaleString()} measured that day · ${clustersText(t)}`),
    tile('Delay', none ? null : t.delay, none ? 'not measured' : 'from the delay level to critical · average of the day’s late readings', '.ldr-tile-delay'),
    tile('Critical', none ? null : t.critical, none ? 'not measured' : t.criticalOtherTz ? `incl. ${t.criticalOtherTz} in another time zone (raw minutes)` : 'over the critical level', '.ldr-tile-crit'));
  const capped = shownNote(r.rows.length, r.rowsTotal, 'rows');
  const table = findCard('day', { ldr: 'rows' }, [h('h3', `Late devices · ${dmy(day)}`), h('span.muted', 'one row per device and log type · longest delay first')],
    { id: 'ldr-find-day', value: S.find, set: (v) => { S.find = v; S.page = 0; } }, () => {
      const rows = findRows(r.rows, S.find);
      const slice = pageSlice(rows, S.page, PER_PAGE);
      return [rows.length ? lateTable(slice.rows) : h('p.muted.ldr-empty', r.rows.length ? 'No row has that text.' : none ? 'Nothing was measured that day.' : 'No device was late that day.'),
        slice.pages > 1 ? pagerBar(slice, (p) => { S.page = p; S.repaint(); }, { label: 'rows', dense: true }) : null, capped];
    });
  return [controls, h('div', { dataset: { ldr: 'index-error' } }, r.indexError ? failNote({ ok: false, message: r.indexError }) : null), tiles, table,
    partlyCard(r.partly, `on ${dmy(day)}`), notMeasuredCard(r.notMeasured, `on ${dmy(day)}`), footnote(r.linesBeforeFields, r.levelsText)];
}

/* ------------------------------------ the graphs ------------------------------------ */

/**
 * A line graph: `series` [{name, colour, dashed, width, values}], `labels` the x labels, `hover(i)`
 * a point's text. Bold lines (stroke 4, round joins; a series may be drawn wider, `width`, so a
 * line under another with the same values still shows); a gap where a value is unknown; a value
 * with no known neighbour is a visible dot (a one-point run has no line). `o.counts`: whole-number
 * steps on the axis (devices, not 1.3 of one). The axis words are HTML laid over the drawing, so
 * they keep their size at every width (the drawing scales; text in it would shrink to 5 px).
 */
function lineGraph(series, labels, o = {}) {
  const W = 640; const H = o.height || 180; const VH = H + 22;
  const top = Math.max(0, ...series.flatMap((s) => s.values.filter((v) => typeof v === 'number')));
  const max = o.counts ? countMax(top, o.floor || 4) : niceMax(top, o.floor || 1);
  const g = svg('svg', { viewBox: `0 0 ${W} ${VH}`, class: 'ldr-graph', role: 'img', 'aria-label': o.label || 'graph', preserveAspectRatio: 'none' });
  const axis = [];
  const at = (x, y) => ({ left: `${(x / W) * 100}%`, top: `${(y / VH) * 100}%` });
  for (let i = 0; i <= 4; i++) {
    const y = H - (i * H) / 4;
    g.append(svg('line', { x1: 0, x2: W, y1: y, y2: y, class: 'ldr-grid' }));
    const v = max * i / 4;
    axis.push(h('span.ldr-ax.ldr-ax-y', { style: at(2, y) }, `${o.counts ? Math.round(v) : +v.toFixed(1)}${o.unit || ''}`));
  }
  for (const i of tickIndexes(labels.length, o.ticks || 8)) {
    const x = xAt(i, labels.length, W, PAD_X);
    axis.push(h(`span.ldr-ax.ldr-ax-x${i === 0 ? '.start' : i === labels.length - 1 ? '.end' : ''}`, { style: at(x, H + 3) }, labels[i]));
  }
  series.forEach((s) => {
    for (const pts of lineRuns(s.values, W, H, max, PAD_X)) {
      g.append(svg('polyline', { points: pts, fill: 'none', stroke: s.colour, 'stroke-width': s.width || 4, 'stroke-linejoin': 'round', 'stroke-linecap': 'round',
        'stroke-dasharray': s.dashed ? '10 7' : null, 'vector-effect': 'non-scaling-stroke' }));
    }
    const lone = new Set(loneIndexes(s.values));
    s.values.forEach((v, i) => {
      if (typeof v !== 'number') return;
      const x = xAt(i, s.values.length, W, PAD_X);
      const c = svg('circle', { cx: x, cy: H - (Math.max(0, v) / max) * H, r: lone.has(i) ? (s.width || 4) / 2 + 3 : 5, fill: s.colour, class: lone.has(i) ? 'ldr-pt lone' : 'ldr-pt' });
      c.append(svg('title', {}, o.hover ? o.hover(s, i) : `${labels[i]} · ${s.name} · ${v}`));
      g.append(c);
    });
  });
  const legend = h('div.ldr-legend', ...series.map((s) => h('span', h('i', { style: { color: s.colour, borderTopStyle: s.dashed ? 'dashed' : 'solid' } }), s.legend || s.name)));
  const plot = h('div.ldr-plot', g, h('div.ldr-axes', { 'aria-hidden': 'true' }, ...axis));
  fitLabels(plot);
  return h('div.ldr-graph-wrap', plot, legend);
}

/**
 * 2.5 % of the width in from each side: the first and last points (a lone day's dot, 0.3.108, was
 * cut in half by the card's edge) and their labels sit whole inside the card.
 */
const PAD_X = 16;

/**
 * The x labels that fit, at the width the graph has now and again whenever it changes
 * (`labelsThatFit`); the rest are hidden, never laid over each other. Labels are centred on their
 * point; the first starts at its point and the last ends at its own, inside the plot.
 */
function fitLabels(plot) {
  const run = () => {
    if (!plot.isConnected) return;
    const xs = [...plot.querySelectorAll('.ldr-ax-x')];
    for (const x of xs) x.style.visibility = '';
    const box = plot.getBoundingClientRect();
    if (!box.width) return;
    const spans = xs.map((x) => { const b = x.getBoundingClientRect(); return [b.left, b.right]; });
    const keep = labelsThatFit(spans);
    xs.forEach((x, i) => { if (!keep.has(i)) x.style.visibility = 'hidden'; });
  };
  if (typeof ResizeObserver === 'function') new ResizeObserver(run).observe(plot);
  else if (typeof requestAnimationFrame === 'function') requestAnimationFrame(run);
}

function bigButton(open) {
  return h('button.btn.ghost.sm.ldr-big', { type: 'button', title: 'Open the bigger view', 'aria-label': 'Open the bigger view', dataset: { ldr: 'big' }, onclick: open }, '⤢');
}

/** The trend's graph from an answer: one line per cluster. */
function trendGraph(res, o = {}) {
  const s = res.series || {};
  const labels = (s.points || []).map((p) => p.label);
  const lines = (s.clusters || []).map((c, i) => ({
    ...lineStyle(i), name: c.name, values: (c.values || []).map((v) => (v && typeof v.pct === 'number' ? v.pct : null)),
    legend: `${c.name} ${pctText(((res.table || []).find((r) => r.id === c.id) || {}).today)}`, raw: c.values,
  }));
  return lineGraph(lines, labels, { unit: ' %', label: 'delay % per cluster', height: o.height, ticks: o.ticks,
    hover: (line, i) => { const v = line.raw[i]; return `${labels[i]} · ${line.name} · ${pctText(v)}${ofText(v) ? ` · ${ofText(v)}` : ''}`; } });
}

/**
 * ⤢ The bigger view: Find and tick up to 8 clusters, the step, 8/30/90 days, full screen, .xlsx.
 * It asks its own trend, so the page's graph stays as it was.
 */
export function bigView(start = {}) {
  const v = { step: start.step || 'day', days: start.days || 8, series: (start.series || []).slice(0, MAX_LINES), q: '', full: false, res: null };
  const body = h('div.ldr-bigbody');
  let dialog = null;
  const load = async () => {
    v.res = null; draw();
    const res = await ldrTrend({ step: v.step, days: v.days, series: v.series, clusterIds: start.scope });
    v.res = res;
    if (!v.series.length && res.ok) v.series = (res.series.clusters || []).map((c) => c.id);
    draw();
  };
  const draw = () => {
    const res = v.res;
    const table = (res && res.table) || [];
    const shown = findClusters(table, v.q);
    mount(body,
      h('div.ldr-controls',
        h('div.ldr-steps', ...STEPS.map(([id, label]) => h('button.btn.sm', { type: 'button', 'aria-pressed': String(v.step === id), onclick: () => { v.step = id; load(); } }, label))),
        h('div.ldr-steps', ...RANGES.map((d) => h('button.btn.sm', { type: 'button', 'aria-pressed': String(v.days === d), onclick: () => { v.days = d; load(); } }, `${d} d`))),
        h('button.btn.sm', { type: 'button', disabled: !res || !res.ok, onclick: () => saveXlsx({ report: 'trend', step: v.step, days: v.days, series: v.series, scope: start.scope }) }, '⤓ .xlsx'),
        h('button.btn.sm', { type: 'button', title: 'Full screen', 'aria-pressed': String(v.full), onclick: () => { v.full = !v.full; if (dialog) dialog.classList.toggle('ldr-full', v.full); draw(); } }, '⛶')),
      !res ? h('p.muted', 'Loading…') : !res.ok ? failNote(res) : trendGraph(res, { height: v.full ? 360 : 240, ticks: 10 }),
      res && res.pending ? h('p.muted', `${res.pending} days are still being read: open again in a minute for them.`) : null,
      h('input.ldr-find#ldr-find-big', { type: 'search', placeholder: 'Find any cluster and tick it onto the graph', 'aria-label': 'Find a cluster', value: v.q, oninput: (e) => { v.q = e.target.value; draw(); } }),
      h('div.ldr-ticks', ...shown.map((c) => {
        const on = v.series.includes(c.id);
        return h('label.ldr-tick', h('input', { type: 'checkbox', checked: on, disabled: !on && v.series.length >= MAX_LINES, onchange: (e) => {
          v.series = e.target.checked ? [...v.series, c.id].slice(0, MAX_LINES) : v.series.filter((x) => x !== c.id); load();
        } }), h('span', c.name), h('span.muted', pctText(c.today)));
      })),
      h('p.muted', `${v.series.length} of ${table.length} on the graph · up to ${MAX_LINES} at once, so the lines stay readable`));
  };
  const p = modal(`Delay % per ${STEPS.find(([id]) => id === v.step)[1].toLowerCase()}`, 'devices late ÷ devices measured', [body], (ctx) => { dialog = ctx.dialog; return [h('button.btn', { type: 'button', onclick: () => ctx.done(null) }, 'Close')]; },
    { width: '980px', cls: 'ldr-bigview' });
  load();
  return p;
}

/** The weekly graph's bigger view: the same seven days, larger, full screen. */
function bigWeek(r) {
  let dialog = null; let full = false;
  const body = h('div.ldr-bigbody');
  const draw = () => mount(body, h('div.ldr-controls', h('button.btn.sm', { type: 'button', 'aria-pressed': String(full), onclick: () => { full = !full; dialog.classList.toggle('ldr-full', full); draw(); } }, '⛶'),
    h('button.btn.sm', { type: 'button', onclick: () => saveXlsx({ report: 'weekly', period: r.week, scope: scope() }) }, '⤓ .xlsx')), weekGraph(r, full ? 360 : 260));
  const p = modal(`Day by day · ${weekText(r.week)}`, 'devices late per day', [body], (ctx) => { dialog = ctx.dialog; return [h('button.btn', { type: 'button', onclick: () => ctx.done(null) }, 'Close')]; }, { width: '980px', cls: 'ldr-bigview' });
  draw();
  return p;
}

function weekGraph(r, height) {
  const labels = r.days.map((d) => d.label);
  // A day with nothing measured is a gap, never 0 (`noneMeasured`: the core's one definition).
  const known = (d, k) => (noneMeasured(d) ? null : d[k]);
  const week = noneMeasured(r.tiles) ? null : r.tiles;
  // Delay drawn first and wider: on a day Critical has the same count, its line lies on Delay's and both still show.
  return lineGraph([
    { name: 'Delay', colour: DELAY_COLOUR, width: 8, values: r.days.map((d) => known(d, 'delay')), legend: `Delay ${week ? week.delay : 'not measured'}` },
    { name: 'Critical', colour: CRITICAL_COLOUR, values: r.days.map((d) => known(d, 'critical')), legend: `Critical ${week ? week.critical : 'not measured'}` },
  ], labels, { label: 'devices late per day', height, floor: 4, counts: true, hover: (s, i) => `${labels[i]} · ${s.name} ${s.values[i] ?? 'not measured'}${r.days[i].notMeasured.length ? ` · no reading: ${r.days[i].notMeasured.join(', ')}` : ''}` });
}

/* ------------------------------------ Weekly ------------------------------------ */

function weekly() {
  const t = today();
  const latest = weekOf(addDays(t, -7));
  const week = S.week || (S.week = latest);
  const sc = scope();
  ask('weekly', `${week}|${sc.join(',')}`, () => ldrWeek(week, sc));
  const res = S.res.weekly;
  const r = res && res.ok && res.week === week ? res : null;
  const step = (n) => { S.week = addDays(week, 7 * n); S.weekPage = 0; S.devPage = 0; S.repaint(); };
  const controls = h('div.ldr-controls',
    h('span.ldr-ctl-label', 'Week'),
    // ‹ week › kept together: on a phone the week's words wrap between the buttons, and › never
    // wraps alone onto a line of its own (0.3.109).
    h('span.ldr-weeknav',
      h('button.btn.sm', { type: 'button', 'aria-label': 'The week before', disabled: !canPick(addDays(week, -7), t), onclick: () => step(-1) }, '‹'),
      h('b.ldr-week', { dataset: { ldr: 'week' } }, `${weekText(week)} · Thu 00:00 → Thu 00:00 IST`),
      h('button.btn.sm', { type: 'button', 'aria-label': 'The week after', disabled: addDays(week, 7) > t, onclick: () => step(1) }, '›')),
    pill(r && r.built, r && r.until),
    mayGenerate(state.caller) ? h('button.btn.sm', { type: 'button', dataset: { ldr: 'generate' }, onclick: (e) => { e.currentTarget.disabled = true; generate('weekly', week); } }, '+ Generate new report') : null,
    h('button.btn.sm', { type: 'button', dataset: { ldr: 'xlsx' }, disabled: !r, onclick: () => exportDialog({
      title: `Weekly · ${weekText(week)}`, perCluster: r.perCluster, scopeText: sc.length ? 'the cluster chosen' : 'all clusters', msg: { report: 'weekly', period: week, scope: sc } }) }, '⤓ .xlsx'));
  if (!r) return [controls, failNote(res), res ? null : h('p.muted', 'Loading…')];
  const tl = r.tiles;
  const none = noneMeasured(tl);
  const tiles = h('div.ldr-tiles',
    tile(`Devices late in the week${r.until ? ` · ${soFarText(r.until)}` : ''}`, none ? null : tl.devicesLate,
      none ? `nothing measured · not known, never 0 · ${clustersText(tl)}` : `of ${tl.devicesMeasured.toLocaleString()} measured · ${clustersText(tl)}`),
    tile('Delay', none ? null : tl.delay, none ? 'not measured' : 'devices whose highest level in the week was Delay', '.ldr-tile-delay'),
    tile('Critical', none ? null : tl.critical, none ? 'not measured' : tl.criticalOtherTz ? `devices critical at least once · incl. ${tl.criticalOtherTz} in another time zone (raw minutes)` : 'devices critical at least once in the week', '.ldr-tile-crit'));
  const graph = h('section.card.ldr-graph-card', h('div.card-h', h('h3', 'Day by day'), h('span.muted', 'devices late each IST day'), bigButton(() => bigWeek(r))), weekGraph(r, 180));
  const allRows = withDaysNotMeasured(r.byDay, none ? [] : r.days);
  const byDay = findCard('week', { ldr: 'by-day' }, [h('h3', `By day · ${weekText(week)}`), h('span.muted', `${r.rowsTotal.toLocaleString()} rows · one per device, log type and day`)],
    { id: 'ldr-find-week', value: S.weekFind, set: (v) => { S.weekFind = v; S.weekPage = 0; } }, () => {
      const rows = findRows(allRows, S.weekFind);
      const slice = pageSlice(rows, S.weekPage, PER_PAGE);
      return [rows.length ? lateTable(slice.rows) : h('p.muted.ldr-empty', allRows.length ? 'No row has that text.' : none ? 'Nothing was measured that week.' : 'No device was late that week.'),
        slice.pages > 1 ? pagerBar(slice, (p) => { S.weekPage = p; S.repaint(); }, { label: 'rows', dense: true }) : null,
        shownNote(r.byDay.length, r.rowsTotal, 'rows')];
    });
  const ds = pageSlice(r.byDevice, S.devPage, PER_PAGE);
  const byDevice = h('section.card.ldr-rows', { dataset: { ldr: 'by-device' } },
    h('div.card-h', h('h3', 'By device · the week'), h('span.muted', `${r.devicesTotal.toLocaleString()} devices · most days late first`)),
    r.byDevice.length ? h('table.tbl.ldr-table',
      h('thead', h('tr', ...['company', 'branch', 'log_type', 'zone', 'device_ip', 'src_hostname', 'device', 'device_status', 'Days late', 'Average delay_min (week)', 'Highest day delay_min', 'Highest on'].map(th))),
      h('tbody', ...ds.rows.map((d) => h('tr', { dataset: { level: d.level || '' }, title: `Cluster: ${d.clusterName || d.cluster}` },
        ...['company', 'branch', 'logType', 'zone', 'deviceIp', 'srcHostname', 'device', 'deviceStatus'].map((k) => h('td', { dataset: { label: k } }, cellText(d, k))),
        h('td.num', { dataset: { label: 'Days late' } }, `${d.daysLate} of ${r.days.length}`),
        h('td.num', { dataset: { label: 'Average (week)' } }, minutesText(d.weekAvg)),
        minCell(d.highest, d.level, 'Highest day', d.otherTz),
        h('td', { dataset: { label: 'Highest on' } }, d.highestOn))))) : h('p.muted.ldr-empty', 'No device was late that week.'),
    ds.pages > 1 ? pagerBar(ds, (p) => { S.devPage = p; S.repaint(); }, { label: 'devices', dense: true }) : null,
    shownNote(r.byDevice.length, r.devicesTotal, 'devices'));
  return [controls, tiles, graph, byDay, byDevice, partlyCard(r.partly, 'that week'), notMeasuredCard(r.notMeasured, 'that week'), footnote(r.linesBeforeFields, r.levelsText)];
}

/* ------------------------------------ Trend ------------------------------------ */

function trend() {
  const sc = scope();
  ask('trend', `${S.step}|${S.days}|${S.detail || ''}|${sc.join(',')}`, () => ldrTrend({ step: S.step, days: S.days, detail: S.detail, clusterIds: sc }));
  const res = S.res.trend;
  const controls = h('div.ldr-controls',
    h('span.muted.ldr-def', { title: (res && res.levelsText) || '' }, 'delay % = devices late (as classed when measured, by each cluster’s levels then) ÷ devices measured, in that window'),
    h('span.ldr-ctl-label', 'Graph by'),
    h('div.ldr-steps', ...STEPS.map(([id, label]) => h('button.btn.sm', { type: 'button', dataset: { step: id }, 'aria-pressed': String(S.step === id), onclick: () => { S.step = id; S.repaint(); } }, label))),
    h('button.btn.sm', { type: 'button', dataset: { ldr: 'xlsx' }, disabled: !res || !res.ok, onclick: () => saveXlsx({ report: 'trend', step: S.step, days: S.days, scope: sc,
      series: res && res.series ? res.series.clusters.map((c) => c.id) : [] }) }, '⤓ .xlsx'));
  if (!res || !res.ok) return [controls, failNote(res), res ? null : h('p.muted', 'Loading…')];
  const slice = pageSlice(res.table, S.trendPage, 10);
  const open = (id) => { S.detail = S.detail === id ? null : id; S.repaint(); };
  const table = h('section.card.ldr-trend', { dataset: { ldr: 'trend-table' } },
    h('div.card-h', h('h3', 'Delay % by cluster'), h('span.muted', `now, as of ${fmtDate(res.at)} IST · highest on the last day with data first · click a cluster for its details`),
      bigButton(() => bigView({ step: S.step, days: S.days, series: (res.series.clusters || []).map((c) => c.id), scope: sc }))),
    h('table.tbl.ldr-table',
      h('thead', h('tr', ...['Cluster', 'Devices', 'Last 2 h', 'Last 6 h', 'Last 12 h', 'Today', 'This week', '8 days'].map(th))),
      h('tbody', ...slice.rows.map((c) => h('tr.ldr-click', { dataset: { cluster: c.id, on: S.detail === c.id ? '1' : '0' }, tabindex: 0, onclick: () => open(c.id), onkeydown: (e) => { if (e.key === 'Enter') open(c.id); } },
        h('td', { dataset: { label: 'Cluster' } }, c.name, c.coverage === 'partly' ? h('span.ldr-pill.ldr-pill-partly', { dataset: { ldr: 'partly' }, title: `Partly measured today: ${c.runs || 'some tries failed'}` }, ' partly') : null),
        devicesCell(c),
        ...['h2', 'h6', 'h12', 'today', 'week'].map((k, i) => h('td.num', { dataset: { label: ['Last 2 h', 'Last 6 h', 'Last 12 h', 'Today', 'This week'][i] }, title: ofText(c[k]) }, pctText(c[k]))),
        h('td', { dataset: { label: '8 days', trend: c.trend || '' } }, trendText(c.trend)))))),
    slice.pages > 1 ? pagerBar(slice, (p) => { S.trendPage = p; S.repaint(); }, { label: 'clusters', dense: true }) : null);
  const stepWord = STEPS.find(([id]) => id === S.step)[1];
  const graph = h('section.card.ldr-graph-card', { dataset: { ldr: 'trend-graph' } },
    h('div.card-h', h('h3', `Delay % per ${stepWord.toLowerCase()}`), h('span.muted', `${(res.series.clusters || []).length} highest clusters · last ${res.days} days`),
      bigButton(() => bigView({ step: S.step, days: S.days, series: (res.series.clusters || []).map((c) => c.id), scope: sc }))),
    res.series.clusters.length ? trendGraph(res) : h('p.muted', 'No cluster was measured in this window.'),
    h('p.muted', 'Hover a point for its figure: devices late of devices measured. A gap is a window with nothing measured — no data, never 0 %.'),
    res.pending ? h('p.muted', `${res.pending} days are still being read: open again in a minute for them.`) : null);
  return [controls, table, graph, detail(res)];
}

/**
 * A figure of today for a trend row (`row`, its `coverage`): the number, or — when it is null —
 * "not measured" (the cluster had no reading today) or "pending" (not read yet), never 0. The
 * Devices cell and the details' "devices late today" both say it this way.
 */
function todayFigure(n, row) {
  const known = n !== null && n !== undefined;
  const dark = !known && !!row && row.coverage === 'not_measured';
  return { known, text: known ? String(n) : dark ? 'not measured' : 'pending',
    title: known ? '' : dark ? 'no reading today: not known, never 0' : 'not read yet: open again shortly' };
}

/** Today's devices of a trend row (`todayFigure`). */
function devicesCell(c) {
  const f = todayFigure(c.devices, c);
  return h('td.num', { dataset: { label: 'Devices' }, title: f.title }, f.text);
}

function detail(res) {
  const d = res.detail;
  if (!d) return null;
  const row = d.row || {};
  const w = (label, c, sub) => tile(label, pctText(c), [ofText(c), sub].filter(Boolean).join(' · '));
  const labels = Array.from({ length: 8 }, (_, i) => dmy(addDays(istDay(res.at), i - 7)).slice(0, 5));
  const top = d.topToday || [];
  const devs = todayFigure(row.devices, row);
  const late = todayFigure(d.lateToday, row);
  return h('section.card.ldr-detail', { dataset: { ldr: 'detail' } },
    h('div.card-h', h('h3', `${d.name} · details`), h('span.muted', { dataset: { ldr: 'late-today' }, title: typeof d.lateRowsToday === 'number' ? `${d.lateRowsToday} late rows (one per device and log type)` : late.title || null },
      late.known ? `${devs.text} devices · ${late.text} devices late today (${pctText(row.today)})` : `devices today ${devs.text} · devices late today ${late.text}`),
      h('button.btn.ghost.sm', { type: 'button', 'aria-label': 'Close the details', onclick: () => { S.detail = null; S.repaint(); } }, '✕')),
    h('div.ldr-tiles', w('Last 2 h', row.h2), w('Last 6 h', row.h6), w('Last 12 h', row.h12), w('Today', row.today, `yesterday ${pctText(row.yesterday)}`), w('This week', row.week, `last week ${pctText(row.lastWeek)}`)),
    h('div.card-h', h('h4', 'Delay % per day'), bigButton(() => bigView({ step: 'day', days: 8, series: [d.id], scope: scope() }))),
    lineGraph([{ ...lineStyle(0), name: d.name, values: row.days || [] }], labels, { unit: ' %', height: 140 }),
    h('h4', 'Top devices by delay · today'),
    top.length ? h('table.tbl.ldr-table',
      h('thead', h('tr', ...['src_hostname', 'log_type', 'zone', 'Average delay_min', 'Readings late', 'Late % of the day'].map(th))),
      h('tbody', ...top.slice(0, 10).map((r) => h('tr', { dataset: { level: r.level } },
        h('td', { dataset: { label: 'src_hostname' } }, r.srcHostname), h('td', { dataset: { label: 'log_type' } }, cellText(r, 'logType')),
        h('td', { dataset: { label: 'zone' } }, cellText(r, 'zone')), minCell(r.delayMin, r.level, 'Average', r.otherTz),
        h('td.num', { dataset: { label: 'Readings late' } }, `${r.readingsLate} of ${r.readings}`),
        h('td.num', { dataset: { label: 'Late %' } }, r.readings ? `${Math.round((100 * r.readingsLate) / r.readings)} %` : '—')))))
      : late.known ? h('p.muted', 'No device of this cluster is late today.')
      : h('p.muted', { dataset: { ldr: 'top-unknown' } }, late.text === 'pending' ? 'Today is still being read: open again shortly.' : 'Nothing measured today: no device can be said late or on time.'),
    h('p', h('a', { href: ldHash('reports', null, null, { seg: 'datewise' }), onclick: () => { S.day = istDay(res.at); bus.emit('select-cluster', d.id); } }, 'Date-wise report for this cluster ›')));
}

/* ------------------------------------ All reports ------------------------------------ */

function all() {
  ask('all', 'list', () => Promise.all([ldrList(), reportJobs().catch(() => null)]).then(([list, jobs]) => ({ ...list, jobs })));
  const res = S.res.all;
  if (!res) return [h('p.muted', 'Loading…')];
  if (!res.ok && res.kind === 'index_unreadable') {
    return [failNote(res), mayReindex(state.caller) ? h('button.btn.sm', { type: 'button', dataset: { ldr: 'reindex' }, onclick: async (e) => {
      e.currentTarget.disabled = true;
      const r = await ldrReindex();
      if (!r.ok) { toast(`Not rebuilt: ${r.message || r.kind || 'refused'}`, 'err', 7000); return; }
      toast(`The list was rebuilt from ${r.found} kept files; the unreadable one was set aside.`, 'ok', 6000);
      forget('all'); S.repaint();
    } }, 'Rebuild the list from the kept files') : h('p.muted', 'An admin can rebuild the list from the kept files.')];
  }
  if (!res.ok) return [failNote(res)];
  const sch = res.schedules || {};
  const failing = (s) => (s && s.failing ? ` · the build of ${dmy(s.failing.period)} failed (try ${s.failing.attempts}): ${s.failing.error} — tried again ${fmtDate(s.failing.nextAt)} IST` : '');
  const state = (s) => (!s.hosted ? 'off: scheduled reports run only on the hosted server' : s.paused ? 'Paused (Jobs)' : 'On');
  const schedules = h('section.card.ldr-sched', { dataset: { ldr: 'schedules' } },
    h('div.card-h', h('h3', 'Schedules')),
    h('table.tbl.ldr-table',
      h('thead', h('tr', ...['Report', 'Covers', 'Built', 'Sent', 'State'].map(th))),
      h('tbody',
        h('tr', h('td', { dataset: { label: 'Report' } }, 'Weekly late devices'), h('td', { dataset: { label: 'Covers' } }, 'Thu 00:00 → Thu 00:00 IST'),
          h('td', { dataset: { label: 'Built' } }, `every Friday 01:00 IST, once the week is final${sch.weekly && sch.weekly.nextAt ? ` · next ${fmtDate(sch.weekly.nextAt)}` : ''}${failing(sch.weekly)}`),
          h('td', { dataset: { label: 'Sent' } }, (sch.weekly || {}).mail || '—'), h('td', { dataset: { label: 'State' } }, state(sch.weekly || {}))),
        h('tr', h('td', { dataset: { label: 'Report' } }, 'Date-wise late devices'), h('td', { dataset: { label: 'Covers' } }, 'one IST day, 00:00 – 24:00'),
          h('td', { dataset: { label: 'Built' } }, `every day 01:00 IST, for the day before once it is final; any day by hand${sch.datewise && sch.datewise.nextAt ? ` · next ${fmtDate(sch.datewise.nextAt)}` : ''}${failing(sch.datewise)}`),
          h('td', { dataset: { label: 'Sent' } }, (sch.datewise || {}).mail || '—'), h('td', { dataset: { label: 'State' } }, state(sch.datewise || {}))),
        h('tr', h('td', { dataset: { label: 'Report' } }, 'Log delay report'), h('td', { dataset: { label: 'Covers' } }, 'its mailed schedule’s period'),
          h('td', { dataset: { label: 'Built' } }, 'its mailed schedule'), h('td', { dataset: { label: 'Sent' } }, 'the log delay report’s recipients'),
          h('td', { dataset: { label: 'State' } }, canOpenPage('reports') ? h('a', { href: '#', onclick: (e) => { e.preventDefault(); navigateTo('reports'); } }, 'Reports › Exports ›') : 'Reports › Exports')))));
  const kept = (res.reports || []).map((k) => ({ kind: k.kind, label: k.kind === 'weekly' ? 'Weekly late devices' : 'Date-wise late devices',
    covers: `${k.kind === 'weekly' ? weekText(k.period) : dmy(k.period)}${k.partial ? ` · ${soFarText(k.untilText || '?')}` : ''}${k.late ? ' · built late' : ''}`,
    at: k.builtAt, by: k.scheduled ? 'schedule' : k.by, rows: k.rows, none: k.nothingMeasured === true, kept: k.fileKept && k.mayDownload, gone: !k.fileKept, id: k.id, mail: k.mail, src: 'ldr',
    notListed: Array.isArray(k.notListed) ? k.notListed : [] }));
  const jobs = ((res.jobs && res.jobs.jobs) || []).filter((j) => j.report === 'log_delay' && j.status === 'done')
    .map((j) => ({ kind: 'log_delay', label: 'Log delay report', covers: (j.period && j.period.label) || '', at: j.endedAt || j.createdAt, by: j.by === '(schedule)' ? 'schedule' : j.by,
      rows: null, kept: !!j.file && j.fileKept !== false, gone: !j.file || j.fileKept === false, id: j.id, src: 'job' }));
  const listAll = [...kept, ...jobs].filter((x) => S.show === 'all' || x.kind === S.show).sort((a, b) => (b.at || 0) - (a.at || 0));
  const save = async (x, btn) => {
    btn.disabled = true;
    const r = x.src === 'job' ? await saveReportFile(x.id) : await ldrFile(x.id);
    btn.disabled = false;
    if (!r || !r.ok) { toast(`Could not download: ${(r && (r.message || r.kind)) || 'refused'}`, 'err', 6000); return; }
    if (x.src !== 'job') downloadBytes(r.name, base64ToBytes(r.base64), r.mime);
  };
  const built = h('section.card.ldr-kept', { dataset: { ldr: 'kept' } },
    h('div.card-h', h('h3', 'Built reports'), h('span.muted', `newest first · date-wise and weekly files kept ${res.keepDays} days, like the measurements they are built from`),
      h('label.muted', 'Show ', (() => { const s = h('select', { 'aria-label': 'Show', onchange: (e) => { S.show = e.target.value; S.repaint(); } },
        h('option', { value: 'all' }, 'All kinds'), h('option', { value: 'datewise' }, 'Date-wise'), h('option', { value: 'weekly' }, 'Weekly'), h('option', { value: 'log_delay' }, 'Log delay report')); s.value = S.show; return s; })())),
    listAll.length ? h('table.tbl.ldr-table',
      h('thead', h('tr', ...['Report', 'Covers', 'Built', 'By', 'Late rows', 'Files'].map(th))),
      h('tbody', ...listAll.map((x) => h('tr', { dataset: { kept: x.kept ? '1' : '0' } },
        h('td', { dataset: { label: 'Report' } }, x.label), h('td', { dataset: { label: 'Covers' } }, x.covers,
          // 0.3.109: built over a cluster not in the cluster list now (gone from the config, or a Zabbix
          // list that could not be read): its rows count it, the Date-wise page of that day cannot show it.
          x.notListed && x.notListed.length ? h('div.muted.ldr-notlisted', { dataset: { ldr: 'not-listed' },
            title: 'The report was built when this cluster was in the list. Its late rows count it; the Date-wise and Weekly pages cannot show a cluster that is not in the list, so they can read differently for the same days.' },
          `also covers ${notListedText(x.notListed)}`) : null),
        h('td', { dataset: { label: 'Built' } }, x.at ? fmtDate(x.at) : '—'), h('td', { dataset: { label: 'By' } }, x.by || ''),
        // A period with nothing measured has no late rows to count: "not measured", never 0.
        x.none ? h('td.num.muted', { dataset: { label: 'Late rows', ldr: 'not-measured' }, title: 'Nothing was measured in this period: how many were late is not known, never 0' }, 'not measured')
          : h('td.num', { dataset: { label: 'Late rows' } }, x.rows === null || x.rows === undefined ? '—' : String(x.rows)),
        h('td', { dataset: { label: 'Files' } },
          x.kept ? h('button.btn.sm', { type: 'button', dataset: { ldr: 'file' }, onclick: (e) => save(x, e.currentTarget) }, '.xlsx')
            : h('span.muted', { dataset: { ldr: 'gone' } }, x.gone ? 'file no longer kept' : 'covers clusters you do not see'),
          x.mail ? h('span.muted', { dataset: { mail: x.mail.status || '' }, title: x.mail.error || '' }, ` · ${mailText(x.mail)}`) : null))))) : h('p.muted', 'Nothing built yet.'));
  return [schedules, built];
}

/* ------------------------------------ the tab ------------------------------------ */

/** The Reports tab's node for a route (`route.seg`); `ctx.repaint` redraws the page. */
export function reportsNode(route, ctx) {
  S.repaint = ctx.repaint;
  const seg = route.seg || 'datewise';
  const parts = seg === 'weekly' ? weekly() : seg === 'trend' ? trend() : seg === 'all' ? all() : datewise();
  const wrap = P.get('wrap', '', () => h('div.rp-section.ld.ldr', { dataset: { ld: 'reports' } }));
  wrap.dataset.seg = seg;
  mount(wrap, segNav(seg), ...parts.filter(Boolean));
  return wrap;
}
