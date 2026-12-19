/**
 * Query pressure: what a cluster is being asked to do per second, read from two `_nodes/stats`
 * readings of it (core/es.js nodesRates — indices, thread_pool and breaker, filtered to the
 * counters below). One definition for every card that shows it (Nodes & shards' Query
 * pressure card, the Clusters overview): `nodeRates(clusterId)`.
 *
 *   - a counter is cumulative since the node started, so a rate is the delta between the two
 *     most recent readings over the seconds between them, summed over the nodes;
 *   - a queue is a level, not a counter: the latest reading, as it is;
 *   - before two readings exist nothing is a rate — `measured: false`, the rate fields null,
 *     and the card says "measuring · next poll". Unknown is not zero. The same when a counter
 *     went backwards (a node restarted): the reading is a new baseline, not a negative rate;
 *   - a counter no node reported (a filtered answer, an older cluster) stays null, so a
 *     missing breaker section is "not known", never "0 trips".
 *
 * The arithmetic is `readingOf` + `ratesBetween`, pure and tested in tools/unit/node-rates.test.mjs.
 * The readings are kept here, per cluster, the last two only (`recordReading`), by whichever
 * page is polling the cluster, each through `takeReading`.
 *
 * When a reading was taken is when the cluster gave it (0.3.109). The read is an Interactive GET
 * the core answers from its read cache when the same request was answered less than its minimum
 * gap ago (Config › Requests, 60 s unless changed): such a copy carries the time of the reading it
 * copies, so it is ignored (`r.at <= last.at`), never a second reading of a cluster at rest ("0/s",
 * a measured "No pressure") nor a rate divided by the wrong time. A new reading is asked for only
 * once the gap since the last is over (`nextReadingAt`).
 */

import { state, minGapMs } from './state.js';
import { dur } from '../lib/fmt.js';

/** A reading older than this is not "now": a page left for an hour does not show that hour's end as current. */
export const READING_MAX_AGE_MS = 6 * 60000;
/**
 * How old a reading — and how far apart two — may be and still be "now": six minutes, or the
 * core's minimum gap and a minute when that is longer (it is 30–600 s). Under a 10-minute gap two
 * readings are never less than ten minutes apart; a window shorter than the gap would leave the
 * card "measuring" for ever.
 */
export const readingWindowMs = (gapMs = minGapMs()) => Math.max(READING_MAX_AGE_MS, gapMs + 60000);
/** How far past the gap a new reading is asked for: the core's clock and this page's are a little apart. */
export const GAP_MARGIN_MS = 1500;

/* ------------------------------------ tasks ------------------------------------ */

/**
 * Tasks that run for the life of the node. `geoip-downloader` and the monitor tasks are
 * always "running"; counting them as work in flight would bury the one search that is.
 */
export const PERPETUAL = /geoip-downloader|cluster:monitor\/tasks\/lists|health-node|persistent/i;

/**
 * How many tasks are in flight: the `_cat/tasks` rows the Nodes page already holds, less the
 * perpetual ones. null when the listing is not an array — not read, or refused.
 */
export function activeTaskCount(tasks) {
  if (!Array.isArray(tasks)) return null;
  return tasks.filter((t) => !PERPETUAL.test(`${(t && t.action) || ''} ${(t && t.type) || ''}`)).length;
}

/* ----------------------------------- readings ----------------------------------- */

/** The counters one reading sums, and where each sits in a node's `_nodes/stats` entry. */
const COUNTERS = {
  query: (n) => n.indices && n.indices.search && n.indices.search.query_total,
  queryMs: (n) => n.indices && n.indices.search && n.indices.search.query_time_in_millis,
  index: (n) => n.indices && n.indices.indexing && n.indices.indexing.index_total,
  deletes: (n) => n.indices && n.indices.indexing && n.indices.indexing.delete_total,
  searchRejected: (n) => n.thread_pool && n.thread_pool.search && n.thread_pool.search.rejected,
  writeRejected: (n) => n.thread_pool && n.thread_pool.write && n.thread_pool.write.rejected,
  // The bulk pool exists on clusters older than 6.3 only; newer ones fold it into write.
  bulkRejected: (n) => n.thread_pool && n.thread_pool.bulk && n.thread_pool.bulk.rejected,
  searchQueue: (n) => n.thread_pool && n.thread_pool.search && n.thread_pool.search.queue,
  writeQueue: (n) => n.thread_pool && n.thread_pool.write && n.thread_pool.write.queue,
  trips: (n) => sumTrips(n.breakers),
  parentTrips: (n) => n.breakers && n.breakers.parent && n.breakers.parent.tripped,
  requestTrips: (n) => n.breakers && n.breakers.request && n.breakers.request.tripped,
  fielddataTrips: (n) => n.breakers && n.breakers.fielddata && n.breakers.fielddata.tripped,
};

