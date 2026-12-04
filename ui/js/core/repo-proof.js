/**
 * Whether a repository's size is proven exact, and the tightest lower bound when it is not
 * (owner 2026-12-04: "exact only when proven"). Pure; core/volume.js repoBytesOf — the one
 * definition of a repository's size — calls it, and every page takes the answer from there.
 *
 * Elasticsearch reports, per snapshot and per shard, `incremental` (the files this snapshot
 * uploaded: none was in the repository before) and `total` (every file it references).
 *
 *   The bound, per shard s, kept snapshots from the base (oldest kept SUCCESS) on, oldest first:
 *       L = total(base, s);   then for each later K:   L = max(L + incremental(K, s), total(K, s))
 *   The repository's bound is the sum of L over its shards. Never above the bytes it holds: what
 *   K uploaded was in no earlier snapshot, so it adds to what L already stands for; and every file
 *   K references is held. No file is counted twice.
 *
 *   Evidence of bytes the bound cannot see: K references files that were in the repository before
 *   it (total − incremental) beyond what the kept snapshots before it account for (L). They came
 *   from a snapshot no longer kept — one deleted in the middle, or the earlier snapshots of a
 *   second set of indices. Then the size is "at least".
 *
 *   A deleted snapshot need not leave that evidence (K may reuse little of what the deleted one
 *   wrote). For SLM snapshots the policy's schedule tells: every run from the base on must be
 *   there. Snapshots taken by hand cannot be checked that way, so they leave the size "at least".
 */

/** Shards in one snapshot past which none are kept: the server's `MAX_SHARDS` (repo_size.rs). */
export const MAX_SHARDS = 20000;

/** The shard figures of one snapshot as the server keeps them: {index: [inc0, tot0, inc1, tot1, …]}. */
const pairs = (shards) => {
  const out = [];
  for (const [index, flat] of Object.entries(shards || {})) {
    if (!Array.isArray(flat)) continue;
    for (let i = 0; i + 1 < flat.length; i += 2) out.push([`${index}#${i / 2}`, Number(flat[i]) || 0, Number(flat[i + 1]) || 0]);
  }
  return out;
};

/**
 * The per-shard bound and evidence over `chain` (the base, then every later kept snapshot, oldest
 * first). `shardsOf(s)` gives a snapshot's figures; undefined when it is not measured per shard
 * yet, null when it was and the answer had none (or too many shards to keep).
 * `{bound, deleted: [{before, after}], series: [{after}], missing, none}`: `bound` null when a
 * snapshot of the chain has no shard figures (`missing` not yet asked, `none` that have none).
 */
export function shardChain(chain, shardsOf) {
  let missing = 0, none = 0;
  for (const s of chain) {
    const f = shardsOf(s);
    if (f === undefined) missing++; else if (!f) none++;
  }
  if (missing || none) return { bound: null, deleted: [], series: [], missing, none };
  const L = new Map();
  const holder = new Map();
  const deleted = [], series = [];
  chain.forEach((s, n) => {
    let hidden = null, fresh = false;
    for (const [key, inc, tot] of pairs(shardsOf(s))) {
      const prev = L.has(key) ? L.get(key) : 0;
      if (n > 0 && tot - inc > prev) {
        if (holder.has(key)) hidden = hidden || holder.get(key); else fresh = true;
      }
      L.set(key, n === 0 ? tot : Math.max(prev + inc, tot));
      holder.set(key, s);
    }
    if (hidden) deleted.push({ before: hidden, after: s });
    if (fresh) series.push({ after: s });
  });
  let bound = 0;
  for (const v of L.values()) bound += v;
  return { bound, deleted, series, missing: 0, none: 0 };
}

/**
 * The per-shard figures of one snapshot's `_status` answer (`snapshots[0]`), as the server keeps
 * them: {index: [inc0, tot0, inc1, tot1, …]}, by shard number. Only shards that finished (stage
 * DONE): what a failed shard uploaded may be referenced by nothing, and counting it could pass the
 * real size, so it is 0. Null when the answer has no per-index figures, or more than MAX_SHARDS.
 */
