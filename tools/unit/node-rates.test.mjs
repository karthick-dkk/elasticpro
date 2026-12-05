/**
 * Query pressure (core/node-rates.js): two `_nodes/stats` readings make the rates, one is a
 * baseline, a counter nobody reported stays unknown, and the queues are the latest level.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const R = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/node-rates.js')).href);

/** A two-node answer whose counters are the arguments, as the filtered `_nodes/stats` returns it. */
function answer({ q = 0, qMs = 0, ix = 0, del = 0, rej = 0, sq = 0, wq = 0, trips = 0 } = {}, extra = {}) {
  const node = (k) => ({
    name: `node-${k}`,
    indices: { search: { query_total: q * k, query_time_in_millis: qMs * k }, indexing: { index_total: ix * k, delete_total: del * k } },
    thread_pool: { search: { rejected: rej * k, queue: sq * k }, write: { rejected: 0, queue: wq * k } },
    breakers: { request: { tripped: trips * k }, fielddata: { tripped: 0 } },
    ...extra,
  });
  return { nodes: { a: node(1), b: node(2) } };
}

test('readingOf sums every counter over the nodes and stamps when it was read', () => {
  const r = R.readingOf(answer({ q: 10, qMs: 400, ix: 100, del: 5, rej: 1, sq: 2, wq: 3, trips: 1 }), 5000);
  assert.deepEqual(r, { at: 5000, nodes: 'a,b', query: 30, queryMs: 1200, index: 300, deletes: 15, searchRejected: 3, writeRejected: 0, bulkRejected: null,
    searchQueue: 6, writeQueue: 9, trips: 3, parentTrips: null, requestTrips: 3, fielddataTrips: 0 });
  assert.equal(R.readingOf(null), null);
  assert.equal(R.readingOf({ acknowledged: true }), null, 'not a nodes answer');
});

test('a counter no node reported is null, not 0', () => {
  const a = { nodes: { a: { name: 'a', indices: { search: { query_total: 5 } } } } };
  const r = R.readingOf(a, 1000);
  assert.equal(r.query, 5);
  assert.equal(r.queryMs, null);
  assert.equal(r.trips, null, 'no breakers section: trips unknown');
  assert.equal(r.searchQueue, null);
});

test('ratesBetween divides the deltas by the seconds between the readings', () => {
  const a = R.readingOf(answer({ q: 100, qMs: 3000, ix: 1000, del: 10, rej: 0, sq: 0, wq: 1, trips: 0 }), 10000);
  const b = R.readingOf(answer({ q: 160, qMs: 4800, ix: 4000, del: 40, rej: 2, sq: 1, wq: 0, trips: 1 }), 20000);
  const r = R.ratesBetween(a, b);
  assert.equal(r.measured, true);
  assert.equal(r.sinceMs, 10000);
  // Σ over nodes: queries 300 → 480 (+180 in 10 s), time 9000 → 14400 ms (+5400 over 180 queries)
  assert.equal(r.searchPerSec, 18);
  assert.equal(r.searchLatencyMs, 30);
  assert.equal(r.indexPerSec, 900);
  assert.equal(r.deletesPerSec, 9);
  assert.equal(r.rejected, 6, 'rejections between the readings, search + write');
  assert.equal(r.breakerTrips, 3);
  assert.equal(r.searchQueue, 3, 'the queue is the latest level, not a delta');
  assert.equal(r.writeQueue, 0);
});

test('one reading, or two less than a second apart, is not a measurement', () => {
  const a = R.readingOf(answer({ q: 1, sq: 4 }), 1000);
  for (const r of [R.ratesBetween(null, a), R.ratesBetween(a, null), R.ratesBetween(a, { ...a, at: 1500 }), R.ratesBetween(null, null)]) {
    assert.equal(r.measured, false);
    assert.equal(r.sinceMs, null);
    for (const k of ['searchPerSec', 'searchLatencyMs', 'indexPerSec', 'deletesPerSec', 'rejected', 'breakerTrips']) assert.equal(r[k], null, k);
  }
  assert.equal(R.ratesBetween(null, a).searchQueue, 12, 'the queue is a level: known from one reading');
  assert.equal(R.ratesBetween(null, null).searchQueue, null);
});

