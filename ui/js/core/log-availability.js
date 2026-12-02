/**
 * Log availability (0.3.98 map; redesigned 0.3.103, design "Log availability redesign",
 * approved by the owner 2026-11-29): one state per calendar day (UTC) for the indices of one
 * pattern, from the oldest day any live index or snapshot of that pattern names to today.
 *
 *   both      live, and every live index of the day is in a successful snapshot   dark green
 *   live      live, and not every live index of the day is in a successful one   light green
 *   ok        no live index; a successful snapshot holds the day                  blue
 *   none      no live index and no successful snapshot holds the day: Missing     grey
 *   unknown   no live index, and not every snapshot could be read                 hatched — never Missing
 *   pending   today, and nothing holds it yet (the day is not over): not Missing    blank
 *   future    after today, nothing dated there                                    blank
 *
 * Backup is the indices inside SUCCESS snapshots only (state SUCCESS and no failed shard).
 * PARTIAL, FAILED and running snapshots are not counted: a day only they name is Missing, and
 * the day, its period and the Missing days card name them ("named only in PARTIAL snapshots:
 * not counted"). A day is the date in the INDEX NAME (dayOf, the cluster's naming pattern),
 * never the day a snapshot ran; an index with no date in its name goes on no day and is
 * counted apart.
 *
 * One definition per quantity: the per-day state (`stateOf`) is computed once here, and the
 * tiles (`ranges`), the periods (`periods`), the day map (`mapMonths`), the day panel
 * (`dayInfo`), the ▦ dialog and the CSV all read this one result.
 *
 * Pure: data in, answers out.
 */

import { snapStatus, repoListing, reposRead, cutText } from './snapshot-restorable.js';
import { spanDaysIso, STALE_GAP_DAYS } from './volume.js';
import { indexQuery } from './index-match.js';
import { plural } from '../lib/fmt.js';

const utcToday = () => new Date().toISOString().slice(0, 10);
const DAY = 86400000;
export const addDay = (iso, n = 1) => new Date(Date.parse(`${iso}T00:00:00Z`) + n * DAY).toISOString().slice(0, 10);

/**
 * A real calendar day 'YYYY-MM-DD'. An index name can carry anything that looks like a date
 * (2026.13.45, 9999.12.31): only a day that exists is placed, so a bad name can neither
 * break the walk over the days nor stretch it over millennia.
 */
export function realDay(d) {
  if (typeof d !== 'string' || !/^\d{4}-\d{2}-\d{2}$/.test(d)) return false;
  const t = Date.parse(`${d}T00:00:00Z`);
  return Number.isFinite(t) && new Date(t).toISOString().slice(0, 10) === d;
}

/** How far the days reach from today; days beyond are counted apart (`outside`), not placed. */
export const MAP_YEARS_BACK = 10;
export const MAP_DAYS_AHEAD = 366;

/** The pattern the page and the ▦ dialog open on (owner, 2026-11-29). */
export const DEFAULT_PATTERN = 'logstash-*';
/** The pattern that takes every index whose name carries a date. Also its label and the comment key. */
export const ALL_DATED = 'All dated indices';

/** The states in the order the legend, the tiles and the counts list them. */
export const STATES = ['both', 'live', 'ok', 'none', 'unknown'];
export const STATE_LABEL = {
  both: 'Live + backup',
  live: 'Live only',
  ok: 'Only in successful snapshots',
  none: 'Missing',
  unknown: 'Not known',
  pending: 'Today, no index yet',
  future: 'After today',
  pre: 'Before the first day',
};

/** The Day map's range menu (owner): months back from this month. */
export const RANGE_CHOICES = [[6, '6 months'], [12, '12 months'], [24, '2 years'], [48, '4 years'], [60, '5 years']];
export const DEFAULT_RANGE = 6;

/** A test on an index name for a pattern: a glob over the whole name (core/index-match.js), or every name. */
export function patternTest(pattern) {
  if (!pattern || pattern === ALL_DATED) return () => true;
  return indexQuery(pattern).test;
}

