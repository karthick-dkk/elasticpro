/**
 * Snapshots › Repositories › Backup disk (0.3.104): every figure on the card, from one place
 * (core/backup-disk.js over core/volume.js repoSizeOf). The size itself is the core's
 * (crates/elasticpro-core/src/repo_size.rs size_of, its own tests): measured only when a person
 * presses Measure, kept with when and by whom; the page only shows it. Unknown is never 0: a size
 * that is only "at least" leaves free "at most" (and its days at the current rate), and used % blank.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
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
function dataOf({ days = 10, repo = 'daily', type = 'fs', extra = [] } = {}) {
  const rows = [...extra, ...Array.from({ length: days }, (_, i) => ({ id: `s${i}`, status: 'SUCCESS', start: NOW - i * DAY - 3600000 }))];
  return { reposRead: true, repos: [{ name: repo, type, location: '/mnt/backup' }], snapshots: { [repo]: rows },
    snapshotTotals: { [repo]: { whole: true } } };
}

/**
 * A REPO_SIZE_GET answer: the core's figure (`size`, REPO_SIZE_DEF) and each listed snapshot's
 * incremental bytes (`incOf(row)`) for the "added in the last 7 days".
 */
function storeOf(d, { bytes = null, atLeast = null, why = [], again = false, at = NOW - DAY, by = 'ann', incOf = () => GiB, repo = 'daily', def = VOL.REPO_SIZE_DEF } = {}) {
  const snapshots = Object.fromEntries(d.snapshots[repo].filter((s) => s.status !== 'IN_PROGRESS')
    .map((s) => [s.id, { incremental: incOf(s), total: null, measuredAt: at }]));
  const fig = { bytes, atLeast, why, of: snapshots.length, counted: Object.keys(snapshots).length, failed: 0, more: 0, inProgress: 0, again };
  return { ok: true, measuredAt: at, size: { def, at, by, ...fig, unlisted: [], repos: { [repo]: { ...fig, perShard: true, sameAs: null } } },
    repos: { [repo]: { snapshots } } };
}