/** Every breaker's trips added up, or undefined when the node reports no breakers. */
function sumTrips(b) {
  if (!b || typeof b !== 'object') return undefined;
  let sum = 0, any = false;
  for (const x of Object.values(b)) {
    const t = x && Number(x.tripped);
    if (Number.isFinite(t)) { sum += t; any = true; }
  }
  return any ? sum : undefined;
}

/**
 * One `_nodes/stats` answer as a reading: every counter summed over the nodes, `at` when it
 * was read. A counter no node reported is null (unknown is not zero). null when the answer
 * is not a nodes answer at all.
 */
export function readingOf(answer, at = Date.now()) {
  if (!answer || typeof answer !== 'object' || !answer.nodes || typeof answer.nodes !== 'object') return null;
  const out = { at: Number(at), nodes: Object.keys(answer.nodes).sort().join(',') };
  for (const [key, pick] of Object.entries(COUNTERS)) {
    let sum = 0, any = false;
    for (const n of Object.values(answer.nodes)) {
      if (!n || typeof n !== 'object') continue;
      const v = Number(pick(n));
      if (Number.isFinite(v)) { sum += v; any = true; }
    }
    out[key] = any ? sum : null;
  }
  return out;
}

/** The result shape when there is nothing to divide yet. Queues come from the latest reading. */
function unmeasured(latest, why = '') {
  return {
    measured: false, sinceMs: null, why,
    searchPerSec: null, searchLatencyMs: null, indexPerSec: null, deletesPerSec: null,
    rejected: null, rejectedBy: { search: null, write: null, bulk: null },
    breakerTrips: null, tripsBy: { parent: null, request: null, fielddata: null },
    searchQueue: latest ? latest.searchQueue : null,
    writeQueue: latest ? latest.writeQueue : null,
    queueSustained: false,
  };
}

/** b − a for one counter: null when either side is unknown or the counter went backwards. */
function delta(a, b, key) {
  if (a[key] === null || b[key] === null || a[key] === undefined || b[key] === undefined) return null;
  const d = b[key] - a[key];
  return d < 0 ? null : d;
}

/**
 * The rates between two readings, `a` the older and `b` the newer (`readingOf`). Not a
 * measurement until the readings are at least a second apart. Per field: null when either
 * reading lacks the counter or it went backwards; the latency is the search time over the
 * searches between the readings, and null when there were none (no searches, no latency —
 * not 0 ms). `rejected` and `breakerTrips` are counts between the two readings.
 */
export function ratesBetween(a, b, now = null, maxAgeMs = READING_MAX_AGE_MS) {
  if (!a || !b) return unmeasured(b || a || null);
  const sec = (b.at - a.at) / 1000;
  if (!(sec >= 1)) return unmeasured(b);
  if (now !== null && now - b.at > maxAgeMs) return { ...unmeasured(b, `the last reading is ${dur(now - b.at)} old`), searchQueue: null, writeQueue: null };
  // Two polls far apart (the page was left, then opened again): their counters' difference is an
  // average over that whole gap, not the rate now. The newer reading is the baseline for the next.
  if (b.at - a.at > maxAgeMs) return unmeasured(b, `the two polls are ${dur(b.at - a.at)} apart: not a rate now · next poll`);
  // A node that answered one reading and not the other would count its whole life as this interval.
  if (a.nodes !== undefined && b.nodes !== undefined && a.nodes !== b.nodes) return unmeasured(b, 'the nodes that answered changed between the two polls');
  const dq = delta(a, b, 'query'), dqMs = delta(a, b, 'queryMs');
  const di = delta(a, b, 'index'), dd = delta(a, b, 'deletes');
  const rs = delta(a, b, 'searchRejected'), rw = delta(a, b, 'writeRejected'), rb = delta(a, b, 'bulkRejected');
  const trips = delta(a, b, 'trips');
  const sum = (...xs) => (xs.every((x) => x === null) ? null : xs.reduce((n, x) => n + (x || 0), 0));
  const above = (x) => Number.isFinite(x) && x > 0;
  return {
    measured: true, why: '',
    sinceMs: b.at - a.at,
    searchPerSec: dq === null ? null : dq / sec,
    searchLatencyMs: dq === null || dqMs === null ? null : dq > 0 ? dqMs / dq : null,
    indexPerSec: di === null ? null : di / sec,
    deletesPerSec: dd === null ? null : dd / sec,
    rejected: sum(rs, rw, rb),
    rejectedBy: { search: rs, write: rw, bulk: rb },
    breakerTrips: trips,
    tripsBy: { parent: delta(a, b, 'parentTrips'), request: delta(a, b, 'requestTrips'), fielddata: delta(a, b, 'fielddataTrips') },
    searchQueue: b.searchQueue,
    writeQueue: b.writeQueue,
    // A queue above zero in both readings is work waiting, not a moment caught mid-burst.
    queueSustained: (above(a.searchQueue) && above(b.searchQueue)) || (above(a.writeQueue) && above(b.writeQueue)),
  };
}

