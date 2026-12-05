/**
 * Log Delay › Reports (0.3.106, docs/LOGDELAY.md "Reports"): the messages and the pure parts of
 * the tab — IST days, the calendar, the export message, the graph's geometry. No DOM here
 * (tools/unit checks it). The figures are the core's (crates/elasticpro-core/src/logdelay/late.rs):
 * nothing here works out a delay or a percentage of its own.
 *
 *   LOGDELAY_REPORT_DAY   {day?, clusterIds?}   one IST day: tiles, rows (late only), notMeasured, built
 *   LOGDELAY_REPORT_WEEK  {week?, clusterIds?}  Thu 00:00 → Thu 00:00 IST: days, byDay, byDevice
 *   LOGDELAY_TREND        {step, days, series?, detail?, clusterIds?}  delay % per cluster
 *   LOGDELAY_REPORT_XLSX  {report, day|week, clusterIds?, step, days}  one .xlsx, base64
 *   LOGDELAY_REPORT_LIST  {}                    schedules and the kept files (fileKept)
 *   LOGDELAY_REPORT_FILE  {id}                  a kept file, base64
 *   LOGDELAY_REPORT_GENERATE {report, day|week} build and keep (operator; never mailed)
 *   LOGDELAY_REPORT_REINDEX {force?}          rebuild the list from the kept files (admin; only when unreadable)
 */

import { bridge } from './transport.js';

/** IST is UTC+05:30, with no summer time: the reports' days are IST days whatever the browser's zone. */
export const IST_OFFSET_MS = 330 * 60_000;
/** Days back a report may be asked for: the store keeps 90. */
export const PICK_DAYS = 90;
/** Up to this many clusters on one graph, so the lines stay readable. */
export const MAX_LINES = 8;
/** The owner's colours (2026-12-04): Delay and Critical, then the other lines. */
export const DELAY_COLOUR = '#3fae5a';
export const CRITICAL_COLOUR = '#2f7fd6';
export const LINE_COLOURS = Object.freeze(['#1f7a3a', '#8fd19a', '#2f7fd6', '#858480']);
/** Lines 5 to 8 take the same four colours, dashed. */
export const lineStyle = (i) => ({ colour: LINE_COLOURS[i % LINE_COLOURS.length], dashed: i >= LINE_COLOURS.length });
/** The trend's steps and ranges, as the core names them. */
export const STEPS = Object.freeze([['2h', '2 h'], ['6h', '6 h'], ['12h', '12 h'], ['day', 'Day'], ['week', 'Week']]);
export const RANGES = Object.freeze([8, 30, 90]);

/* ----------------------------------- days ----------------------------------- */

