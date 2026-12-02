/**
 * Snapshots › Repositories › Backup disk (0.3.104): every figure on the card, from one place
 * (core/backup-disk.js over core/volume.js repoBytesOf), and the server's measurements seeding
 * the browser's cache (core/repo-size.js). Unknown is never 0: a part sum is "at least", and
 * free, used % and "lasts" stay blank until the size and the capacity are both known.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { JSDOM } = await import('jsdom');
const dom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'http://localhost/' });
for (const k of ['window', 'document', 'Node', 'Element', 'HTMLElement', 'Event', 'CustomEvent', 'customElements', 'localStorage', 'navigator']) {
  try { globalThis[k] = k === 'window' ? dom.window : dom.window[k]; } catch (_) { /* read-only in this Node */ }
}
const at = (p) => import(pathToFileURL(path.join(ROOT, p)).href);
const B = await at('ui/js/core/backup-disk.js');
const VOL = await at('ui/js/core/volume.js');
const RS = await at('ui/js/core/repo-size.js');

const DAY = 86400000;
const GiB = 1024 ** 3;
const NOW = Date.UTC(2026, 11, 2, 12);
const LINES = { warning: NaN, high: 80, critical: 90 };

/** One fs repository with a snapshot a day for `days` days, newest first; `extra` rows go on top. */
function dataOf({ days = 10, repo = 'daily', type = 'fs', extra = [], more = {} } = {}) {
  const rows = [...extra, ...Array.from({ length: days }, (_, i) => ({ id: `s${i}`, status: 'SUCCESS', start: NOW - i * DAY - 3600000 }))];
  return { reposRead: true, repos: [{ name: repo, type, location: '/mnt/backup' }], snapshots: { [repo]: rows },
    snapshotTotals: { [repo]: { whole: true } }, ...more };
}
const sizesFor = (d, bytesOf = () => GiB, repo = 'daily') => new Map(d.snapshots[repo]
  .filter((s) => s.status !== 'IN_PROGRESS').map((s, i) => [`${repo}/${s.id}`, bytesOf(s, i)]));

test('the size is the sum of each finished snapshot\'s added bytes, and only when every one is measured', () => {
  const d = dataOf({ days: 3, extra: [{ id: 'run', status: 'IN_PROGRESS', start: NOW }] });
  const all = sizesFor(d, (_, i) => (i + 1) * 100);
  const m = VOL.repoBytesOf(d, all);
  assert.deepEqual([m.total, m.counted, m.of, m.running], [600, 3, 3, 1], 'the running snapshot is neither asked nor counted');
  const part = VOL.repoBytesOf(d, new Map([['daily/s0', 100]]));
  assert.deepEqual([part.total, part.atLeast, part.counted, part.of], [null, 100, 1, 3], 'a part sum is "at least", never the size');
  assert.equal(VOL.repoMeasureText(part, (n) => `${n} B`), 'measured 1 of 3 snapshots: at least 100 B · 1 snapshot running, not counted');
  assert.equal(VOL.repoBytesOf(d, new Map(), new Set(['daily/s1'])).failed, 1);
  // One repository on its own, as the Repositories table's Size column and the Clusters page read it.
  const two = { ...d, repos: [...d.repos, { name: 'other', type: 'fs' }], snapshots: { ...d.snapshots, other: [{ id: 'o1', status: 'SUCCESS', start: NOW }] },
    snapshotTotals: { ...d.snapshotTotals, other: { whole: true } } };
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'daily' }).total, 600);
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'other' }).total, null, 'o1 not measured');
  assert.equal(VOL.repoBytesOf(two, all).total, null, 'all repositories together: o1 missing');
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'gone' }).total, null, 'a repository not in the list is not 0');
  assert.equal(VOL.repoBytesOf({ ...d, snapshots: {} }, all, undefined, { only: 'daily' }).total, null, 'not listed: not known');
  assert.equal(VOL.repoBytesOf({ ...d, snapshotTotals: { daily: { total: 9 } } }, all).total, null, 'a cut listing is not the whole');
});