/**
 * Whether the cluster is under query pressure — the one rule the Query pressure card's pill
 * follows. 'pressure' when, between the last two polls, any work was rejected or any breaker
 * tripped, or a search or write queue stood above zero in both; 'none' when measured and none of
 * that; 'unknown' before two readings exist, and when nothing tripped but a figure it rests on is
 * not known (a counter reset by a restart, a section not reported): "none" is said only of what
 * was measured. `why` names what tripped it, `missing` what was not measured, in words.
 */
export function pressureState(rates) {
  if (!rates || !rates.measured) return { state: 'unknown', why: [], missing: [] };
  const gone = (v) => v === null || v === undefined;
  const missing = [[rates.rejected, 'rejections'], [rates.breakerTrips, 'breaker trips'], [rates.searchQueue, 'search queue'], [rates.writeQueue, 'write queue']]
    .filter(([v]) => gone(v)).map(([, what]) => `${what} not measured`);
  const why = [];
  if (rates.rejected > 0) why.push(`${rates.rejected} rejected`);
  if (rates.breakerTrips > 0) why.push(`${rates.breakerTrips} breaker trip${rates.breakerTrips === 1 ? '' : 's'}`);
  if (rates.queueSustained) why.push('a queue above zero for two polls');
  return { state: why.length ? 'pressure' : missing.length ? 'unknown' : 'none', why, missing };
}

/* --------------------------------- the data layer --------------------------------- */

/** cluster id → the last two readings, oldest first. */
const readings = new Map();

/**
 * Keep one `_nodes/stats` answer for `clusterId`, read at `at`. Only the two most recent
 * readings are kept; a reading older than the one already held is ignored (answers can land
 * out of order), and one under a second after it replaces it. Returns the reading, or null when the answer was not one.
 */
export function recordReading(clusterId, answer, at = Date.now()) {
  const r = readingOf(answer, at);
  if (!r) return null;
  const kept = readings.get(clusterId) || [];
  const last = kept[kept.length - 1];
  if (last && r.at <= last.at) return r;
  // Under a second after the last (the page's opening read and a ↻ landing together): not a second
  // poll — no rate can be read from it (ratesBetween) — so it takes the last one's place. Kept as
  // two, the card stayed "measuring" while the second poll, seeing two readings, never went (0.3.108).
  const next = last && r.at - last.at < MIN_APART_MS ? [...kept.slice(0, -1), r] : [...kept, r];
  readings.set(clusterId, next.slice(-2));
  return r;
}
/** Two readings closer than this are one poll (ratesBetween needs a second between them). */
const MIN_APART_MS = 1000;

/** When the latest reading of a cluster was taken (ms), or 0 when there is none. */
export function latestReadingAt(clusterId) {
  const kept = readings.get(clusterId);
  return kept && kept.length ? kept[kept.length - 1].at : 0;
}

/** How many readings are held for a cluster (0, 1 or 2) — two make a measurement. */
export function readingCount(clusterId) { return (readings.get(clusterId) || []).length; }

/**
 * When a new reading of a cluster can be had (ms): the core's minimum gap after the reading held,
 * and a little more — asked sooner, the core hands that reading back. 0 when none is held.
 */
export function nextReadingAt(clusterId, gapMs = minGapMs()) {
  const at = latestReadingAt(clusterId);
  return at ? at + gapMs + GAP_MARGIN_MS : 0;
}

/**
 * Take one rate reading of a cluster through its client (EsClient.nodesRates, `{json, at, cached}`)
 * and keep it, stamped with when the cluster gave it (`at`: now, or the age of the reading the core
 * answered from its cache) — not when it landed here. The one way every page reads the rates
 * (Nodes & shards, the Clusters expanded row). A copy of a reading already held is ignored by
 * recordReading (it is not newer). Throws what the read threw. Returns `{at, cached, count}`:
 * when the answer was given, whether it was the core's copy, and how many readings are held now.
 */
export async function takeReading(clusterId, cl) {
  const got = await cl.nodesRates();
  const answer = got && typeof got === 'object' && 'json' in got ? got.json : got;
  const at = got && Number.isFinite(got.at) ? got.at : Date.now();
  recordReading(clusterId, answer, at);
  return { at, cached: !!(got && got.cached), count: readingCount(clusterId) };
}

/**
 * The query pressure of one cluster, from its two most recent readings, plus the tasks in
 * flight from the shard dataset the page already holds (state.shards `tasks`; null when not
 * read). `measured: false` with null rates until two readings exist.
 */
export function nodeRates(clusterId, now = Date.now()) {
  const kept = readings.get(clusterId) || [];
  const rates = ratesBetween(kept.length > 1 ? kept[0] : null, kept[kept.length - 1] || null, now, readingWindowMs());
  const got = state.shards.get(clusterId);
  return { ...rates, activeTasks: activeTaskCount(got && got.tasks) };
}
