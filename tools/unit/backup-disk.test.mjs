/**
 * Snapshots › Repositories › Backup disk (0.3.104): every figure on the card, from one place
 * (core/backup-disk.js over core/volume.js repoBytesOf: the oldest kept snapshot's total plus
 * what each later one added; the oldest successful one), and the server's measurements seeding the browser's cache
 * (core/repo-size.js). Unknown is never 0: a part sum is "at least", and free, used % and
 * "lasts" stay blank until the size and the capacity are both known.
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
/** The oldest finished snapshot's total of each repository of `d` (the one total the size needs). */
const oldestTotals = (d, bytes) => new Map(Object.entries(d.snapshots).map(([repo, rows]) => {
  const oldest = VOL.keptSnapshots(rows)[0];
  return [`${repo}/${oldest.id}`, bytes];
}));

test('the size is the oldest kept snapshot\'s total plus what each later one added, and only when all of it is measured', () => {
  const d = dataOf({ days: 3, extra: [{ id: 'run', status: 'IN_PROGRESS', start: NOW }] });
  // s0 newest … s2 oldest: added 100, 200, 300; s2 holds 1000 in all.
  const all = sizesFor(d, (_, i) => (i + 1) * 100);
  const totals = new Map([['daily/s2', 1000], ['daily/s0', 5000]]);
  const m = VOL.repoBytesOf(d, all, undefined, { totals });
  assert.deepEqual([m.total, m.counted, m.of, m.running], [1000 + 100 + 200, 3, 3, 1], "s2's total, s1's and s0's added; s0's total is not counted; the running one is neither asked nor counted");
  // The oldest snapshot's total not measured: "at least", its added bytes standing in.
  const noTotal = VOL.repoBytesOf(d, all);
  assert.deepEqual([noTotal.total, noTotal.atLeast, noTotal.counted, noTotal.oldestUnknown], [null, 600, 2, 1], 'partial: never the size');
  assert.match(VOL.repoMeasureText(noTotal, (n) => `${n} B`), /the oldest snapshot's full size not measured/);
  const part = VOL.repoBytesOf(d, new Map([['daily/s0', 100]]), undefined, { totals });
  assert.deepEqual([part.total, part.atLeast, part.counted, part.of], [null, 1100, 2, 3], 'a part sum is "at least", never the size');
  assert.equal(VOL.repoMeasureText(part, (n) => `${n} B`), 'measured 2 of 3 snapshots: at least 1100 B · 1 snapshot running, not counted');
  assert.equal(VOL.repoBytesOf(d, new Map(), new Set(['daily/s1'])).failed, 1);
  // One repository on its own, as the Repositories table's Size column and the Clusters page read it.
  const two = { ...d, repos: [...d.repos, { name: 'other', type: 'fs', location: '/mnt/other' }], snapshots: { ...d.snapshots, other: [{ id: 'o1', status: 'SUCCESS', start: NOW }] },
    snapshotTotals: { ...d.snapshotTotals, other: { whole: true } } };
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'daily', totals }).total, 1300);
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'other', totals }).total, null, 'o1 not measured');
  assert.equal(VOL.repoBytesOf(two, all, undefined, { totals }).total, null, 'all repositories together: o1 missing');
  const o1 = new Map([...all, ['other/o1', 7]]);
  assert.equal(VOL.repoBytesOf(two, o1, undefined, { totals: new Map([...totals, ['other/o1', 70]]) }).total, 1370, 'a repository of one snapshot: its total');
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'gone', totals }).total, null, 'a repository not in the list is not 0');
  assert.equal(VOL.repoBytesOf({ ...d, snapshots: {} }, all, undefined, { only: 'daily', totals }).total, null, 'not listed: not known');
  assert.equal(VOL.repoBytesOf({ ...d, snapshotTotals: { daily: { total: 9 } } }, all, undefined, { totals }).total, null, 'a cut listing is not the whole');
});