const DATE_IN_NAME = /(\d{4})[.-](\d{2})[.-](\d{2})/g;

/**
 * An index's family: its name with the date part taken out and `*` in its place, the rest
 * kept (logstash-app-2026.11.16 → logstash-app-*). `day` is what dayOf read from the name;
 * null when the name carries no date (or not that one).
 */
export function familyOf(name, day) {
  if (typeof name !== 'string' || !realDay(day)) return null;
  let hit = null;
  for (const m of name.matchAll(DATE_IN_NAME)) if (`${m[1]}-${m[2]}-${m[3]}` === day) hit = m;
  if (!hit) return null;
  return `${name.slice(0, hit.index)}*${name.slice(hit.index + hit[0].length)}`;
}

/**
 * Days since the newest live index, up to today: `{newest, days, stale}` — `days` 0 when
 * today has an index, 1 when the newest is yesterday; `stale` when more than STALE_GAP_DAYS.
 * `{newest: null}` when no live index name carries a date up to today; null when the index
 * list is not read. Days dated after today are not the newest: a device with a wrong clock
 * must not hide that the logs stopped.
 */
export function trailingGap(indices, today = utcToday()) {
  if (!Array.isArray(indices)) return null;
  let newest = null;
  for (const r of indices) if (r && realDay(r.day) && r.day <= today && (newest === null || r.day > newest)) newest = r.day;
  if (!newest) return { newest: null, days: null, stale: false };
  const days = spanDaysIso(newest, today) - 1;
  return { newest, days, stale: days > STALE_GAP_DAYS };
}

/** "No live index for 24 days (newest 2026-11-02)", or '' when the newest is today or yesterday. */
export function trailingGapText(g) {
  if (!g || !g.newest || g.days < 1) return '';
  if (g.days === 1) return `No live index for today yet (newest ${g.newest})`;
  return `No live index for ${plural(g.days, 'day')} (newest ${g.newest})`;
}

/** The live rows of one pattern (the ▦ button's amber flag reads the same rows as the dialog). */
export function rowsOfPattern(indices, pattern) {
  if (!Array.isArray(indices)) return null;
  const match = patternTest(pattern);
  return indices.filter((r) => r && match(r.index));
}

/** What a snapshot that does not count as backup is called: its state, or "SUCCESS with failed shards". */
const ncState = (st) => (st === 'SUCCESS' ? 'SUCCESS with failed shards' : st || 'state not known');

/**
 * Why days are not known, each with the setting that fixes it: `[{why, fix}]`.
 * Global to the cluster: a snapshot that could not be read may hold any day.
 */
function unknownReasons(d, ulm) {
  const out = [];
  const repos = Array.isArray(d.repos) ? d.repos : [];
  if (d.switchedOff && d.switchedOff.snapshots) {
    out.push({ why: 'Snapshots are switched off for this cluster, so no snapshot is read.', fix: 'Edit cluster › Collection: switch Snapshots on.' });
    return out;
  }
  if (!reposRead(d)) {
    out.push({ why: 'The repository list has not been read yet.', fix: 'Refresh (↻) reads it; the Snapshots page reads it too.' });
    return out;
  }
  // ULM archives to S3 whatever is registered here: a day in no snapshot is not "no backup".
  if (ulm) {
    out.push({ why: repos.length ? 'Logs are also archived to S3 through ULM, which this page cannot see.' : 'Backups go to S3 through ULM, which this page cannot see.',
      fix: 'The S3 archive is checked in Zabbix (the ULM template), not here.' });
  }
  for (const rp of repos) {
    const l = repoListing(d, rp);
    if (!l.rows) { out.push({ why: `Repository ${rp.name}: snapshots ${l.why}.`, fix: 'Snapshots page: read the repository again (↻).' }); continue; }
    if (l.cut) out.push({ why: `Repository ${rp.name}: only the ${cutText(l)} snapshots were read.`, fix: 'Older snapshots are not read: the listing stops at the newest 500 per repository.' });
  }
  return out;
}

