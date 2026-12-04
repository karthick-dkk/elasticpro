/**
 * core/repo-proof.js: the per-shard bound of a repository's size, the evidence of files from a
 * snapshot no longer kept, and the SLM schedule check (owner 2026-12-04: "exact only when
 * proven"). repoBytesOf (core/volume.js) is the one caller; backup-disk.test.mjs runs both
 * against a model repository.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const P = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/repo-proof.js')).href);

const MIN = 60000, HOUR = 60 * MIN, DAY = 24 * HOUR;
const T = Date.UTC(2026, 10, 2);   // a Monday, 00:00 UTC

test('the per-shard bound: the base total, then the larger of before + added and the snapshot\'s own total', () => {
  const s = (id, fig) => ({ id, fig });
  const chain = [s('a', { x: [10, 100, 5, 50] }), s('b', { x: [20, 110, 0, 50] }), s('c', { x: [30, 60, 10, 60] })];
  const r = P.shardChain(chain, (k) => k.fig);
  // x#0: 100 → max(120, 110) = 120 → max(150, 60) = 150; x#1: 50 → 50 → max(60, 60) = 60.
  assert.deepEqual([r.bound, r.deleted, r.series, r.missing, r.none], [210, [], [], 0, 0]);
  // Not measured per shard yet (undefined) or measured with none (null): no bound, said apart.
  assert.deepEqual(P.shardChain(chain, (k) => (k.id === 'b' ? undefined : k.fig)), { bound: null, deleted: [], series: [], missing: 1, none: 0 });
  assert.deepEqual(P.shardChain(chain, (k) => (k.id === 'b' ? null : k.fig)), { bound: null, deleted: [], series: [], missing: 0, none: 1 });
});

test('evidence: a snapshot reusing more than the kept ones before it hold; a new index with old files', () => {
  const a = { id: 'a', fig: { x: [100, 100] } };
  const b = { id: 'b', fig: { x: [0, 150] } };        // reuses 150 where only 100 is held: a deleted one wrote 50
  const r = P.shardChain([a, b], (k) => k.fig);
  assert.deepEqual([r.deleted.map((d) => [d.before.id, d.after.id]), r.series, r.bound], [[['a', 'b']], [], 150]);
  const c = { id: 'c', fig: { x: [0, 100], y: [5, 40] } };   // y is new to the chain, yet only 5 of its 40 was uploaded
  const q = P.shardChain([a, c], (k) => k.fig);
  assert.deepEqual([q.deleted, q.series.map((x) => x.after.id), q.bound], [[], ['c'], 140]);
  // A new index whose files are all new: no evidence.
  assert.deepEqual(P.shardChain([a, { id: 'd', fig: { x: [0, 100], y: [40, 40] } }], (k) => k.fig).series, []);
});

test('the per-shard figures of a _status answer: finished shards only, by number', () => {
  const st = (i, t) => ({ incremental: { size_in_bytes: i }, total: { size_in_bytes: t } });
  const one = { indices: {
    logs: { shards: { 1: { stage: 'DONE', stats: st(3, 30) }, 0: { stage: 'DONE', stats: st(1, 10) } } },
    bad: { shards: { 0: { stage: 'FAILURE', stats: st(9, 90) }, 2: { stage: 'DONE', stats: st(2, 20) } } } } };
  assert.deepEqual(P.shardFigures(one), { logs: [1, 10, 3, 30], bad: [0, 0, 0, 0, 2, 20] }, 'a failed shard is 0, 0: what it uploaded may be referenced by nothing');
  assert.equal(P.shardFigures({}), null);
  assert.equal(P.shardFigures({ indices: { odd: { shards: { 4000000000: { stage: 'DONE', stats: st(1, 1) } } } } }), null, 'past MAX_SHARDS: none kept, nothing that size built');
  assert.equal(P.shardFigures(null), null);
});

test('SLM schedules read: Quartz cron in UTC and intervals; what this reading cannot follow is null', () => {
  const c = P.readSchedule('0 30 1 * * ?');
  assert.deepEqual([[...c.min], [...c.hour], c.dom, c.dow], [[30], [1], null, null]);
  assert.deepEqual([...P.readSchedule('0 0 */6 ? * MON-FRI').hour], [0, 6, 12, 18]);
  assert.deepEqual([...P.readSchedule('0 0 2 ? * MON-FRI').dow], [2, 3, 4, 5, 6], 'Quartz numbers Sunday 1');
  assert.deepEqual([...P.readSchedule('0 0 2 1,15 JAN,JUL ?').month], [1, 7]);
  assert.deepEqual(P.readSchedule('30m'), { every: 30 * MIN });
  for (const t of ['', 'nonsense', '0 0 2 L * ?', '0 0 2 ? * 6#3', '0 0 2 15W * ?', '0 61 * * * ?', '0 0 * *']) {
    assert.equal(P.readSchedule(t), null, t);
  }
});