test('a counter that went backwards is a new baseline, not a negative rate; no searches means no latency', () => {
  const a = R.readingOf(answer({ q: 100, qMs: 500, ix: 50 }), 0);
  const b = R.readingOf(answer({ q: 10, qMs: 20, ix: 80 }), 10000);
  const r = R.ratesBetween(a, b);
  assert.equal(r.measured, true);
  assert.equal(r.searchPerSec, null);
  assert.equal(r.searchLatencyMs, null);
  assert.equal(r.indexPerSec, 9);
  const idle = R.ratesBetween(R.readingOf(answer({ q: 7, qMs: 9 }), 0), R.readingOf(answer({ q: 7, qMs: 9 }), 5000));
  assert.equal(idle.searchPerSec, 0);
  assert.equal(idle.searchLatencyMs, null, 'nothing was searched, so there is no latency to report');
});

test('a counter unknown on either side yields an unknown rate, not a rate from zero', () => {
  const a = R.readingOf({ nodes: { a: { indices: { search: { query_total: 5 } } } } }, 0);
  const b = R.readingOf({ nodes: { a: { indices: { search: { query_total: 25 } }, breakers: { request: { tripped: 2 } } } } }, 10000);
  const r = R.ratesBetween(a, b);
  assert.equal(r.searchPerSec, 2);
  assert.equal(r.indexPerSec, null);
  assert.equal(r.breakerTrips, null, 'the older reading had no breakers');
  assert.equal(r.rejected, null);
});

test('recordReading keeps the last two readings per cluster and nodeRates measures from them', () => {
  assert.equal(R.readingCount('c1'), 0);
  assert.equal(R.nodeRates('c1', 22000).measured, false);
  R.recordReading('c1', answer({ q: 10 }), 1000);
  assert.equal(R.readingCount('c1'), 1);
  assert.equal(R.latestReadingAt('c1'), 1000);
  assert.equal(R.nodeRates('c1', 22000).measured, false, 'one reading is a baseline');
  R.recordReading('c1', answer({ q: 40 }), 11000);
  assert.equal(R.nodeRates('c1', 22000).measured, true);
  assert.equal(R.nodeRates('c1', 22000).searchPerSec, 9);
  // A third reading replaces the oldest; a stale answer landing late is ignored.
  R.recordReading('c1', answer({ q: 40 }), 21000);
  assert.equal(R.readingCount('c1'), 2);
  assert.equal(R.nodeRates('c1', 22000).searchPerSec, 0);
  assert.equal(R.nodeRates('c1', 22000).sinceMs, 10000);
  R.recordReading('c1', answer({ q: 999 }), 15000);
  assert.equal(R.latestReadingAt('c1'), 21000, 'an older answer does not replace a newer reading');
  assert.equal(R.recordReading('c1', { acknowledged: true }), null);
  // 0.3.108: two reads landing together are one poll, so the second poll still goes and measures.
  R.recordReading('c9', answer({ q: 10 }), 1000);
  R.recordReading('c9', answer({ q: 12 }), 1600);
  assert.equal(R.readingCount('c9'), 1, 'a reading 0.6 s after the last takes its place');
  assert.equal(R.latestReadingAt('c9'), 1600);
  R.recordReading('c9', answer({ q: 42 }), 11600);
  assert.equal(R.nodeRates('c9', 12000).measured, true);
  assert.equal(R.nodeRates('c9', 12000).searchPerSec, 9, 'from the 1.6 s reading: (42 − 12) × 3 over 10 s');
  R.recordReading('c9', answer({ q: 45 }), 12000);
  assert.equal(R.nodeRates('c9', 12500).sinceMs, 10400, 'two held: the newer one moves, the baseline stays');
  assert.equal(R.nodeRates('c1', 22000).activeTasks, null, 'no shard dataset read: tasks unknown');
  assert.equal(R.nodeRates('other').measured, false);
});

test('activeTaskCount leaves out the perpetual tasks and is null without a listing', () => {
  assert.equal(R.activeTaskCount(null), null);
  assert.equal(R.activeTaskCount({}), null);
  assert.equal(R.activeTaskCount([]), 0);
  assert.equal(R.activeTaskCount([
    { action: 'indices:data/read/search', type: 'transport' },
    { action: 'cluster:monitor/tasks/lists', type: 'transport' },
    { action: 'geoip-downloader', type: 'persistent' },
    { action: 'indices:data/write/bulk', type: 'transport' },
  ]), 2);
});