const pad = (n) => String(n).padStart(2, '0');
/** `YYYY-MM-DD` of the IST day `ms` falls in. */
export const istDay = (ms) => new Date(ms + IST_OFFSET_MS).toISOString().slice(0, 10);
/** `YYYY-MM-DD` → `DD-MM-YYYY` (the owner's date format); anything else as it came. */
export function dmy(key) {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(String(key || ''));
  return m ? `${m[3]}-${m[2]}-${m[1]}` : String(key || '');
}
/** A day key `n` days on (or back). */
export function addDays(key, n) {
  const t = Date.parse(`${key}T00:00:00Z`);
  return Number.isFinite(t) ? new Date(t + n * 86_400_000).toISOString().slice(0, 10) : key;
}
const weekday = (key) => new Date(`${key}T00:00:00Z`).getUTCDay(); // 0 Sun … 4 Thu
/** The Thursday a day's week starts on (Thu 00:00 → Thu 00:00 IST). */
export const weekOf = (key) => addDays(key, -((weekday(key) + 7 - 4) % 7));
/** `26 Nov – 2 Dec`: the week's seven days. */
export function weekText(thu) {
  const end = addDays(thu, 6);
  const f = (k) => `${Number(k.slice(8, 10))} ${MONTHS[Number(k.slice(5, 7)) - 1]}`;
  return `${f(thu)} – ${f(end)}`;
}
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const MONTHS_LONG = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];
/** `December 2026` for a `YYYY-MM` month. */
export const monthTitle = (ym) => `${MONTHS_LONG[Number(ym.slice(5, 7)) - 1]} ${ym.slice(0, 4)}`;
/** The month after (`+1`) or before (`-1`) a `YYYY-MM` one. */
export function monthStep(ym, n) {
  const y = Number(ym.slice(0, 4)); const m = Number(ym.slice(5, 7)) - 1 + n;
  const d = new Date(Date.UTC(y, m, 1));
  return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}`;
}
/** Whether a day may be picked: one of the last 90 up to today (IST). */
export const canPick = (key, today) => key <= today && key >= addDays(today, -(PICK_DAYS - 1));

/**
 * A month's calendar, Monday first: weeks of seven cells `{key, day, inMonth, pick, built, today}`.
 * `built` is the set of days whose report is kept (the dot).
 */
export function calendarGrid(ym, today, built = new Set()) {
  const first = `${ym}-01`;
  const lead = (weekday(first) + 6) % 7; // Monday = 0
  let key = addDays(first, -lead);
  const weeks = [];
  do {
    const week = [];
    for (let i = 0; i < 7; i++) {
      week.push({ key, day: Number(key.slice(8, 10)), inMonth: key.slice(0, 7) === ym, pick: canPick(key, today), built: built.has(key), today: key === today });
      key = addDays(key, 1);
    }
    weeks.push(week);
  } while (key.slice(0, 7) === ym);
  return weeks;
}

/* ----------------------------------- figures ----------------------------------- */

/**
 * A count's percentage as the core gave it: "no data" when nothing was measured — never 0 %;
 * "still being read" when the count itself is not there yet (null: the core's read budget ran
 * out, the answer says how many days are pending) — not the same as no data.
 */
export function pctText(c) {
  if (c === null || c === undefined) return 'still being read';
  return typeof c.pct === 'number' ? `${c.pct.toFixed(1)} %` : 'no data';
}
/** `34 of 412`, or '' when nothing was measured. */
export const ofText = (c) => (c && c.measured ? `${c.late} of ${c.measured}` : '');
/** The raw minutes, three places, as the owner's sheet has them (330.059). */
export const minutesText = (n) => (typeof n === 'number' && Number.isFinite(n) ? n.toFixed(3) : '—');
/** `▲ rising`, `▼ falling`, `● steady`, or — with too few known days. */
export const trendText = (w) => ({ rising: '▲ rising', falling: '▼ falling', steady: '● steady' }[w] || '—');

/** The owner's eleven columns (report/late_xlsx.rs COLUMNS), with the row field each reads. */
export const COLUMNS = Object.freeze([
  ['Date (IST)', 'date'], ['company', 'company'], ['branch', 'branch'], ['log_type', 'logType'], ['zone', 'zone'],
  ['device_ip', 'deviceIp'], ['src_hostname', 'srcHostname'], ['device', 'device'], ['device_status', 'deviceStatus'],
  ['delay_min', 'delayMin'], ['event_created (IST)', 'eventCreated'],
]);
/** A cell's text: "—" for a field not in the logs. */
export function cellText(row, key) {
  const v = row ? row[key] : null;
  if (key === 'delayMin') return minutesText(v);
  return v === null || v === undefined || v === '' ? '—' : String(v);
}
/** Rows whose text holds every word of `q` (any column, the cluster too). */
export function findRows(rows, q) {
  const words = String(q || '').toLowerCase().split(/\s+/).filter(Boolean);
  if (!words.length) return rows || [];
  return (rows || []).filter((r) => {
    const hay = [r.clusterName, r.cluster, r.notMeasuredDay ? 'not measured' : '', ...COLUMNS.map(([, k]) => cellText(r, k))].join(' ').toLowerCase();
    return words.every((w) => hay.includes(w));
  });
}
/**
 * A week's By day rows with a line of its own for each day nothing was measured, in its place
 * among the days (0.3.108): such a day has no late row, and no row read as "none late".
 * `days` is the week's WeekDay list (`day`, `date`, `nothingMeasured`, `notMeasured`).
 */
export function withDaysNotMeasured(rows, days) {
  const out = [];
  const marks = (days || []).filter((d) => d && d.nothingMeasured)
    .map((d) => ({ notMeasuredDay: true, day: d.day, date: d.date, clusters: d.notMeasured || [] }));
  let m = 0;
  for (const r of rows || []) {
    while (m < marks.length && marks[m].day < r.day) out.push(marks[m++]);
    out.push(r);
  }
  while (m < marks.length) out.push(marks[m++]);
  return out;
}
/** Clusters whose name or id holds `q`. */
export const findClusters = (list, q) => {
  const s = String(q || '').trim().toLowerCase();
  return s ? (list || []).filter((c) => `${c.name || ''} ${c.id || c.cluster || ''}`.toLowerCase().includes(s)) : (list || []);
};

/* ----------------------------------- the graph ----------------------------------- */

/** A round top for an axis: 1, 2, 2.5, 5 × 10ⁿ at or above `max` (at least `floor`). */
export function niceMax(max, floor = 1) {
  const m = Math.max(Number(max) || 0, floor);
  const p = 10 ** Math.floor(Math.log10(m));
  for (const f of [1, 2, 2.5, 5, 10]) if (f * p >= m) return f * p;
  return 10 * p;
}

/**
 * The top of a graph of counts (devices late): a whole number that splits into four whole steps,
 * so the axis never reads 1.3 or 2.5 devices. At least `floor` (a multiple of 4).
 */
export function countMax(max, floor = 4) {
  return Math.max(floor, Math.ceil(Math.max(0, Number(max) || 0) / 4) * 4);
}

/**
 * The points of a line with no known neighbour on either side: drawn as a visible dot, since a
 * one-point run has no line to show it (a lone day with data would otherwise be invisible).
 */
export function loneIndexes(values) {
  const known = (i) => i >= 0 && i < values.length && typeof values[i] === 'number' && Number.isFinite(values[i]);
  return values.map((_, i) => i).filter((i) => known(i) && !known(i - 1) && !known(i + 1));
}

/**
 * Where point `i` of `n` sits across a graph `w` wide, `pad` in from each edge (0.3.108): a dot on
 * the first or last point is drawn whole, not cut in half by the card's edge. One definition for
 * the lines, the dots and the x labels.
 */
export function xAt(i, n, w, pad = 0) {
  return n <= 1 ? w / 2 : pad + (i * (w - 2 * pad)) / (n - 1);
}

/**
 * A line's points in a `w`×`h` box (`pad` in from each side, `xAt`): one `x,y` list per run of
 * known values, so a gap ("no data", still being read) breaks the line rather than drawing it at zero.
 */
export function lineRuns(values, w, h, top, pad = 0) {
  const n = values.length;
  const x = (i) => xAt(i, n, w, pad);
  const y = (v) => h - (Math.max(0, v) / (top || 1)) * h;
  const runs = [];
  let cur = [];
  values.forEach((v, i) => {
    if (typeof v === 'number' && Number.isFinite(v)) cur.push(`${x(i).toFixed(1)},${y(v).toFixed(1)}`);
    else if (cur.length) { runs.push(cur.join(' ')); cur = []; }
  });
  if (cur.length) runs.push(cur.join(' '));
  return runs;
}

/**
 * Which x labels to show so none runs into the next (0.3.108: 11 px labels collided on a phone —
 * "Thu 26 Nov"/"Fri 27 Nov"). `spans` are the labels' [left, right] as laid out, left to right;
 * kept from the left with at least `gap` between, and the last always kept (the one before it
 * gives way). A set of the indexes kept.
 */
export function labelsThatFit(spans, gap = 6) {
  const keep = [];
  spans.forEach(([l, r], i) => {
    const prev = keep.length ? spans[keep[keep.length - 1]] : null;
    if (!prev || l >= prev[1] + gap) keep.push(i);
  });
  const last = spans.length - 1;
  if (last >= 0 && keep[keep.length - 1] !== last) {
    while (keep.length && spans[last][0] < spans[keep[keep.length - 1]][1] + gap) keep.pop();
    keep.push(last);
  }
  return new Set(keep);
}

/** A graph's x labels: about `most` of them, evenly spaced, the last always shown. */
export function tickIndexes(n, most = 8) {
  if (n <= most) return Array.from({ length: n }, (_, i) => i);
  const step = Math.ceil(n / most);
  const out = [];
  for (let i = 0; i < n; i += step) out.push(i);
  if (out[out.length - 1] !== n - 1) out[out.length - 1] = n - 1;
  return out;
}

/* ----------------------------------- messages ----------------------------------- */

async function send(msg) {
  let res;
  try { res = await bridge(msg); } catch (e) { return { ok: false, message: e.message || String(e) }; }
  if (!res) return { ok: false, kind: 'worker_error', message: 'the core did not answer' };
  if (res.ok === false && (res.kind === 'bad_message' || /unknown message type/i.test(String(res.message || '')))) {
    return { ...res, unsupported: true, message: 'This server has no log delay reports yet (needs ElasticPro 0.3.106).' };
  }
  return res;
}
const ids = (list) => (Array.isArray(list) && list.length ? { clusterIds: list } : {});

export const ldrDay = (day, clusterIds) => send({ type: 'LOGDELAY_REPORT_DAY', ...(day ? { day } : {}), ...ids(clusterIds) });
export const ldrWeek = (week, clusterIds) => send({ type: 'LOGDELAY_REPORT_WEEK', ...(week ? { week } : {}), ...ids(clusterIds) });
export const ldrTrend = (o = {}) => send({ type: 'LOGDELAY_TREND', step: o.step || 'day', days: o.days || 8, ...(o.series && o.series.length ? { series: o.series } : {}),
  ...(o.detail ? { detail: o.detail } : {}), ...ids(o.clusterIds) });
export const ldrList = () => send({ type: 'LOGDELAY_REPORT_LIST' });
export const ldrReindex = () => send({ type: 'LOGDELAY_REPORT_REINDEX' });
export const ldrFile = (id) => send({ type: 'LOGDELAY_REPORT_FILE', id });
export const ldrGenerate = (report, period) => send({ type: 'LOGDELAY_REPORT_GENERATE', report, ...(report === 'weekly' ? { week: period } : { day: period }) });

/**
 * The export's message: the whole report (every cluster the person sees, or the one the top bar
 * chose) or the clusters ticked. `o`: {report, period, chosen, scope, step, days, series}.
 */
export function exportMessage(o) {
  const msg = { type: 'LOGDELAY_REPORT_XLSX', report: o.report };
  if (o.report === 'weekly') msg.week = o.period;
  else if (o.report === 'datewise') msg.day = o.period;
  else { msg.step = o.step || 'day'; msg.days = o.days || 8; if (o.series && o.series.length) msg.series = o.series; }
  const list = o.chosen && o.chosen.length ? o.chosen : o.scope;
  if (Array.isArray(list) && list.length) msg.clusterIds = list;
  return msg;
}
export const ldrXlsx = (o) => send(exportMessage(o));

/* ----------------------------------- who may, and words ----------------------------------- */

/**
 * "+ Generate new report" is an operator's or admin's who sees every cluster (the core refuses
 * the rest: auth.rs, late_job.rs); a play-only screen never. `null`: no accounts (portable).
 */
export function mayGenerate(caller) {
  if (caller == null) return true;
  if (caller.playOnly || caller.scope === 'play_only' || caller.scoped) return false;
  return caller.role === 'operator' || caller.role === 'admin';
}

/** Rebuilding the reports list from its files: an admin's who sees every cluster. */
export function mayReindex(caller) {
  if (caller == null) return true;
  return caller.role === 'admin' && !caller.scoped && !caller.playOnly;
}

/** `14:05` IST of an epoch ms. */
export const istTime = (ms) => new Date(ms + IST_OFFSET_MS).toISOString().slice(11, 16);

/** A kept report's mail, in words (late_job.rs `MailState`). */
/**
 * The clusters a built report covers that are not in the cluster list now (LOGDELAY_REPORT_LIST
 * `notListed`, 0.3.109), in words: "1 cluster not in the cluster list now: zbx-a".
 */
export function notListedText(ids) {
  const n = (ids || []).length;
  return n ? `${n} cluster${n === 1 ? '' : 's'} not in the cluster list now: ${ids.join(', ')}` : '';
}

export function mailText(m) {
  if (!m) return '';
  switch (m.status) {
    case 'sent': return `mailed to ${m.to}`;
    case 'off': return `not mailed: ${m.error || 'its mailed schedule is off'}`;
    // A try given back (late_job.rs: the send-once marker could not be written): why, and when again.
    // `notTried`: tries in a row given back so (0.3.109) — each waits longer, up to two hours.
    case 'pending': if (m.error) return `mail not tried${m.notTried > 1 ? ` (${m.notTried} times in a row)` : ''}: ${m.error}${m.nextAt ? ` — tried again at ${istTime(m.nextAt)} IST` : ''}`; return 'mail pending';
    case 'sending': return 'mail pending';
    case 'failed': return m.nextAt ? `mail failed (try ${m.attempts}): ${m.error || ''} — tried again at ${istTime(m.nextAt)} IST` : `mail failed: ${m.error || ''}`;
    default: return '';
  }
}

/**
 * Nothing was measured (no cluster had a reading, or none of its devices did): how many devices
 * were late, Delay and Critical are not known — never 0. The core's one definition
 * (`late::nothing_measured`, carried as `nothingMeasured` on the tiles and on each week day);
 * an answer without it is not taken as measured.
 */
export const noneMeasured = (t) => !t || t.nothingMeasured !== false;

/** "3 of 5 clusters measured, 1 partly" (late.rs `coverage`: one definition everywhere). */
export function clustersText(t) {
  if (!t) return '';
  return `${t.clustersMeasured} of ${t.clusters} clusters measured${t.clustersPartly ? `, ${t.clustersPartly} partly` : ''}`;
}

/** The title words of a day or week not over: every figure is so far. */
export const soFarText = (until) => `so far, until ${until} IST — not final`;