/**
 * A model repository: each snapshot references files; what it ADDED is the bytes of its files no
 * kept snapshot had when it was taken, what it HOLDS IN ALL the bytes of all its files; deleting a
 * snapshot frees the files no kept snapshot references. The true size is the bytes of the files
 * the kept snapshots reference.
 */
function modelRepo() {
  const bytes = { a: 100, b: 50, c: 30, d: 70, e: 20, f: 40, g: 10 };
  const kept = [];
  const files = () => new Set(kept.flatMap((s) => s.files));
  return {
    take(id, start, names) {
      const there = files();
      kept.push({ id, start, files: names, inc: names.filter((n) => !there.has(n)).reduce((t, n) => t + bytes[n], 0),
        total: names.reduce((t, n) => t + bytes[n], 0) });
    },
    drop(id) { kept.splice(kept.findIndex((s) => s.id === id), 1); },
    truth() { return [...files()].reduce((t, n) => t + bytes[n], 0); },
    formula() {
      const data = { reposRead: true, repos: [{ name: 'r', type: 'fs', location: '/m' }], snapshotTotals: { r: { whole: true } },
        snapshots: { r: kept.map((s) => ({ id: s.id, status: 'SUCCESS', start: s.start })).reverse() } };
      const sizes = new Map(kept.map((s) => [`r/${s.id}`, s.inc]));
      const totals = new Map(kept.map((s) => [`r/${s.id}`, s.total]));
      return VOL.repoBytesOf(data, sizes, undefined, { totals }).total;
    },
  };
}
const takeFour = (r) => {
  r.take('s1', 1, ['a', 'b']);       // added 150
  r.take('s2', 2, ['a', 'b', 'c']);  // added 30
  r.take('s3', 3, ['a', 'd']);       // b and c merged into d: added 70
  r.take('s4', 4, ['a', 'd', 'e']);  // added 20
};

test('against a model repository: exact when deleted oldest first, lower and never higher when one in the middle goes', () => {
  const r = modelRepo();
  takeFour(r);
  assert.equal(r.formula(), r.truth(), 'nothing deleted');
  // SLM retention: oldest first, each step exact, also with snapshots taken in between.
  r.drop('s1'); assert.equal(r.formula(), r.truth(), 's1 gone');
  r.take('s5', 5, ['a', 'd', 'e', 'f']);
  r.drop('s2'); assert.equal(r.formula(), r.truth(), 's2 gone');
  r.drop('s3'); assert.equal(r.formula(), r.truth(), 's3 gone');
  // A snapshot in the middle deleted: what it alone added and later ones share is in no figure.
  const m = modelRepo();
  takeFour(m);
  m.drop('s3');
  assert.ok(m.formula() < m.truth(), `lower: ${m.formula()} < ${m.truth()}`);
  // Never higher, whichever one goes.
  for (const gone of ['s1', 's2', 's3', 's4']) {
    const x = modelRepo(); takeFour(x); x.drop(gone);
    assert.ok(x.formula() <= x.truth(), `${gone} deleted: ${x.formula()} ≤ ${x.truth()}`);
  }
});