test('rejections and trips are also broken down by pool and breaker, and bulk is unknown where there is no bulk pool', () => {
  const mk = (rej, trips) => ({ nodes: { a: {
    thread_pool: { search: { rejected: rej[0], queue: 0 }, write: { rejected: rej[1], queue: 0 } },
    breakers: { parent: { tripped: trips[0] }, request: { tripped: trips[1] }, fielddata: { tripped: trips[2] }, inflight_requests: { tripped: trips[3] } } } } });
  const r = R.ratesBetween(R.readingOf(mk([1, 2], [0, 1, 0, 0]), 0), R.readingOf(mk([4, 2], [1, 3, 0, 5]), 10000));
  assert.deepEqual(r.rejectedBy, { search: 3, write: 0, bulk: null });
  assert.equal(r.rejected, 3);
  assert.deepEqual(r.tripsBy, { parent: 1, request: 2, fielddata: 0 });
  assert.equal(r.breakerTrips, 8, 'every breaker counts in the total, the ones not broken out too');
});

test('pressureState: rejected work, a breaker trip or a queue standing for two polls is pressure; otherwise none; unmeasured is unknown', () => {
  const q = (sq, wq) => ({ nodes: { a: { thread_pool: { search: { rejected: 0, queue: sq }, write: { rejected: 0, queue: wq } }, breakers: { parent: { tripped: 0 } } } } });
  const calm = R.ratesBetween(R.readingOf(q(0, 0), 0), R.readingOf(q(0, 0), 10000));
  assert.deepEqual(R.pressureState(calm), { state: 'none', why: [], missing: [] });
  const burst = R.ratesBetween(R.readingOf(q(0, 0), 0), R.readingOf(q(3, 0), 10000));
  assert.equal(burst.queueSustained, false);
  assert.equal(R.pressureState(burst).state, 'none', 'one reading with a queue is a moment, not pressure');
  const standing = R.ratesBetween(R.readingOf(q(0, 2), 0), R.readingOf(q(0, 1), 10000));
  assert.equal(standing.queueSustained, true);
  assert.deepEqual(R.pressureState(standing), { state: 'pressure', why: ['a queue above zero for two polls'], missing: [] });
  assert.equal(R.pressureState({ ...calm, rejected: 2 }).state, 'pressure');
  assert.deepEqual(R.pressureState({ ...calm, breakerTrips: 1 }).why, ['1 breaker trip']);
  assert.deepEqual(R.pressureState(R.ratesBetween(null, R.readingOf(q(5, 5), 0))), { state: 'unknown', why: [], missing: [] });
  assert.equal(R.pressureState(null).state, 'unknown');
});

test('a figure that was not measured is never "No pressure"', () => {
  const base = { measured: true, rejected: 0, breakerTrips: 0, searchQueue: 0, writeQueue: 0, queueSustained: false };
  assert.equal(R.pressureState(base).state, 'none');
  for (const k of ['rejected', 'breakerTrips', 'searchQueue', 'writeQueue']) {
    const p = R.pressureState({ ...base, [k]: null });
    assert.equal(p.state, 'unknown', k);
    assert.equal(p.missing.length, 1);
  }
  assert.equal(R.pressureState({ ...base, rejected: 3, breakerTrips: null }).state, 'pressure', 'what was measured still counts');
  // A restart: the counters went back, so nothing was measured over that interval.
  const a = R.readingOf(answer({ rej: 5, trips: 2 }), 0), b = R.readingOf(answer({ rej: 1, trips: 0 }), 10000);
  assert.equal(R.pressureState(R.ratesBetween(a, b)).state, 'unknown');
});

test('an old pair, or a pair read from different nodes, is not a measurement', () => {
  const a = R.readingOf(answer({ q: 10 }), 0), b = R.readingOf(answer({ q: 40, sq: 2 }), 10000);
  assert.equal(R.ratesBetween(a, b, 20000).measured, true);
  const old = R.ratesBetween(a, b, 10000 + R.READING_MAX_AGE_MS + 1);
  assert.deepEqual([old.measured, old.searchQueue], [false, null]);
  assert.match(old.why, /the last reading is .* old/);
  // Two polls further apart than READING_MAX_AGE_MS: an average over the gap, not a rate now.
  const far = R.readingOf(answer({ q: 400, sq: 2 }), 10000 + R.READING_MAX_AGE_MS + 1);
  const gap = R.ratesBetween(a, far, far.at + 1000);
  assert.deepEqual([gap.measured, gap.searchPerSec, gap.searchQueue], [false, null, 6], 'no rate across the gap; the queue read now is still shown');
  assert.match(gap.why, /the two polls are .* apart/);
  const one = { nodes: { a: answer({ q: 40 }).nodes.a } };
  assert.match(R.ratesBetween(R.readingOf(one, 0), b, 20000).why, /nodes that answered changed/);
});