test('free, used % and the level follow the capacity; over it, nothing is free', () => {
  const d = dataOf({ days: 10 });
  const sizes = sizesFor(d, () => 100 * GiB);
  const f = B.backupDisk({ data: d, sizes, capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.equal(f.state, 'full');
  assert.equal(f.size, 1000 * GiB);
  assert.equal(f.free, 250 * GiB);
  assert.equal(f.usedPct, 80);
  assert.equal(f.level, 'high');
  assert.equal(B.levelClass(f.level), 'low', 'High is amber, as on the node disk');
  const crit = B.backupDisk({ data: d, sizes, capacity: 1100 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([crit.level, B.levelClass(crit.level)], ['critical', 'high'], 'Critical is red');
  const ok = B.backupDisk({ data: d, sizes, capacity: 2000 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([ok.usedPct, ok.level, B.levelClass(ok.level)], [50, null, 'ok']);
  const over = B.backupDisk({ data: d, sizes, capacity: 900 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([over.free, over.lasts], [-100 * GiB, 0], 'over the capacity: no free space, lasts 0');
  assert.equal(B.capacityBytes({ backupCapacity: '2.5TB' }), 2.5 * 1024 * GiB);
  assert.equal(B.capacityBytes({ backupCapacity: '' }), null);
  assert.equal(B.capacityBytes({ backupCapacity: 'lots' }), null);
});

test('added in the last 7 days counts successful snapshots only, and its rate needs 7 days of them', () => {
  const d = dataOf({ days: 10, extra: [{ id: 'p', status: 'PARTIAL', start: NOW - DAY }, { id: 'run', status: 'IN_PROGRESS', start: NOW }] });
  const sizes = sizesFor(d, () => 2 * GiB);
  const a = B.addedLastDays(d, sizes, NOW);
  assert.deepEqual([a.snapshots, a.bytes, a.perDay], [7, 14 * GiB, 2 * GiB], 's0–s6 are in the last 7 days; the PARTIAL one is not');
  const young = B.addedLastDays(dataOf({ days: 3 }), sizesFor(dataOf({ days: 3 })), NOW);
  assert.equal(young.perDay, null, 'three days of snapshots: no daily rate');
  assert.match(young.why, /less than 7 days/);
  const gap = new Map(sizes); gap.delete('daily/s2');
  const g = B.addedLastDays(d, gap, NOW);
  assert.deepEqual([g.bytes, g.perDay, g.measured, g.snapshots], [null, null, 6, 7], 'one unmeasured: not known, not a smaller number');
  const unlisted = B.addedLastDays({ ...d, snapshots: {} }, sizes, NOW);
  assert.equal(unlisted.bytes, null);
  const old = { reposRead: true, repos: [{ name: 'daily', type: 'fs' }], snapshots: { daily: [{ id: 'old', status: 'SUCCESS', start: NOW - 30 * DAY }] },
    snapshotTotals: { daily: { whole: true } } };
  const quiet = B.addedLastDays(old, new Map([['daily/old', GiB]]), NOW);
  assert.deepEqual([quiet.bytes, quiet.perDay], [0, 0], 'nothing in the last 7 days of a month-old repository: 0 a day, measured');
});

test('"lasts" is free over the rate, and blank when either is not known or nothing is added', () => {
  assert.equal(B.lastsDays(100, 7), 14);
  assert.equal(B.lastsDays(0, 7), 0);
  assert.equal(B.lastsDays(-5, 7), 0);
  assert.equal(B.lastsDays(100, 0), null, 'nothing added: no estimate, not "forever"');
  assert.equal(B.lastsDays(100, null), null);
  assert.equal(B.lastsDays(null, 7), null);
  const d = dataOf({ days: 10 });
  const f = B.backupDisk({ data: d, sizes: sizesFor(d, () => 10 * GiB), capacity: 170 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([f.free, f.added.perDay, f.lasts], [70 * GiB, 10 * GiB, 7]);
});

test('the states the card can be in: unread, none, not measured, part, no capacity, object storage', () => {
  const d = dataOf({ days: 4 });
  const st = (o) => B.backupDisk({ lines: LINES, now: NOW, ...o }).state;
  assert.equal(st({ data: { reposRead: false, repos: [] }, sizes: new Map() }), 'unread');
  assert.equal(st({ data: { reposRead: true, repos: [] }, sizes: new Map() }), 'none');
  assert.equal(st({ data: d, sizes: new Map(), capacity: GiB }), 'notMeasured');
  const part = B.backupDisk({ data: d, sizes: new Map([['daily/s0', 5]]), capacity: 10 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([part.state, part.size, part.atLeast, part.free, part.usedPct, part.lasts], ['part', null, 5, null, null, null],
    'measured in part: at least, and free / used / lasts blank');
  const sizes = sizesFor(d);
  const none = B.backupDisk({ data: d, sizes, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([none.state, none.size, none.free, none.usedPct, none.level, none.lasts], ['noCapacity', 4 * GiB, null, null, null, null]);
  const s3 = dataOf({ days: 4, type: 's3' });
  const obj = B.backupDisk({ data: s3, sizes, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([obj.state, obj.objectOnly, obj.usedPct], ['object', true, null], 'object storage: no bar without a capacity');
  assert.equal(B.backupDisk({ data: s3, sizes, capacity: 8 * GiB, lines: LINES, now: NOW }).state, 'full', 'a quota set: the bar is drawn');
  assert.ok(B.objectStorage({ type: 'GCS' }) && B.objectStorage({ type: 'azure' }) && !B.objectStorage({ type: 'fs' }) && !B.objectStorage(null));
});

test('when the figure is from and when the next background one is due, said as it is', () => {
  assert.equal(B.whenText({ measuredAt: NOW - 3 * DAY, nextDueAt: NOW + 2 * DAY }, NOW), 'measured 3 days ago · next in 2 days');
  assert.equal(B.whenText({ measuredAt: NOW - 5 * 60000, nextDueAt: NOW + 5 * DAY - 300000 }, NOW), 'measured 5 min ago · next in 5 days');
  assert.equal(B.whenText({ measuredAt: null, nextDueAt: NOW + 3 * 3600000 }, NOW), 'not measured yet · next in 3 h');
  assert.equal(B.whenText({ measuredAt: NOW - DAY, running: true }, NOW), 'measured 1 day ago · measuring now');
  assert.equal(B.whenText({ measuredAt: NOW - 6 * DAY, nextDueAt: NOW - 1000 }, NOW), 'measured 6 days ago · next due now');
  assert.equal(B.whenText({ measuredAt: NOW - DAY, nextDueAt: null }, NOW), 'measured 1 day ago', 'no background run (paused, switched off): no date made up');
  assert.equal(RS.EVERY_DAYS, 5);
});

test('the server\'s measurements seed the browser cache, keyed as it keys them, and win over its own', () => {
  const store = { repos: {
    daily: { type: 'fs', where: '/mnt', snapshots: {
      s0: { incremental: 100, total: 1000, measuredAt: NOW },
      s1: { incremental: null, total: null, error: 'timed out' },
      s2: { incremental: 0, total: 50 } } },
    'a/b': { snapshots: { 'x y': { incremental: 7, total: 9 } } } } };
  const s = RS.sizesFrom(store);
  assert.deepEqual([...s.inc], [['daily/s0', 100], ['daily/s2', 0], ['a/b/x y', 7]], 'a measured 0 is kept; a failed one is not 0');
  assert.deepEqual([...s.total], [['daily/s0', 1000], ['daily/s2', 50], ['a/b/x y', 9]]);
  assert.deepEqual([...s.failed], [['daily/s1', 'timed out']]);
  const map = new Map([['daily/s0', 99], ['daily/old', 5]]);
  assert.equal(RS.seedSizes(map, store), 3);
  assert.deepEqual([...map].sort(), [['a/b/x y', 7], ['daily/old', 5], ['daily/s0', 100], ['daily/s2', 0]]);
  assert.equal(RS.seedSizes(map, store), 0, 'seeding twice changes nothing');
  assert.equal(RS.seedSizes(map, null), 0);
  assert.match(RS.repoSizeError({ ok: false, kind: 'bad_message' }), /older than this page/);
  assert.match(RS.repoSizeError({ ok: false, kind: 'rate_limited', message: 'once a minute' }), /once a minute/);
});