test('the figure is the core\'s, shown as it is: whole, "at least" with why, or not measured yet', () => {
  const d = dataOf({ days: 3 });
  const whole = VOL.repoSizeOf(storeOf(d, { bytes: 1500 }));
  assert.deepEqual([whole.total, whole.atLeast, whole.measured, whole.by, whole.at], [1500, null, true, 'ann', NOW - DAY]);
  assert.equal(VOL.repoMeasureText(whole, String), '', 'a whole figure needs no words');
  const low = VOL.repoSizeOf(storeOf(d, { atLeast: 900, why: ['a shard did not finish'] }));
  assert.deepEqual([low.total, low.atLeast], [null, 900]);
  assert.equal(VOL.repoMeasureText(low, String), 'at least 900 · a shard did not finish');
  assert.equal(VOL.repoMeasureLeft(low), false, 'what measuring cannot change does not send anyone to Measure');
  assert.equal(VOL.repoMeasureLeft(VOL.repoSizeOf(storeOf(d, { atLeast: 900, why: ['1 snapshot not measured'], again: true }))), true);
  // 0.3.108: a Measure that read none of 23 is measured — "nothing could be read", not "not measured" under "measured 1 min ago".
  const darkStore = storeOf(d, { why: ['0 of 23 snapshots measured (23 could not be read)'], again: true });
  Object.assign(darkStore.size, { counted: 0, of: 23, failed: 23 });
  const dark = VOL.repoSizeOf(darkStore);
  assert.equal(dark.measured, true);
  assert.equal(VOL.repoNoFigureText(dark), 'measured: nothing could be read');
  assert.equal(VOL.repoNoFigureText(dark, { short: true }), 'nothing read', 'Play: the same rule, short enough for a TV cell');
  assert.equal(VOL.repoNoFigureText(VOL.repoSizeOf(null), { short: true }), 'not measured');
  assert.equal(VOL.repoMeasureText(dark, String), 'measured: nothing could be read · 0 of 23 snapshots measured (23 could not be read)');
  assert.equal(VOL.repoNoFigureText(VOL.repoSizeOf(null)), 'not measured');
  // 0.3.109: Reports › Capacity's "Backup space used" (and its CSV, Every parameter) says the same,
  // through volumeReport — not "not measured yet: press Measure" after a Measure that read nothing.
  const used = VOL.SHEET_COLUMNS.find((c) => c.label === 'Backup space used');
  const cluster = { id: 'c', name: 'c' };
  const darkRow = VOL.volumeReport(cluster, {}, [], null, { repoAtLeast: null, repoWhy: VOL.repoMeasureText(dark, String), repoMeasure: dark });
  assert.equal(darkRow.repoNoFigure, 'measured: nothing could be read');
  assert.equal(used.get(darkRow), null, 'no figure: the column is blank, never 0');
  assert.equal(used.note(darkRow), 'measured: nothing could be read · 0 of 23 snapshots measured (23 could not be read)', 'said once, as the Backup disk card says it');
  const neverRow = VOL.volumeReport(cluster, {}, [], null, { repoAtLeast: null, repoWhy: '', repoMeasure: null });
  assert.equal(neverRow.repoNoFigure, null);
  assert.match(used.note(neverRow), /^not measured yet: press Measure/);
  const plain = VOL.volumeReport(cluster, {}, [], null);
  assert.deepEqual([plain.repoNoFigure, plain.repoWhy], [null, ''], 'a caller with no opts (the Zabbix feed, Play) reads as before');
  for (const store of [null, { ok: true }, { ok: true, size: null }, storeOf(d, { bytes: 5, def: 2 }), storeOf(d, { bytes: 5, def: 3 })]) {
    const m = VOL.repoSizeOf(store);
    assert.deepEqual([m.total, m.atLeast, m.measured], [null, null, false], 'no figure, or one of an older definition: not measured');
    assert.equal(VOL.repoMeasureText(m, String), 'not measured yet: press Measure');
    assert.equal(VOL.repoMeasureLeft(m), true);
  }
  // One repository of the cluster: its own figure, and the one it shares a place with.
  const two = storeOf(d, { bytes: 1500 });
  two.size.repos.twin = { bytes: null, atLeast: null, why: [], counted: 0, of: 0, sameAs: 'daily' };
  assert.equal(VOL.repoSizeOf(two, 'daily').total, 1500);
  assert.equal(VOL.repoSizeOf(two, 'twin').sameAs, 'daily');
  const gone = VOL.repoSizeOf(two, 'gone');
  assert.deepEqual([gone.total, gone.measured, gone.by], [null, false, 'ann'], 'a repository the figure does not have: not measured, never 0');
});

test('the definition and the ⓘ: space used by the kept snapshots, nothing about schedules or "exact"', () => {
  assert.equal(VOL.REPO_SIZE_DEF, 4);
  assert.equal(VOL.REPO_SIZE_DEFINITION, "space used by the kept snapshots, worked out from Elasticsearch's snapshot statistics for the kept snapshots");
  assert.ok(VOL.REPO_SIZE_INFO.includes(VOL.REPO_SIZE_DEFINITION));
  // The one limit, said wherever the figure is explained (and in the handbook, word for word).
  assert.equal(VOL.REPO_SIZE_LIMIT, 'After a snapshot in the middle was deleted before any Measure had listed it (before the first Measure, '
    + 'or taken and deleted between two), or an index was deleted and created again under the same name, the figure can be short without a sign.');
  assert.ok(VOL.REPO_SIZE_INFO.endsWith(VOL.REPO_SIZE_LIMIT));
  const handbook = fs.readFileSync(path.join(ROOT, 'docs', 'HANDBOOK.md'), 'utf8').replace(/\s+/g, ' ');
  assert.ok(handbook.includes(VOL.REPO_SIZE_LIMIT), 'the handbook says the limit in the same words');
  assert.ok(handbook.includes(VOL.REPO_SIZE_DEFINITION), 'and the definition');
  assert.ok(!VOL.REPO_SIZE_INFO.includes('even an "exact" size is that much short'));
  assert.doesNotMatch(VOL.REPO_SIZE_INFO, /SLM schedule|proven|every \d+ days/);
  assert.match(VOL.REPO_SIZE_INFO, /Measured only when someone presses Measure/);
});