export function shardFigures(one) {
  const indices = one && one.indices;
  if (!indices || typeof indices !== 'object') return null;
  const out = {};
  let count = 0;
  for (const [name, ix] of Object.entries(indices)) {
    const sh = (ix && ix.shards) || {};
    const ids = Object.keys(sh).map(Number).filter((n) => Number.isInteger(n) && n >= 0);
    const n = ids.length ? Math.max(...ids) + 1 : 0;
    // As the server: past MAX_SHARDS none are kept (repo_size.rs), and nothing that size is built.
    count += n;
    if (count > MAX_SHARDS) return null;
    const flat = new Array(2 * n).fill(0);
    for (const id of ids) {
      const x = sh[id] || {};
      if (String(x.stage || 'DONE').toUpperCase() !== 'DONE') continue;
      const st = x.stats || {};
      const i = Number(st.incremental && st.incremental.size_in_bytes), t = Number(st.total && st.total.size_in_bytes);
      if (isFinite(i) && isFinite(t)) { flat[2 * id] = i; flat[2 * id + 1] = t; }
    }
    out[name] = flat;
  }
  return out;
}

/* --------------------------------------- SLM schedules --------------------------------------- */

const MONTHS = ['JAN', 'FEB', 'MAR', 'APR', 'MAY', 'JUN', 'JUL', 'AUG', 'SEP', 'OCT', 'NOV', 'DEC'];
const DAYS = ['SUN', 'MON', 'TUE', 'WED', 'THU', 'FRI', 'SAT'];

/** One cron field as a set of numbers in [lo, hi]; null when it uses what this reading does not (L, W, #). */
function field(text, lo, hi, names = null, base = 0) {
  const out = new Set();
  const val = (t) => {
    const u = t.toUpperCase();
    if (names && names.includes(u)) return names.indexOf(u) + base;
    return /^\d+$/.test(t) ? Number(t) : NaN;
  };
  for (const part of String(text).split(',')) {
    const [range, stepText] = part.split('/');
    const step = stepText === undefined ? 1 : Number(stepText);
    if (!(step >= 1)) return null;
    let a, b;
    if (range === '*' || range === '?') { a = lo; b = hi; }
    else if (range.includes('-')) { [a, b] = range.split('-').map(val); }
    else { a = val(range); b = stepText === undefined ? a : hi; }
    if (!isFinite(a) || !isFinite(b) || a < lo || b > hi || a > b) return null;
    for (let v = a; v <= b; v += step) out.add(v);
  }
  return out;
}

/**
 * An SLM schedule read for checking: Quartz cron, UTC (seconds minutes hours day-of-month month
 * day-of-week [year]), or an interval ("30m", "1h", "1d"). Null when it cannot be read here.
 */
export function readSchedule(text) {
  const t = String(text || '').trim();
  const iv = /^(\d+)(s|m|h|d)$/.exec(t);
  if (iv) return { every: Number(iv[1]) * { s: 1000, m: 60000, h: 3600000, d: 86400000 }[iv[2]] };
  const f = t.split(/\s+/);
  if (f.length < 6 || f.length > 7) return null;
  const min = field(f[1], 0, 59), hour = field(f[2], 0, 23), month = field(f[4], 1, 12, MONTHS, 1);
  const domAny = f[3] === '?' || f[3] === '*', dowAny = f[5] === '?' || f[5] === '*';
  const dom = domAny ? null : field(f[3], 1, 31);
  // Quartz numbers the days 1 (Sunday) to 7.
  const dow = dowAny ? null : field(f[5], 1, 7, DAYS, 1);
  const year = f[6] && f[6] !== '*' ? field(f[6], 1970, 2199) : null;
  if (!min || !hour || !month || (!domAny && !dom) || (!dowAny && !dow) || (f[6] && f[6] !== '*' && !year)) return null;
  return { min, hour, month, dom, dow, year };
}

const MIN = 60000;

/** The cron's fire times (whole minutes, ms) in (from, to]; null past `cap` of them. Skips whole days and hours that cannot match. */
function fires(c, from, to, cap = 100000) {
  const out = [];
  const HOUR = 60 * MIN, DAY = 24 * HOUR;
  let t = Math.floor(from / MIN) * MIN + MIN;
  while (t <= to) {
    const d = new Date(t);
    const dayOk = c.month.has(d.getUTCMonth() + 1) && (!c.dom || c.dom.has(d.getUTCDate()))
      && (!c.dow || c.dow.has(d.getUTCDay() + 1)) && (!c.year || c.year.has(d.getUTCFullYear()));
    if (!dayOk) { t = Math.floor(t / DAY) * DAY + DAY; continue; }
    if (!c.hour.has(d.getUTCHours())) { t = Math.floor(t / HOUR) * HOUR + HOUR; continue; }
    if (c.min.has(d.getUTCMinutes())) {
      out.push(t);
      if (out.length > cap) return null;
    }
    t += MIN;
  }
  return out;
}