/**
 * Log availability for one cluster and one pattern.
 *
 * @param o {
 *   indices   state.indices rows (`{index, day, docs, size, health}` from parseIndexName); null = not read
 *   data      state.data for the cluster (repos, snapshots, snapshotTotals, switchedOff)
 *   dayOf     index name → 'YYYY-MM-DD' or null (parseIndexName with the cluster's regex)
 *   pattern   DEFAULT_PATTERN, a family ('logstash-app-*'), or ALL_DATED (the default here, for callers before 0.3.103)
 *   ulm       backups go to S3 through ULM (core/cluster-kind.js)
 *   today     'YYYY-MM-DD', UTC
 * }
 * Returns null while the index list is not read: nothing is drawn that cannot be backed.
 */
export function logAvailability({ indices, data, dayOf, pattern = ALL_DATED, ulm = false, today = utcToday() }) {
  if (!Array.isArray(indices)) return null;
  const match = patternTest(pattern);
  const lo = addDay(today, -Math.round(MAP_YEARS_BACK * 365.25)), hi = addDay(today, MAP_DAYS_AHEAD);
  const outside = { before: new Set(), after: new Set() };
  // A day that can be placed; one outside the window is remembered apart and named.
  const onMap = (day) => {
    if (!realDay(day)) return false;
    if (day < lo) { outside.before.add(day); return false; }
    if (day > hi) { outside.after.add(day); return false; }
    return true;
  };

  // Live: the rows of each day.
  const live = new Map();
  const mine = [];
  let undated = 0, badDates = 0;
  for (const r of indices) {
    if (!r || !match(r.index)) continue;
    mine.push(r);
    if (!r.day) { undated++; continue; }
    if (!realDay(r.day)) { badDates++; continue; }
    if (!onMap(r.day)) continue;
    const a = live.get(r.day);
    if (a) a.push(r); else live.set(r.day, [r]);
  }

  // Backups. Per day: the names inside successful snapshots, which snapshots hold them, and
  // the snapshots that name the day but do not count (partial, failed, running).
  const okNames = new Map(), okSnaps = new Map(), ncSnaps = new Map();
  const d = data || {};
  const reasons = unknownReasons(d, ulm);
  let unreadNames = 0, snapshots = 0;
  const repos = Array.isArray(d.repos) ? d.repos : [];
  if (!(d.switchedOff && d.switchedOff.snapshots) && reposRead(d)) {
    for (const rp of repos) {
      const l = repoListing(d, rp);
      if (!l.rows) continue;
      for (const s of l.rows) {
        const st = snapStatus(s);
        const whole = st === 'SUCCESS' && !(Number(s.failed) > 0);
        if (!Array.isArray(s.indexNames)) { if (whole) unreadNames++; continue; }
        if (whole) snapshots++;
        const byDay = new Map();
        for (const n of s.indexNames) {
          if (!match(n)) continue;
          const day = dayOf(n);
          if (!onMap(day)) continue;
          const set = byDay.get(day);
          if (set) set.add(n); else byDay.set(day, new Set([n]));
        }
        for (const [day, names] of byDay) {
          const entry = { name: String(s.id || s.snapshot || ''), repo: rp.name, state: whole ? 'SUCCESS' : ncState(st), names };
          if (whole) {
            const all = okNames.get(day) || new Set();
            for (const n of names) all.add(n);
            okNames.set(day, all);
            (okSnaps.get(day) || okSnaps.set(day, []).get(day)).push(entry);
          } else {
            (ncSnaps.get(day) || ncSnaps.set(day, []).get(day)).push(entry);
          }
        }
      }
    }
    if (unreadNames) {
      reasons.push({ why: `${plural(unreadNames, 'successful snapshot')}: index names not read (the light listing names none).`,
        fix: 'Refreshing the Snapshots page reads them, up to the newest 500 per repository.' });
    }
  }
  const unknown = reasons.map((r) => `${r.why} ${r.fix}`);

  const backedOf = (day) => {
    const lv = live.get(day), set = okNames.get(day);
    if (!lv || !set) return 0;
    return lv.filter((r) => set.has(r.index)).length;
  };
  const memo = new Map();
  const stateOf = (day) => {
    let s = memo.get(day);
    if (s) return s;
    const lv = live.get(day);
    if (lv) s = backedOf(day) === lv.length ? 'both' : 'live';
    else if (okNames.has(day)) s = 'ok';
    else if (day > today) s = 'future';
    // Today before its first index exists is not over yet: never counted as Missing.
    else if (day === today) s = 'pending';
    else s = reasons.length ? 'unknown' : 'none';
    memo.set(day, s);
    return s;
  };

  const all = [...live.keys(), ...okNames.keys(), ...ncSnaps.keys()].sort();
  const from = all.length ? all[0] : null;
  const to = all.length ? (all[all.length - 1] > today ? all[all.length - 1] : today) : null;
  const gap = trailingGap(mine, today);

  // One walk up to today: the counts, the ranges the tiles show, and the periods. `ranges.live`
  // and `ranges.backed` are the days with a live index / FULLY backed up (every live index of
  // the day in a successful snapshot, or no live index and a successful one holds the day: the
  // map's dark green and blue — a light-green day is not backed up); the others are the days of
  // that state.
  const counts = { both: 0, live: 0, ok: 0, none: 0, unknown: 0 };
  const span = () => ({ days: 0, from: null, to: null });
  const ranges = { live: span(), backed: span(), both: span(), ok: span(), none: span(), unknown: span() };
  const hit = (r, day) => { r.days++; if (!r.from) r.from = day; r.to = day; };
  const periods = [];
  let ahead = 0, liveIndices = 0;
  if (from) {
    let cur = null;
    for (let day = from; day <= to; day = addDay(day)) {
      const s = stateOf(day);
      if (day > today) { if (s !== 'future') ahead++; continue; }
      if (s === 'pending') continue;
      counts[s]++;
      // ranges.live is "has a live index" (both and live days), counted just below.
      if (s !== 'live') hit(ranges[s], day);
      const lv = live.get(day);
      if (lv) { hit(ranges.live, day); liveIndices += lv.length; }
      if (s === 'both' || s === 'ok') hit(ranges.backed, day);
      if (!cur || cur.state !== s) {
        cur = { from: day, to: day, days: 0, state: s, live: 0, backed: 0, held: new Map(), notCounted: new Map(), why: '' };
        periods.push(cur);
      }
      cur.to = day; cur.days++;
      if (lv) { cur.live += lv.length; cur.backed += backedOf(day); }
      for (const e of okSnaps.get(day) || []) cur.held.set(`${e.repo}/${e.name}`, e);
      for (const e of ncSnaps.get(day) || []) cur.notCounted.set(`${e.repo}/${e.name}`, e);
    }
  }
  const lastDay = to && to > today ? today : to;
  // The end of the walk: the last period's last day — yesterday while today has nothing yet.
  const walkEnd = periods.length ? periods[periods.length - 1].to : lastDay;
  for (const p of periods) {
    const held = [...p.held.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0)).map((e) => ({ name: e.name, repo: e.repo }));
    const notCounted = [...p.notCounted.values()].sort((a, b) => (a.name < b.name ? -1 : 1)).map((e) => ({ name: e.name, repo: e.repo, state: e.state }));
    p.held = held;
    p.notCounted = notCounted;
    p.why = whyOf(p, { reasons, gap, lastDay: walkEnd });
  }
  periods.forEach((p, i) => { p.n = i; });

  const describe = (day) => {
    const s = stateOf(day);
    const lines = [`${day} · ${STATE_LABEL[s]}`];
    const lv = live.get(day);
    lines.push(lv ? `Live: ${plural(lv.length, 'index', 'indices')}, ${backedOf(day)} of ${lv.length} in a successful snapshot` : 'Live: no index');
    const o = okSnaps.get(day), nc = ncSnaps.get(day);
    if (o) lines.push(`Backup: in ${plural(o.length, 'successful snapshot')}`);
    if (nc) lines.push(`Not counted: named in ${nc.map((e) => `${e.name} (${e.state})`).join(', ')}`);
    if (!o && reasons.length) lines.push('Backup: not every snapshot could be read');
    else if (!o) lines.push('Backup: in no successful snapshot');
    if (day > today) lines.push('Dated after today');
    return lines.join('\n');
  };

  /** One day, for the day panel: its live indices and the snapshots that hold or name them. */
  const dayInfo = (day) => {
    const lv = (live.get(day) || []).slice().sort((a, b) => (a.index < b.index ? -1 : 1));
    const set = okNames.get(day) || new Set();
    const ncAll = new Set();
    for (const e of ncSnaps.get(day) || []) for (const n of e.names) ncAll.add(n);
    const of = lv.length || set.size || ncAll.size;
    const liveSet = new Set(lv.map((r) => r.index));
    const holds = (names) => (lv.length ? [...names].filter((n) => liveSet.has(n)).length : names.size);
    return {
      day, state: stateOf(day), label: STATE_LABEL[stateOf(day)],
      live: lv, backed: backedOf(day), of,
      snaps: (okSnaps.get(day) || []).map((e) => ({ name: e.name, repo: e.repo, state: e.state, holds: holds(e.names), of })),
      notCounted: (ncSnaps.get(day) || []).map((e) => ({ name: e.name, repo: e.repo, state: e.state, holds: holds(e.names), of })),
      // Names held in successful snapshots that are not live any more (a blue day's list).
      heldOnly: [...set].filter((n) => !liveSet.has(n)).sort(),
      reasons: stateOf(day) === 'unknown' || (stateOf(day) === 'live' && reasons.length) ? reasons : [],
    };
  };

  return {
    today, pattern, from, to, lastDay, stateOf, describe, dayInfo,
    counts, ranges, periods, ahead, undated, badDates, liveIndices,
    reasons, unknown, snapshots, gap,
    outside: { before: outside.before.size, after: outside.after.size, window: { from: lo, to: hi },
      first: outside.before.size ? [...outside.before].sort()[0] : null, last: outside.after.size ? [...outside.after].sort().pop() : null },
  };
}