test('when it was measured and by whom, said as it is', () => {
  const d = dataOf({ days: 3 });
  assert.equal(VOL.repoMeasuredText(VOL.repoSizeOf(storeOf(d, { bytes: 1, at: NOW - 3 * DAY })), NOW), 'measured 3 days ago by ann');
  assert.equal(VOL.repoMeasuredText(VOL.repoSizeOf(storeOf(d, { bytes: 1, at: NOW - 5 * 60000, by: null })), NOW), 'measured 5 min ago');
  assert.equal(VOL.repoMeasuredText(VOL.repoSizeOf(null), NOW), 'not measured yet');
  const s = storeOf(d, { bytes: 1, at: NOW - DAY });
  assert.equal(B.whenText(s, NOW), 'measured 1 day ago by ann');
  assert.equal(B.whenText({ ...s, running: true }, NOW), 'measured 1 day ago by ann · measuring now');
  assert.equal(B.whenText({ ...s, queued: true }, NOW), 'measured 1 day ago by ann · queued: measured when the cluster before it is done');
  assert.equal(B.whenText(null, NOW), 'not measured yet', 'no background run is promised: nothing measures on a timer');
  assert.equal(RS.EVERY_DAYS, undefined, 'no timer');
});

test('free, used % and the level follow the capacity; over it, nothing is free', () => {
  const d = dataOf({ days: 10 });
  const store = storeOf(d, { bytes: 1000 * GiB, incOf: () => 100 * GiB });
  const f = B.backupDisk({ data: d, store, capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([f.state, f.size, f.free, f.usedPct, f.level], ['full', 1000 * GiB, 250 * GiB, 80, 'high']);
  assert.equal(B.levelClass(f.level), 'red', 'High is red, as on the node disk (alert-tuning.js DISK_TONE)');
  const crit = B.backupDisk({ data: d, store, capacity: 1100 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([crit.level, B.levelClass(crit.level)], ['critical', 'darkred'], 'Critical is dark red');
  const ok = B.backupDisk({ data: d, store, capacity: 2000 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([ok.usedPct, ok.level, B.levelClass(ok.level)], [50, null, 'green']);
  const over = B.backupDisk({ data: d, store, capacity: 900 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([over.free, over.lasts], [-100 * GiB, 0], 'over the capacity: no free space, lasts 0');
  assert.equal(B.capacityBytes({ backupCapacity: '2.5TB' }), 2.5 * 1024 * GiB);
  assert.equal(B.capacityBytes({ backupCapacity: '' }), null);
  assert.equal(B.capacityBytes({ backupCapacity: 'lots' }), null);
});

test('"at least": free is "at most", its days at the current rate, no used % and no level', () => {
  const d = dataOf({ days: 10 });
  const low = B.backupDisk({ data: d, store: storeOf(d, { atLeast: 1000 * GiB, why: ['files from snapshots no longer kept'], incOf: () => 100 * GiB }),
    capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([low.state, low.size, low.atLeast, low.free, low.usedPct, low.level, low.lasts, low.freeAtMost, low.lastsAtRate],
    ['part', null, 1000 * GiB, null, null, null, null, 250 * GiB, 2]);
});

test('added in the last 7 days counts successful snapshots only, from the measured incremental bytes', () => {
  const d = dataOf({ days: 10, extra: [{ id: 'p', status: 'PARTIAL', start: NOW - DAY }, { id: 'run', status: 'IN_PROGRESS', start: NOW }] });
  const sizes = RS.sizesFrom(storeOf(d, { bytes: 1, incOf: () => 2 * GiB })).inc;
  const a = B.addedLastDays(d, sizes, NOW);
  assert.deepEqual([a.snapshots, a.bytes, a.perDay, a.note], [7, 14 * GiB, 2 * GiB, ''], 's0–s6 are in the last 7 days; the PARTIAL one is not');
  const gap = new Map(sizes); gap.delete('daily/s2');
  const g = B.addedLastDays(d, gap, NOW);
  assert.deepEqual([g.bytes, g.perDay, g.measured, g.snapshots], [null, null, 6, 7], 'one unmeasured: not known, not a smaller number');
  assert.equal(B.addedLastDays({ ...d, snapshots: {} }, sizes, NOW).bytes, null, 'not listed: not known');
  const old = { reposRead: true, repos: [{ name: 'daily', type: 'fs' }], snapshots: { daily: [{ id: 'old', status: 'SUCCESS', start: NOW - 30 * DAY }] },
    snapshotTotals: { daily: { whole: true } } };
  const quiet = B.addedLastDays(old, new Map([['daily/old', GiB]]), NOW);
  assert.deepEqual([quiet.bytes, quiet.perDay], [0, 0], 'nothing in the last 7 days of a month-old repository: 0 a day, measured');
});

test('a repository whose oldest kept snapshot is inside the 7 days: that one is left out, the rate is over the time after it', () => {
  const young = dataOf({ days: 3 });
  const inc = (d, f) => RS.sizesFrom(storeOf(d, { bytes: 1, incOf: f })).inc;
  const y = B.addedLastDays(young, inc(young, (s) => (s.id === 's2' ? 500 * GiB : GiB)), NOW);
  assert.deepEqual([y.snapshots, y.bytes, y.perDay, y.why], [2, 2 * GiB, GiB, ''], 'the first snapshot is not one day of growth');
  assert.match(y.note, /daily: its oldest kept snapshot \(2 days ago\) holds what came before it, so it is left out; its rate is over the 2 days after it/);
  const one = dataOf({ days: 1 });
  const o = B.addedLastDays(one, inc(one, () => GiB), NOW);
  assert.deepEqual([o.snapshots, o.bytes, o.perDay], [0, 0, null]);
  assert.match(o.why, /no daily rate yet: daily keeps no snapshot after its oldest/);
});

test('"lasts" is free over the rate, and blank when either is not known or nothing is added', () => {
  assert.equal(B.lastsDays(100, 7), 14);
  assert.equal(B.lastsDays(0, 7), 0);
  assert.equal(B.lastsDays(-5, 7), 0);
  assert.equal(B.lastsDays(100, 0), null, 'nothing added: no estimate, not "forever"');
  assert.equal(B.lastsDays(100, null), null);
  assert.equal(B.lastsDays(null, 7), null);
  const d = dataOf({ days: 10 });
  const f = B.backupDisk({ data: d, store: storeOf(d, { bytes: 100 * GiB, incOf: () => 10 * GiB }), capacity: 170 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([f.free, f.added.perDay, f.lasts], [70 * GiB, 10 * GiB, 7]);
});

test('the states the card can be in: unread, none, not measured, part, no capacity, object storage', () => {
  const d = dataOf({ days: 4 });
  const st = (o) => B.backupDisk({ lines: LINES, now: NOW, ...o }).state;
  assert.equal(st({ data: { reposRead: false, repos: [] }, store: null }), 'unread');
  assert.equal(st({ data: { reposRead: true, repos: [] }, store: null }), 'none');
  assert.equal(st({ data: d, store: null, capacity: GiB }), 'notMeasured', 'until someone presses Measure');
  assert.equal(st({ data: d, store: storeOf(d), capacity: GiB }), 'notMeasured', 'measured, but no figure (bytes and atLeast null)');
  assert.equal(st({ data: d, store: storeOf(d, { atLeast: 5 }), capacity: GiB }), 'part');
  const none = B.backupDisk({ data: d, store: storeOf(d, { bytes: 4 * GiB }), capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([none.state, none.size, none.free, none.usedPct, none.level, none.lasts], ['noCapacity', 4 * GiB, null, null, null, null]);
  const s3 = dataOf({ days: 4, type: 's3' });
  const obj = B.backupDisk({ data: s3, store: storeOf(s3, { bytes: 4 * GiB }), capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([obj.state, obj.objectOnly, obj.usedPct], ['object', true, null], 'object storage: no bar without a capacity');
  assert.equal(st({ data: s3, store: storeOf(s3, { bytes: 4 * GiB }), capacity: 8 * GiB }), 'full', 'a quota set: the bar is drawn');
  assert.ok(B.objectStorage({ type: 'GCS' }) && B.objectStorage({ type: 'azure' }) && !B.objectStorage({ type: 'fs' }) && !B.objectStorage(null));
});

test('each snapshot\'s sizes from the core\'s answer, keyed repo/snapshot; a failed one is not 0', () => {
  const store = { repos: {
    daily: { type: 'fs', where: '/mnt', snapshots: {
      s0: { incremental: 100, total: 1000, measuredAt: NOW },
      s1: { incremental: null, total: null, error: 'timed out' },
      s2: { incremental: 0, total: 50 } } },
    'a/b': { snapshots: { 'x y': { incremental: 7, total: 9 } } } } };
  const s = RS.sizesFrom(store);
  assert.deepEqual([...s.inc], [['daily/s0', 100], ['daily/s2', 0], ['a/b/x y', 7]], 'a measured 0 is kept');
  assert.deepEqual([...s.total], [['daily/s0', 1000], ['daily/s2', 50], ['a/b/x y', 9]]);
  assert.deepEqual([...s.failed], [['daily/s1', 'timed out']]);
  assert.deepEqual([...RS.sizesFrom(null).inc], []);
  assert.equal(RS.seedSizes, undefined, 'no browser cache of sizes any more');
  assert.match(RS.repoSizeError({ ok: false, kind: 'bad_message' }), /older than this page/);
  assert.match(RS.repoSizeError({ ok: false, kind: 'rate_limited', message: 'once a minute' }), /once a minute/);
});

test('keepRepoMeasure keeps one figure per cluster, with when it was measured', async () => {
  const R = await at('ui/js/reports/record.js');
  R.keepRepoMeasure('prod', { total: 1500, at: 10 });
  assert.deepEqual([R.repoBytes.get('prod'), R.repoPartial.has('prod'), R.repoMeasured.get('prod').at], [1500, false, 10]);
  const part = { total: null, atLeast: 1100, at: 20 };
  R.keepRepoMeasure('prod', part);
  assert.deepEqual([R.repoBytes.has('prod'), R.repoPartial.get('prod'), R.repoMeasured.get('prod')], [false, part, part], 'the old exact 1500 does not survive');
  R.keepRepoMeasure('prod', null);
  assert.deepEqual([R.repoBytes.has('prod'), R.repoPartial.has('prod'), R.repoMeasured.has('prod')], [false, false, false]);
});

test('one "same place" rule with the core: tools/unit/fixtures/same-place.json', () => {
  const cases = JSON.parse(fs.readFileSync(path.join(ROOT, 'tools', 'unit', 'fixtures', 'same-place.json'), 'utf8'));
  for (const c of cases) {
    assert.deepEqual(Object.fromEntries(VOL.sameLocation(c.repos)), c.twins, c.case);
  }
  // The state's shape: a url repository is read-only by its type, a readonly setting by itself.
  assert.deepEqual(Object.fromEntries(VOL.sameLocation([{ name: 'a', type: 'fs', location: '/m', settings: { readonly: 'true' } },
    { name: 'b', type: 'fs', location: '/m/', settings: {} }])), { a: 'b' });
});

test('the client plan values made from the repository size are the ones the scraper clocks by the Measure', () => {
  const c = { id: 'c', name: 'c', backupCapacity: '1TB' };
  const keyed = (repo) => Object.fromEntries(VOL.clientPlanValues(VOL.volumeReport(c, dataOf({ days: 3 }), [], repo, { repoAt: 1 })).map((v) => [v.key, v.value]));
  const without = keyed(null), withSize = keyed(512 * GiB);
  const changed = Object.keys(withSize).filter((k) => JSON.stringify(withSize[k]) !== JSON.stringify(without[k]));
  for (const k of changed) assert.ok(VOL.REPO_SIZE_PLAN_KEYS.includes(k), `${k} changes with the size but is not in REPO_SIZE_PLAN_KEYS`);
  assert.deepEqual(VOL.REPO_SIZE_PLAN_KEYS, ['backup.days']);
});

test('the Every parameter sheet says what the size is and when it was measured', () => {
  const col = VOL.SHEET_COLUMNS.find((c) => c.label === 'Backup space used');
  assert.ok(col, 'the column is there');
  const r = VOL.volumeReport({ id: 'c', name: 'c', backupCapacity: '1TB' }, dataOf({ days: 3 }), [], 512 * GiB, { repoAt: Date.UTC(2026, 11, 1) });
  assert.equal(col.note(r), `${VOL.REPO_SIZE_DEFINITION} (measured 2026-12-01). ${VOL.REPO_SIZE_LIMIT}`);
  assert.equal(col.help, VOL.REPO_SIZE_INFO, 'the CSV/XLSX help is the ⓘ, one wording');
});

/* -------- 0.3.107 review fixes -------- */

test('"lasts": no free space only when none is free; some free but under a day is "less than a day"', () => {
  assert.equal(B.lastsText(null, 5), 'not known');
  assert.equal(B.lastsText(0, 0), 'no free space');
  assert.equal(B.lastsText(0, -3), 'no free space');
  assert.equal(B.lastsText(B.lastsDays(5 * GiB, 10 * GiB), 5 * GiB), 'less than a day', 'free 5 GiB at 10 GiB a day: some is free');
  assert.equal(B.lastsText(1, 100), 'about 1 day');
  assert.equal(B.lastsText(12, 100), 'about 12 days');
});

test('the figure names the repositories it is of: added since the last Measure, and gone since', () => {
  const d = dataOf({ days: 3 });
  const store = storeOf(d, { bytes: 1500 });
  const now = [{ name: 'daily' }, { name: 'added-later' }];
  const cov = B.coveredRepos(store, now);
  assert.deepEqual(cov, { inFigure: ['daily'], notIn: ['added-later'], gone: [] });
  assert.match(B.coveredText(cov), /^Not in the figure: added-later \(registered after the last Measure/);
  const gone = B.coveredRepos(store, [{ name: 'other' }]);
  assert.deepEqual([gone.inFigure, gone.gone], [[], ['daily']]);
  assert.match(B.coveredText(gone), /no longer registered: daily/);
  assert.deepEqual(B.coveredRepos(null, now), { inFigure: [], notIn: ['daily', 'added-later'], gone: [] }, 'nothing measured: nothing is "in the figure"');
  assert.equal(B.coveredText(B.coveredRepos(store, [{ name: 'daily' }])), '', 'the same repositories: nothing to say');
});

test('the backup used % has one level, the node disk\'s lines (Snapshots and Reports › Capacity)', () => {
  assert.equal(B.backupLevel(null, LINES), null);
  assert.equal(B.backupLevel(85, LINES), 'high');
  assert.equal(B.backupLevel(95, LINES), 'critical');
  assert.equal(B.backupLevel(50, LINES), null);
  const d = dataOf({ days: 3 });
  const f = B.backupDisk({ data: d, store: storeOf(d, { bytes: 85 }), capacity: 100, lines: LINES, now: NOW });
  assert.equal(f.level, B.backupLevel(f.usedPct, LINES));
});

test('a Measure poll that gets no answer is asked again, not taken for the end of the Measure', async () => {
  const answers = [{ ok: false, why: 'blip' }, { ok: true, store: { running: true } }, { ok: true, store: { running: false, queued: false } }];
  let asked = 0, t = 0;
  await RS.waitMeasured('c1', { sleepFn: async () => { t += 1000; }, now: () => t, poll: async () => answers[Math.min(asked++, answers.length - 1)] });
  assert.equal(asked, 3, 'the failed poll did not end the wait');
});

test('a Measure poll answered with a refusal ends the wait; no answer is asked again (0.3.108)', async () => {
  for (const kind of ['forbidden', 'bad_message', 'not_configured', 'unauthenticated']) {
    let asked = 0, t = 0;
    const r = await RS.waitMeasured('c1', { sleepFn: async () => { t += 1000; }, now: () => t,
      poll: async () => { asked++; return { ok: false, kind, why: `refused: ${kind}` }; } });
    assert.equal(asked, 1, `${kind}: asked once, not every 3 s until the deadline`);
    assert.deepEqual(r, { stopped: `refused: ${kind}` });
  }
  for (const kind of ['worker_error', 'core_unavailable', 'core_timeout', 'proxy_rate_limited', 'overloaded', null]) {
    const answers = [{ ok: false, kind, why: 'no answer' }, { ok: true, store: { running: false, queued: false } }];
    let asked = 0, t = 0;
    const r = await RS.waitMeasured('c1', { sleepFn: async () => { t += 1000; }, now: () => t, poll: async () => answers[Math.min(asked++, answers.length - 1)] });
    assert.equal(asked, 2, `${kind}: asked again`);
    assert.deepEqual(r, { ended: true });
  }
});