test('a schedule is complete when every run from the base on has a snapshot that started near it', () => {
  const daily = '0 30 1 * * ?';
  const runs = Array.from({ length: 6 }, (_, i) => T + i * DAY + 90 * MIN + 4000);   // 01:30:04 each day
  assert.deepEqual(P.scheduleComplete(daily, runs, runs[0], runs[5]), { ok: true });
  // The third day's run deleted.
  const gap = runs.filter((_, i) => i !== 2);
  assert.deepEqual(P.scheduleComplete(daily, gap, runs[0], runs[5]), { ok: false, missing: T + 2 * DAY + 90 * MIN });
  // A run that started late (a busy cluster) still counts; one hours late does not.
  const late = [...gap, T + 2 * DAY + 90 * MIN + 20 * MIN];
  assert.deepEqual(P.scheduleComplete(daily, late, runs[0], runs[5]), { ok: true });
  assert.equal(P.scheduleComplete(daily, [...gap, T + 2 * DAY + 5 * HOUR], runs[0], runs[5]).ok, false);
  // Weekdays only: the weekend has no run to miss.
  const week = '0 0 3 ? * MON-FRI';
  const days = [0, 1, 2, 3, 4, 7].map((d) => T + d * DAY + 3 * HOUR + 1000);
  assert.deepEqual(P.scheduleComplete(week, days, days[0], days[5]), { ok: true });
  // An interval: no gap longer than one and a half times it.
  const iv = [0, 1, 2, 3].map((h) => T + h * HOUR);
  assert.deepEqual(P.scheduleComplete('1h', iv, iv[0], iv[3]), { ok: true });
  assert.equal(P.scheduleComplete('1h', [iv[0], iv[1], iv[3]], iv[0], iv[3]).ok, false);
  assert.equal(P.scheduleComplete('0 0 2 L * ?', iv, iv[0], iv[3]).ok, null);
  assert.equal(P.scheduleComplete('0 * * * * ?', [T], T, T + 400 * DAY).ok, null, 'too many runs to check: not known, not complete');
});

test('the SLM check: runs of a known, unchanged policy, none missing; by hand, gone, changed or unreadable is "at least"', () => {
  const pol = (over = {}) => ({ id: 'nightly', policy: { schedule: '0 30 1 * * ?' }, modified_date_millis: T - DAY, ...over });
  const snap = (d, policy = 'nightly') => ({ id: `n${d}`, start: T + d * DAY + 90 * MIN + 4000, policy });
  const base = snap(0), after = [1, 2, 3].map((d) => snap(d));
  assert.deepEqual(P.slmComplete(base, after, [pol()]), { ok: true, manual: 0, why: [] });
  assert.deepEqual(P.slmComplete(base, [], []), { ok: true, manual: 0, why: [] }, 'nothing after the base: nothing to check');
  const missing = P.slmComplete(base, [after[0], after[2]], [pol()]);
  assert.equal(missing.ok, false);
  assert.match(missing.why[0], /^policy nightly's run of 2026-11-04 01:30 UTC is not kept \(between n1 and n3\)/);
  const hand = P.slmComplete(base, [...after, { id: 'h', start: T + 3 * DAY + 5 * HOUR, policy: null }], [pol()]);
  assert.deepEqual([hand.ok, hand.manual], [false, 1]);
  assert.match(hand.why[0], /a snapshot taken by hand after the oldest kept one cannot be checked/);
  assert.match(P.slmComplete(base, after, []).why[0], /policy nightly is gone/);
  assert.match(P.slmComplete(base, after, [pol({ modified_date_millis: T + DAY })]).why[0], /policy nightly was changed since the oldest kept snapshot/);
  assert.match(P.slmComplete(base, after, [pol({ modified_date_millis: undefined })]).why[0], /was not dated/);
  assert.match(P.slmComplete(base, after, [pol({ policy: { schedule: '0 30 1 L * ?' } })]).why[0], /cannot be read here/);
  // The base taken by another policy: the later policy's runs are checked from the base on.
  const other = P.slmComplete(snap(0, 'weekly'), after, [pol()]);
  assert.equal(other.ok, true);
});