/** "a, b and 3 more" — the first few names of a list. */
function some(names, n = 3) {
  return names.length <= n ? names.join(', ') : `${names.slice(0, n).join(', ')} and ${names.length - n} more`;
}

/** A period's "Why (worked out)": what ElasticPro read, never a guess. */
function whyOf(p, { reasons, gap, lastDay }) {
  const nc = p.notCounted;
  const ncText = () => {
    const states = [...new Set(nc.map((e) => e.state))];
    const names = some(nc.map((e) => e.name));
    return states.length === 1 && states[0] === 'PARTIAL'
      ? `named only in PARTIAL snapshots (${names}): not counted`
      : `named only in snapshots that did not succeed (${some(nc.map((e) => `${e.name} ${e.state}`))}): not counted`;
  };
  switch (p.state) {
    case 'both': return 'every live index is also in a successful snapshot';
    case 'live': {
      const parts = [`${p.backed} of ${p.live} live indices are in a successful snapshot`];
      if (reasons.length) parts.push('not every snapshot could be read');
      if (nc.length) parts.push(`also named in ${some(nc.map((e) => `${e.name} (${e.state})`))}: not counted`);
      return parts.join('; ');
    }
    case 'ok': return `no live index; held in ${plural(p.held.length, 'successful snapshot')}`;
    case 'none': {
      const parts = [];
      if (nc.length) parts.push(ncText());
      if (gap && p.to === lastDay && (!gap.newest || p.from > gap.newest)) {
        parts.push(gap.newest ? `at the end: no live index since ${gap.newest}` : 'no live index carries a date up to today');
      }
      if (!parts.length) parts.push('no live index, and no successful snapshot holds these days');
      return parts.join('; ');
    }
    case 'unknown': return `not known: ${reasons.map((r) => r.why).join(' ')}`;
    default: return '';
  }
}