/*
 * 0.3.109: the rate read is an Interactive GET the core answers from its read cache inside the
 * duplicate-request gap (`cached`, `ageMs`). A copy is stamped with when the cluster gave the
 * reading it copies, so it is never a second reading ("0/s", a measured "No pressure"), and the
 * first true rate is divided by the true time between the two readings.
 */
const ES = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/es.js')).href);
/** The pill's state for a cluster's held readings. */
const pressureOf = (id, now) => R.pressureState(R.nodeRates(id, now)).state;

test('answeredAt: now for an answer read now, now − ageMs for the core\'s copy', () => {
  assert.equal(ES.answeredAt({ ok: true }, 50000), 50000);
  assert.equal(ES.answeredAt({ ok: true, cached: true, ageMs: 9500 }, 50000), 40500);
  assert.equal(ES.answeredAt({ ok: true, cached: true }, 50000), 50000, 'no age said: now');
  assert.equal(ES.answeredAt(null, 50000), 50000);
});

test('takeReading: a copy from the core\'s cache is no second reading, whichever side of the first it lands', async () => {
  // A stand-in client: each call hands back the next of the answers given, as EsClient.nodesRates does.
  const client = (...replies) => ({ nodesRates: async () => replies.shift() });
  const first = answer({ q: 10, rej: 0 });
  const cl = client(
    { json: first, at: 100000, cached: false },
    // The core's copy of that reading, ten seconds on: its time is the first's, give or take the
    // few ms a reply takes to come back — before it, equal, or just after.
    { json: first, at: 99997, cached: true },
    { json: first, at: 100000, cached: true },
    { json: first, at: 100004, cached: true },
    // Past the gap: a true second reading, 61.5 s after the first.
    { json: answer({ q: 133, rej: 0 }), at: 161500, cached: false },
  );
  assert.deepEqual(await R.takeReading('cache1', cl), { at: 100000, cached: false, count: 1 });
  for (let i = 0; i < 3; i += 1) {
    const got = await R.takeReading('cache1', cl);
    assert.equal(got.count, 1, `copy ${i + 1}: held as a second reading`);
    assert.equal(R.nodeRates('cache1', 110000).measured, false, `copy ${i + 1}: a copy measured the rates`);
    assert.equal(pressureOf('cache1', 110000), 'unknown', `copy ${i + 1}: a copy said "No pressure"`);
  }
  const second = await R.takeReading('cache1', cl);
  assert.equal(second.count, 2);
  const r = R.nodeRates('cache1', 162000);
  assert.equal(r.measured, true);
  assert.ok(Math.abs(r.sinceMs - 61500) <= 4, `the rate is over the true time between the readings (${r.sinceMs} ms)`);
  assert.ok(Math.abs(r.searchPerSec - (123 * 3) / 61.5) < 0.01, `searches a second: ${r.searchPerSec}`);
});

test('nextReadingAt: the core\'s gap after the reading held, and a little; 0 with none', () => {
  assert.equal(R.nextReadingAt('never-read', 60000), 0);
  R.recordReading('gap1', answer({ q: 1 }), 5000);
  assert.equal(R.nextReadingAt('gap1', 60000), 5000 + 60000 + R.GAP_MARGIN_MS);
  assert.equal(R.nextReadingAt('gap1', 600000), 5000 + 600000 + R.GAP_MARGIN_MS);
});

test('under a minimum gap longer than six minutes, two readings a gap apart are still a rate now', () => {
  assert.equal(R.readingWindowMs(60000), R.READING_MAX_AGE_MS, 'the shipped 60 s gap: six minutes, as before');
  assert.equal(R.readingWindowMs(600000), 660000, 'a 600 s gap: the gap and a minute');
  const a = R.readingOf(answer({ q: 10 }), 0), b = R.readingOf(answer({ q: 70 }), 601500);
  assert.equal(R.ratesBetween(a, b, 602000).measured, false, 'the six-minute window alone never measures under a 600 s gap');
  const r = R.ratesBetween(a, b, 602000, R.readingWindowMs(600000));
  assert.equal(r.measured, true);
  assert.equal(r.sinceMs, 601500);
});