test('the base is the oldest SUCCESS snapshot: a partial or failed oldest one makes the size "at least"', () => {
  // s0 newest … s2 oldest. Added 100, 200, 300; totals 5000 (s0), 1000 (s1), 900 (s2).
  const rows = (oldest) => [{ id: 's0', status: 'SUCCESS', start: NOW - 3600000 }, { id: 's1', status: 'SUCCESS', start: NOW - DAY },
    { id: 's2', status: oldest, start: NOW - 2 * DAY }];
  const sizes = new Map([['daily/s0', 100], ['daily/s1', 200], ['daily/s2', 300]]);
  const totals = new Map([['daily/s0', 5000], ['daily/s1', 1000], ['daily/s2', 900]]);
  const ok = VOL.repoBytesOf({ ...dataOf(), snapshots: { daily: rows('SUCCESS') } }, sizes, undefined, { totals });
  assert.deepEqual([ok.total, ok.notBase], [900 + 200 + 100, 0], 'a successful oldest: the size');
  for (const state of ['PARTIAL', 'FAILED']) {
    const d = { ...dataOf(), snapshots: { daily: rows(state) } };
    const m = VOL.repoBytesOf(d, sizes, undefined, { totals });
    // The base is s1 (the oldest SUCCESS); s2, older, is measured but not added: s1 usually holds what it wrote.
    assert.deepEqual([m.total, m.atLeast, m.notBase, m.counted, m.of], [null, 1000 + 100, 1, 3, 3], `${state} oldest: at least, never the size`);
    assert.match(VOL.repoMeasureText(m, String), /the oldest kept snapshot is not successful/);
    const f = B.backupDisk({ data: d, sizes, totals, capacity: 10000, lines: LINES, now: NOW });
    assert.deepEqual([f.state, f.size, f.free, f.lasts], ['part', null, null, null], `${state} oldest: free and lasts blank`);
  }
  // No successful snapshot at all: what each added, at least.
  const none = VOL.repoBytesOf({ ...dataOf(), snapshots: { daily: rows('FAILED').map((r) => ({ ...r, status: 'FAILED' })) } }, sizes, undefined, { totals });
  assert.deepEqual([none.total, none.atLeast, none.notBase], [null, 600, 1]);
  // Reports' own measuring asks the base's total, not the failed oldest's.
  return (async () => {
    const asked = [];
    const cl = { snapshotStatus: async (_, id) => { asked.push(id); return { snapshots: [{ stats: { incremental: { size_in_bytes: 1 }, total: { size_in_bytes: 10 } } }] }; } };
    const cache = new Map([['daily/s0', 1], ['daily/s1', 1], ['daily/s2', 1]]);
    const m = await VOL.measureRepoBytes(cl, { ...dataOf(), snapshots: { daily: rows('PARTIAL') } }, { cache });
    assert.deepEqual([asked, m.total, m.atLeast], [['s1'], null, 10 + 1], "s1's total and s0's added; s2's not");
  })();
});

test('the review\'s case: a partial snapshot whose file the next successful one reuses is not counted twice', () => {
  // P (PARTIAL) wrote a = 100; S (SUCCESS) references a and b, 150 in all, adding b = 50. The repository holds 150.
  const d = { ...dataOf(), snapshots: { daily: [{ id: 'S', status: 'SUCCESS', start: NOW - DAY }, { id: 'P', status: 'PARTIAL', start: NOW - 2 * DAY }] } };
  const m = VOL.repoBytesOf(d, new Map([['daily/P', 100], ['daily/S', 50]]), undefined, { totals: new Map([['daily/P', 100], ['daily/S', 150]]) });
  assert.deepEqual([m.total, m.atLeast, m.notBase], [null, 150, 1], 'at least 150, never 250');
});

/**
 * A model repository with shards, partial and failed snapshots: every shard has its current files
 * (new ones appear, merged ones go between snapshots); a snapshot of some indices references every
 * file of each of their shards that it saved, and saves a shard unless that shard fails — all of
 * them: SUCCESS; some: PARTIAL; none: FAILED. What it ADDED is the bytes of its files no kept
 * snapshot had; deleting one frees the files no kept snapshot references. The real size is the
 * bytes of the files the kept snapshots reference (files a failed delete leaves behind would only
 * make it bigger).
 */