/** The text of the "Held in successful snapshots" column: '—', the names, or how many with the first and last. */
export function heldText(held) {
  if (!held || !held.length) return '—';
  if (held.length <= 2) return held.map((e) => e.name).join(', ');
  return `${held.length} snapshots (${held[0].name} … ${held[held.length - 1].name})`;
}

const daysInMonth = (y, m) => new Date(Date.UTC(y, m, 0)).getUTCDate();

/** The `n` calendar months ending with today's, oldest first: ['2026-06', …, '2026-11']. */
export function monthWindow(n, today = utcToday()) {
  const out = [];
  let y = Number(today.slice(0, 4)), m = Number(today.slice(5, 7));
  for (let k = 0; k < n; k++) {
    out.unshift(`${y}-${String(m).padStart(2, '0')}`);
    m--; if (m < 1) { m = 12; y--; }
  }
  return out;
}

/**
 * The Day map's rows for the last `n` months: `[{ym, cells: [{day, state}]}]`, one cell per
 * calendar day. A day before the pattern's first day is 'pre' (an empty dashed square), a day
 * after today 'future'; every other day is the state the periods are made of.
 */
export function mapMonths(av, n, today = (av && av.today) || utcToday()) {
  return monthWindow(n, today).map((ym) => {
    const y = Number(ym.slice(0, 4)), m = Number(ym.slice(5, 7));
    const cells = [];
    for (let dd = 1; dd <= daysInMonth(y, m); dd++) {
      const day = `${ym}-${String(dd).padStart(2, '0')}`;
      const state = !av || !av.from ? (day > today ? 'future' : 'pre')
        : day > today ? av.stateOf(day) : day < av.from ? 'pre' : av.stateOf(day);
      cells.push({ day, state });
    }
    return { ym, cells };
  });
}