const LATE_MS = 30 * MIN;

/**
 * Whether the kept snapshots of one SLM policy are every run its schedule made in the window
 * (`from`, `to`]: `{ok}`, or `{ok: false, missing: time}`, or `{ok: null, why}` when it cannot be
 * told. `starts` are the kept snapshots' start times (ms). A run is matched by a snapshot that
 * started from a minute before it to half way to the next run (at most 30 minutes after).
 */
const memo = new Map();
export function scheduleComplete(schedule, starts, from, to) {
  const key = `${schedule}|${from}|${to}|${[...starts].sort((x, y) => x - y).join(',')}`;
  if (memo.has(key)) return memo.get(key);
  const r = scheduleCheck(schedule, starts, from, to);
  if (memo.size > 500) memo.clear();
  memo.set(key, r);
  return r;
}

function scheduleCheck(schedule, starts, from, to) {
  const c = readSchedule(schedule);
  if (!c) return { ok: null, why: `its schedule "${schedule}" cannot be read here` };
  const sorted = [...starts].sort((a, b) => a - b);
  if (c.every) {
    // An interval: no run may be missing between two kept ones, nor at the window's ends.
    const pts = [from, ...sorted.filter((s) => s > from && s <= to), to];
    for (let i = 1; i < pts.length; i++) {
      if (pts[i] - pts[i - 1] > c.every * 1.5 + MIN) return { ok: false, missing: pts[i - 1] + c.every };
    }
    return { ok: true };
  }
  const f = fires(c, from, to);
  if (f === null) return { ok: null, why: 'the window is too long to check' };
  for (let i = 0; i < f.length; i++) {
    const next = i + 1 < f.length ? f[i + 1] : f[i] + 2 * LATE_MS;
    const late = Math.min(LATE_MS, (next - f[i]) / 2);
    if (!sorted.some((s) => s >= f[i] - MIN && s <= f[i] + late)) return { ok: false, missing: f[i] };
  }
  return { ok: true };
}

/**
 * The SLM check of the kept snapshots after the base (`after`, oldest first; each row's `policy`
 * from its metadata): every one taken by a policy this cluster has, whose schedule was not changed
 * since the base, and no run of it missing from the base to the newest kept snapshot.
 * `{ok, manual, why: [...]}`.
 */
export function slmComplete(base, after, slm) {
  const why = [];
  if (!after.length) return { ok: true, manual: 0, why };
  const manual = after.filter((s) => !s.policy).length;
  if (manual) why.push(manual === 1 ? 'a snapshot taken by hand after the oldest kept one cannot be checked for a deleted one before it'
    : `${manual} snapshots taken by hand after the oldest kept one cannot be checked for deleted ones before them`);
  const from = base.start, to = after[after.length - 1].start;
  const byPolicy = new Map();
  for (const s of after) if (s.policy) byPolicy.set(s.policy, [...(byPolicy.get(s.policy) || []), s]);
  const kept = [base, ...after];
  for (const [id, own] of byPolicy) {
    const p = (slm || []).find((x) => x && x.id === id);
    if (!p || !p.policy) { why.push(`policy ${id} is gone, so its schedule cannot be checked`); continue; }
    const changed = Number(p.modified_date_millis);
    if (!isFinite(changed) || changed > from) { why.push(`policy ${id} was ${isFinite(changed) ? 'changed' : 'not dated'} since the oldest kept snapshot, so its earlier schedule is not known`); continue; }
    const starts = kept.filter((s) => s.policy === id).map((s) => s.start);
    const r = scheduleComplete(p.policy.schedule, starts, from, to);
    if (r.ok === null) why.push(`policy ${id}: ${r.why}`);
    else if (!r.ok) {
      const before = [...kept].reverse().find((s) => s.start < r.missing);
      const later = kept.find((s) => s.start > r.missing);
      why.push(`policy ${id}'s run of ${new Date(r.missing).toISOString().slice(0, 16).replace('T', ' ')} UTC is not kept${before && later ? ` (between ${before.id} and ${later.id})` : ''}: a snapshot deleted, or a run that left none`);
    }
  }
  return { ok: !why.length, manual, why };
}