function shardModel(seed) {
  let x = seed >>> 0;
  const rnd = () => { x = (x + 0x6D2B79F5) >>> 0; let t = x; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
  const pick = (n) => Math.floor(rnd() * n);
  const bytes = new Map();
  let next = 0;
  const fresh = () => { const f = `f${next++}`; bytes.set(f, 1 + pick(1000)); return f; };
  const SHARDS = 4;
  const shards = Array.from({ length: SHARDS }, () => [fresh(), fresh()]);
  const kept = [];
  const held = () => new Set(kept.flatMap((s) => s.files));
  const sum = (fs) => fs.reduce((t, f) => t + bytes.get(f), 0);
  let start = 0, ids = 0;
  const step = () => {
    // The data moves on: new files, and sometimes a merge that replaces a shard's files.
    for (let i = 0; i < SHARDS; i++) {
      if (rnd() < 0.5) shards[i].push(fresh());
      if (rnd() < 0.2) shards[i] = [fresh()];
    }
    const r = rnd();
    if (r < 0.65 || !kept.length) {
      // Two policies in one repository half the time (shards 0–1 and 2–3), else every index.
      const set = rnd() < 0.5 ? [0, 1, 2, 3] : rnd() < 0.5 ? [0, 1] : [2, 3];
      const saved = set.filter(() => rnd() >= 0.25);
      const files = [...new Set(saved.flatMap((i) => shards[i]))];
      const status = saved.length === set.length ? 'SUCCESS' : saved.length ? 'PARTIAL' : 'FAILED';
      const there = held();
      kept.push({ id: `s${ids++}`, start: ++start, status, files, inc: sum(files.filter((f) => !there.has(f))), total: sum(files) });
    } else {
      kept.splice(pick(kept.length), 1);     // deleted in any order, not only the oldest
    }
  };
  return {
    step,
    truth: () => sum([...held()]),
    formula: () => {
      const data = { reposRead: true, repos: [{ name: 'r', type: 'fs', location: '/m' }], snapshotTotals: { r: { whole: true } },
        snapshots: { r: kept.map((s) => ({ id: s.id, status: s.status, start: s.start })) } };
      return VOL.repoBytesOf(data, new Map(kept.map((s) => [`r/${s.id}`, s.inc])), undefined,
        { totals: new Map(kept.map((s) => [`r/${s.id}`, s.total])) });
    },
    kept,
  };
}

test('across random sequences of snapshots, partial and failed ones and deletions: the size and "at least" never pass the real bytes', () => {
  let exact = 0, atLeast = 0, noBase = 0;
  for (let seed = 1; seed <= 400; seed++) {
    const r = shardModel(seed);
    for (let i = 0; i < 30; i++) {
      r.step();
      const m = r.formula(), real = r.truth();
      const at = `seed ${seed} step ${i}: ${r.kept.map((s) => `${s.id}:${s.status}`).join(' ')}`;
      if (m.total !== null) { exact++; assert.ok(m.total <= real, `${at}: size ${m.total} > real ${real}`); }
      if (m.atLeast !== null) { atLeast++; assert.ok(m.atLeast <= real, `${at}: at least ${m.atLeast} > real ${real}`); }
      if (r.kept.length && !r.kept.some((s) => s.status === 'SUCCESS')) noBase++;
    }
  }
  // The paths were all taken: whole figures, "at least" ones, and repositories with no successful snapshot.
  assert.ok(exact > 100 && atLeast > exact && noBase > 10, `exact ${exact}, at least ${atLeast}, no base ${noBase}`);
});

test('snapshots of different indices in one repository: the figure is lower, never higher', () => {
  // Two SLM policies in one repository: set A writes a, b; set B writes c, d, e.
  for (const gone of ['p1', 'p2', 'p3', 'p4', 'p5']) {
    const r = modelRepo();
    r.take('p1', 1, ['a']);          // A
    r.take('p2', 2, ['c']);          // B
    r.take('p3', 3, ['a', 'b']);     // A
    r.take('p4', 4, ['c', 'd']);     // B
    r.take('p5', 5, ['a', 'b', 'e']); // A
    r.drop(gone);
    assert.ok(r.formula() <= r.truth(), `${gone} deleted: ${r.formula()} ≤ ${r.truth()}`);
  }
  // B's oldest deleted by its own retention: B's oldest kept adds only its incremental — too low.
  const r = modelRepo();
  r.take('p1', 1, ['a']); r.take('p2', 2, ['c']); r.take('p3', 3, ['a', 'b']); r.take('p4', 4, ['c', 'd']);
  r.drop('p2');
  assert.ok(r.formula() < r.truth(), `lower: ${r.formula()} < ${r.truth()}`);
});

test('a repository registered twice at one place counts once, and says which', () => {
  const d = dataOf({ days: 3 });
  const twin = { ...d, repos: [...d.repos, { name: 'daily-ro', type: 'fs', location: '/mnt/backup' }, { name: 'elsewhere', type: 'fs', location: '/mnt/other' }],
    snapshots: { ...d.snapshots, 'daily-ro': d.snapshots.daily, elsewhere: [] },
    snapshotTotals: { daily: { whole: true }, 'daily-ro': { whole: true }, elsewhere: { whole: true } } };
  assert.deepEqual([...VOL.sameLocation(twin.repos)], [['daily-ro', 'daily']]);
  assert.deepEqual([...VOL.sameLocation([{ name: 'x', type: 's3', location: 'b/p' }, { name: 'y', type: 'fs', location: 'b/p' }, { name: 'z' }, { name: 'w' }])], [], 'another type, or no location: not the same place');
  const sizes = new Map([...sizesFor(d, () => GiB), ...sizesFor(twin, () => GiB, 'daily-ro')]);
  const totals = new Map([['daily/s2', 4 * GiB], ['daily-ro/s2', 4 * GiB]]);
  assert.equal(VOL.repoBytesOf(twin, sizes, undefined, { totals }).total, 6 * GiB, 'counted once: 4 + 1 + 1');
  assert.equal(VOL.repoBytesOf(twin, sizes, undefined, { only: 'daily-ro', totals }).total, 6 * GiB, 'on its own it still has its size');
  const f = B.backupDisk({ data: twin, sizes, totals, capacity: 12 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([f.size, f.usedPct], [6 * GiB, 50], 'against the capacity once');
  assert.equal(B.addedLastDays(twin, sizes, NOW).bytes, 2 * GiB, 'added once');
});

test('free, used % and the level follow the capacity; over it, nothing is free', () => {
  const d = dataOf({ days: 10 });
  const sizes = sizesFor(d, () => 100 * GiB);
  const totals = oldestTotals(d, 100 * GiB);
  const f = B.backupDisk({ data: d, sizes, totals, capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.equal(f.state, 'full');
  assert.equal(f.size, 1000 * GiB);
  assert.equal(f.free, 250 * GiB);
  assert.equal(f.usedPct, 80);
  assert.equal(f.level, 'high');
  assert.equal(B.levelClass(f.level), 'low', 'High is amber, as on the node disk');
  const crit = B.backupDisk({ data: d, sizes, totals, capacity: 1100 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([crit.level, B.levelClass(crit.level)], ['critical', 'high'], 'Critical is red');
  const ok = B.backupDisk({ data: d, sizes, totals, capacity: 2000 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([ok.usedPct, ok.level, B.levelClass(ok.level)], [50, null, 'ok']);
  const over = B.backupDisk({ data: d, sizes, totals, capacity: 900 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([over.free, over.lasts], [-100 * GiB, 0], 'over the capacity: no free space, lasts 0');
  assert.equal(B.capacityBytes({ backupCapacity: '2.5TB' }), 2.5 * 1024 * GiB);
  assert.equal(B.capacityBytes({ backupCapacity: '' }), null);
  assert.equal(B.capacityBytes({ backupCapacity: 'lots' }), null);
});

test('added in the last 7 days counts successful snapshots only', () => {
  const d = dataOf({ days: 10, extra: [{ id: 'p', status: 'PARTIAL', start: NOW - DAY }, { id: 'run', status: 'IN_PROGRESS', start: NOW }] });
  const sizes = sizesFor(d, () => 2 * GiB);
  const a = B.addedLastDays(d, sizes, NOW);
  assert.deepEqual([a.snapshots, a.bytes, a.perDay, a.note], [7, 14 * GiB, 2 * GiB, ''], 's0–s6 are in the last 7 days; the PARTIAL one is not');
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

test('a repository whose oldest kept snapshot is inside the 7 days: that one is left out, the rate is over the time after it', () => {
  // A new repository: s2 (the first ever) holds everything; s1 and s0 are the growth, over 2 days.
  const young = dataOf({ days: 3 });
  const y = B.addedLastDays(young, sizesFor(young, (s) => (s.id === 's2' ? 500 * GiB : GiB)), NOW);
  assert.deepEqual([y.snapshots, y.bytes, y.perDay, y.why], [2, 2 * GiB, GiB, ''], 'the first snapshot is not one day of growth');
  assert.match(y.note, /daily: its oldest kept snapshot \(2 days ago\) holds what came before it, so it is left out; its rate is over the 2 days after it/);
  assert.doesNotMatch(y.note + y.why, /less than 7 days/);
  // Retention that keeps 7 days (s0–s6): a rate, from the six after the oldest over their 6 days, never "less than 7 days".
  const week = dataOf({ days: 7 });
  const w = B.addedLastDays(week, sizesFor(week, () => 3 * GiB), NOW);
  assert.deepEqual([w.snapshots, w.bytes, w.perDay], [6, 18 * GiB, 3 * GiB]);
  assert.doesNotMatch(w.note + w.why, /less than/);
  // One snapshot kept: nothing after it, no rate — and why.
  const one = dataOf({ days: 1 });
  const o = B.addedLastDays(one, sizesFor(one), NOW);
  assert.deepEqual([o.snapshots, o.bytes, o.perDay], [0, 0, null]);
  assert.match(o.why, /no daily rate yet: daily keeps no snapshot after its oldest/);
  // Per repository: an old repository at 2 GiB a day beside the new one at 1 GiB a day.
  const both = { reposRead: true, repos: [{ name: 'old', type: 'fs', location: '/a' }, { name: 'new', type: 'fs', location: '/b' }],
    snapshots: { old: dataOf({ days: 10 }).snapshots.daily, new: young.snapshots.daily },
    snapshotTotals: { old: { whole: true }, new: { whole: true } } };
  const sizes = new Map([...sizesFor(both, () => 2 * GiB, 'old'), ...sizesFor(both, (s) => (s.id === 's2' ? 500 * GiB : GiB), 'new')]);
  const b = B.addedLastDays(both, sizes, NOW);
  assert.deepEqual([b.bytes, b.perDay], [14 * GiB + 2 * GiB, 2 * GiB + GiB]);
  assert.match(b.note, /^new: /);
});

test('"lasts" is free over the rate, and blank when either is not known or nothing is added', () => {
  assert.equal(B.lastsDays(100, 7), 14);
  assert.equal(B.lastsDays(0, 7), 0);
  assert.equal(B.lastsDays(-5, 7), 0);
  assert.equal(B.lastsDays(100, 0), null, 'nothing added: no estimate, not "forever"');
  assert.equal(B.lastsDays(100, null), null);
  assert.equal(B.lastsDays(null, 7), null);
  const d = dataOf({ days: 10 });
  const f = B.backupDisk({ data: d, sizes: sizesFor(d, () => 10 * GiB), totals: oldestTotals(d, 10 * GiB), capacity: 170 * GiB, lines: LINES, now: NOW });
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
  const totals = oldestTotals(d, GiB);
  const none = B.backupDisk({ data: d, sizes, totals, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([none.state, none.size, none.free, none.usedPct, none.level, none.lasts], ['noCapacity', 4 * GiB, null, null, null, null]);
  const s3 = dataOf({ days: 4, type: 's3' });
  const obj = B.backupDisk({ data: s3, sizes, totals, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([obj.state, obj.objectOnly, obj.usedPct], ['object', true, null], 'object storage: no bar without a capacity');
  assert.equal(B.backupDisk({ data: s3, sizes, totals, capacity: 8 * GiB, lines: LINES, now: NOW }).state, 'full', 'a quota set: the bar is drawn');
  const noOldest = B.backupDisk({ data: d, sizes, capacity: 10 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([noOldest.state, noOldest.size, noOldest.free], ['part', null, null], "every added measured but not the oldest's total: part, nothing free said");
  assert.ok(B.objectStorage({ type: 'GCS' }) && B.objectStorage({ type: 'azure' }) && !B.objectStorage({ type: 'fs' }) && !B.objectStorage(null));
});

test('when the figure is from and when the next background one is due, said as it is', () => {
  assert.equal(B.whenText({ measuredAt: NOW - 3 * DAY, nextDueAt: NOW + 2 * DAY }, NOW), 'measured 3 days ago · next in 2 days');
  assert.equal(B.whenText({ measuredAt: NOW - 5 * 60000, nextDueAt: NOW + 5 * DAY - 300000 }, NOW), 'measured 5 min ago · next in 5 days');
  assert.equal(B.whenText({ measuredAt: null, nextDueAt: NOW + 3 * 3600000 }, NOW), 'not measured yet · next in 3 h');
  assert.equal(B.whenText({ measuredAt: NOW - DAY, running: true }, NOW), 'measured 1 day ago · measuring now');
  assert.equal(B.whenText({ measuredAt: NOW - DAY, queued: true }, NOW), 'measured 1 day ago · queued: measured when the cluster before it is done');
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
  const totals = new Map();
  assert.equal(RS.seedSizes(map, store, totals), 3);
  assert.deepEqual([...totals], [['daily/s0', 1000], ['daily/s2', 50], ['a/b/x y', 9]], 'the totals too');
  assert.deepEqual([...map].sort(), [['a/b/x y', 7], ['daily/old', 5], ['daily/s0', 100], ['daily/s2', 0]]);
  assert.equal(RS.seedSizes(map, store), 0, 'seeding twice changes nothing');
  assert.equal(RS.seedSizes(map, null), 0);
  assert.match(RS.repoSizeError({ ok: false, kind: 'bad_message' }), /older than this page/);
  assert.match(RS.repoSizeError({ ok: false, kind: 'rate_limited', message: 'once a minute' }), /once a minute/);
});

test('keepRepoMeasure keeps one figure per cluster: a measurement that is not whole clears the exact one Reports kept', async () => {
  const R = await at('ui/js/reports/record.js');
  R.keepRepoMeasure('prod', { total: 1500 });
  assert.deepEqual([R.repoBytes.get('prod'), R.repoPartial.has('prod')], [1500, false]);
  const part = { total: null, atLeast: 1100, notBase: 1 };
  R.keepRepoMeasure('prod', part);
  assert.deepEqual([R.repoBytes.has('prod'), R.repoPartial.get('prod')], [false, part], 'the old exact 1500 does not survive');
  R.keepRepoMeasure('prod', { total: 1600 });
  assert.deepEqual([R.repoBytes.get('prod'), R.repoPartial.has('prod')], [1600, false]);
});

test('what is shared with Play: the size, or "at least" in its place, or nothing measured', () => {
  const whole = VOL.repoShareData({ total: 1500, atLeast: 1500, counted: 3, failed: 0 }, 1000);
  assert.deepEqual(whole, { def: VOL.REPO_SIZE_DEF, bytes: 1500, atLeast: null, counted: 3, failed: 0, sizesAt: 1000 });
  const part = VOL.repoShareData({ total: null, atLeast: 1100, counted: 3, failed: 0, notBase: 1 }, 1000);
  assert.deepEqual([part.bytes, part.atLeast], [null, 1100], 'an "at least" is shared, so it replaces an exact size shared before');
  const none = VOL.repoShareData({ total: null, atLeast: null, counted: 0, failed: 2 }, NaN);
  assert.deepEqual([none.bytes, none.atLeast, none.sizesAt], [null, null, null]);
});

test('"at least" because the oldest kept snapshot failed says so, and does not send anyone to Measure', () => {
  const d = { ...dataOf(), snapshots: { daily: [{ id: 'S', status: 'SUCCESS', start: NOW - DAY }, { id: 'P', status: 'FAILED', start: NOW - 2 * DAY }] } };
  const m = VOL.repoBytesOf(d, new Map([['daily/P', 100], ['daily/S', 50]]), undefined, { totals: new Map([['daily/S', 150]]) });
  assert.equal(VOL.repoMeasureLeft(m), false, 'every snapshot is measured: measuring again changes nothing');
  assert.match(VOL.repoMeasureText(m, String), /measured 2 of 2 snapshots: at least 150 · the oldest kept snapshot is not successful/);
  const short = VOL.repoBytesOf(d, new Map([['daily/S', 50]]), undefined, { totals: new Map([['daily/S', 150]]) });
  assert.equal(VOL.repoMeasureLeft(short), true, 'P not measured yet');
});

test('Snapshots and Reports share with Play only from listings read in full: unread, failed, switched off or cut is no news', () => {
  const d = dataOf({ days: 3 });
  const all = sizesFor(d, () => 100);
  const totals = oldestTotals(d, 500);
  const read = VOL.repoBytesOf(d, all, undefined, { totals });
  assert.equal(VOL.repoShareable(d, read), true, 'read in full: shared, whole or not');
  const none = VOL.repoBytesOf(d, new Map(), undefined, { totals: new Map() });
  assert.equal(VOL.repoShareable(d, none), true, 'read in full and nothing measured: shared, so an old exact size goes');
  const cases = {
    'not read yet': { ...d, snapshots: {} },
    'switched off': { ...d, switchedOff: { snapshots: true } },
    'could not be read': { ...d, repos: [{ ...d.repos[0], error: 'timeout' }] },
    'cut short': { ...d, snapshotTotals: { daily: { total: 900 } } },
    'repositories not read': { ...d, reposRead: false },
  };
  for (const [why, x] of Object.entries(cases)) {
    assert.equal(VOL.repoShareable(x, VOL.repoBytesOf(x, all, undefined, { totals })), false, `${why}: not shared`);
  }
  assert.equal(VOL.repoShareable(d, null), false);
});

test('an unread base with only older snapshots measured is "not measured", never "≥ 0 B"', () => {
  const d = { ...dataOf(), snapshots: { daily: [{ id: 'S', status: 'SUCCESS', start: NOW - DAY }, { id: 'P', status: 'PARTIAL', start: NOW - 2 * DAY }] } };
  const m = VOL.repoBytesOf(d, new Map([['daily/P', 100]]), undefined, { totals: new Map() });
  assert.deepEqual([m.total, m.atLeast, m.counted, m.oldestUnknown], [null, null, 1, 1], 'P is measured but adds nothing; S is not measured');
  assert.match(VOL.repoMeasureText(m, String), /^measured 1 of 2 snapshots · the oldest snapshot's full size not measured/);
  assert.ok(!/snapshots: at least \d/.test(VOL.repoMeasureText(m, String)), 'no "at least" figure, only why');
  assert.equal(VOL.repoMeasureLeft(m), true);
  const f = B.backupDisk({ data: d, sizes: new Map([['daily/P', 100]]), totals: new Map(), capacity: 10000, lines: LINES, now: NOW });
  assert.deepEqual([f.state, f.size, f.atLeast], ['notMeasured', null, null]);
  // S's added bytes alone: "at least" those, a real figure.
  const s = VOL.repoBytesOf(d, new Map([['daily/P', 100], ['daily/S', 40]]), undefined, { totals: new Map() });
  assert.equal(s.atLeast, 40);
});