/**
 * The families inside a pattern, from live indices and the names inside every snapshot read,
 * sorted. Only names that carry a date (dayOf) have a family.
 */
export function familiesIn({ indices, data, dayOf, pattern = ALL_DATED }) {
  const match = patternTest(pattern);
  const out = new Set();
  const add = (n, day) => { if (!match(n)) return; const f = familyOf(n, day); if (f) out.add(f); };
  for (const r of indices || []) if (r && r.day) add(r.index, r.day);
  const d = data || {};
  const snaps = d.snapshots || {};
  for (const rows of Object.values(snaps)) {
    if (!Array.isArray(rows)) continue;
    for (const s of rows) if (s && Array.isArray(s.indexNames)) for (const n of s.indexNames) add(n, dayOf(n));
  }
  return [...out].sort();
}

/** The pattern menu: logstash-* first, then every family found, then All dated indices. */
export function patternChoices(o) {
  const fams = familiesIn({ ...o, pattern: ALL_DATED }).filter((f) => f !== DEFAULT_PATTERN);
  return [DEFAULT_PATTERN, ...fams, ALL_DATED];
}

/**
 * "By index family": the pattern shown (first, `shown`) and each family inside it, each worked
 * out by logAvailability itself — the same days the page draws, never a second count.
 * `av` is the shown pattern's result, when the caller has it.
 */
export function familyRows(o, av = null) {
  const row = (family, a, shown) => ({
    family, shown,
    live: a ? a.ranges.live : null, backed: a ? a.ranges.backed : null,
    missing: a ? a.counts.none : null, unknown: a ? a.counts.unknown : null,
    newest: a && a.gap ? a.gap.newest : null,
  });
  const top = av || logAvailability(o);
  const out = [row(o.pattern, top, true)];
  for (const f of familiesIn(o)) if (f !== o.pattern) out.push(row(f, logAvailability({ ...o, pattern: f }), false));
  return out;
}
