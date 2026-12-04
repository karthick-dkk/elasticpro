/**
 * Snapshots › Repositories › Backup disk (0.3.104): every figure on the card, from one place
 * (core/backup-disk.js over core/volume.js repoBytesOf: per shard, the oldest kept successful
 * snapshot's total plus what each later one added or still uses; exact only when proven), and the
 * server's measurements seeding the browser's cache (core/repo-size.js). Unknown is never 0: a
 * size not proven is "at least", free and "lasts" are then "at most", and used % stays blank.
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

/** The SLM policy that takes dataOf's snapshots: daily at 11:00 UTC, not changed since. */
const POLICY = 'nightly';
const SLM = [{ id: POLICY, policy: { schedule: '0 0 11 * * ?', repository: 'daily' }, modified_date_millis: 0 }];

/** One fs repository with a snapshot a day for `days` days (SLM runs), newest first; `extra` rows go on top. */
function dataOf({ days = 10, repo = 'daily', type = 'fs', extra = [], more = {} } = {}) {
  const rows = [...extra, ...Array.from({ length: days }, (_, i) => ({ id: `s${i}`, status: 'SUCCESS', start: NOW - i * DAY - 3600000, policy: POLICY }))];
  return { reposRead: true, repos: [{ name: repo, type, location: '/mnt/backup' }], snapshots: { [repo]: rows },
    snapshotTotals: { [repo]: { whole: true } }, slm: SLM, ...more };
}

/**
 * Per-shard figures for every repository of `d` (one shard each) that agree with `sizes` and
 * `totals`: each later snapshot uses what the ones before it hold plus what it added — no file
 * from a deleted snapshot. The base's total comes from `totals`.
 */
function shardsFor(d, sizes, totals) {
  const out = new Map();
  for (const [repo, rows] of Object.entries(d.snapshots)) {
    const kept = VOL.keptSnapshots(rows);
    const base = VOL.baseSnapshot(kept);
    if (!base) continue;
    let L = 0;
    for (const s of kept.slice(kept.indexOf(base))) {
      const k = `${repo}/${s.id}`;
      const inc = sizes.get(k);
      const tot = s === base ? totals.get(k) : L + inc;
      if (inc === undefined || tot === undefined) continue;
      L = tot;
      out.set(k, { i: [inc, tot] });
    }
  }
  return out;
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
  const shards = shardsFor(d, all, totals);
  const m = VOL.repoBytesOf(d, all, undefined, { totals, shards });
  assert.deepEqual([m.total, m.counted, m.of, m.running], [1000 + 100 + 200, 3, 3, 1], "s2's total, s1's and s0's added; s0's total is not counted; the running one is neither asked nor counted");
  // Every figure measured but not yet per shard: "at least" the same bytes, and why — never the size.
  const noShards = VOL.repoBytesOf(d, all, undefined, { totals });
  assert.deepEqual([noShards.total, noShards.atLeast, noShards.shardsLeft], [null, 1300, 3]);
  assert.match(VOL.repoMeasureText(noShards, (n) => `${n} B`), /^at least 1300 B · 3 snapshots not yet measured per index/);
  assert.equal(VOL.repoMeasureLeft(noShards), true, 'the server measures them per shard on its next run');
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
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'daily', totals, shards }).total, 1300);
  assert.equal(VOL.repoBytesOf(two, all, undefined, { only: 'other', totals }).total, null, 'o1 not measured');
  assert.equal(VOL.repoBytesOf(two, all, undefined, { totals }).total, null, 'all repositories together: o1 missing');
  const o1 = new Map([...all, ['other/o1', 7]]);
  assert.equal(VOL.repoBytesOf(two, o1, undefined, { totals: new Map([...totals, ['other/o1', 70]]), shards }).total, 1370, 'a repository of one snapshot: its total');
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
function modelRepo(indexOf = () => 'i') {
  const bytes = { a: 100, b: 50, c: 30, d: 70, e: 20, f: 40, g: 10 };
  const HOUR = 3600000;
  const kept = [];
  const files = () => new Set(kept.flatMap((s) => s.files));
  const sum = (names) => names.reduce((t, n) => t + bytes[n], 0);
  return {
    // `start` in hours: an SLM run of an hourly policy.
    take(id, start, names, policy = 'hourly') {
      const there = files();
      const shards = {};
      for (const ix of new Set(names.map(indexOf))) {
        const mine = names.filter((n) => indexOf(n) === ix);
        shards[ix] = [sum(mine.filter((n) => !there.has(n))), sum(mine)];
      }
      kept.push({ id, start: start * HOUR, files: names, inc: sum(names.filter((n) => !there.has(n))), total: sum(names), shards, policy });
    },
    drop(id) { kept.splice(kept.findIndex((s) => s.id === id), 1); },
    truth() { return sum([...files()]); },
    /** repoBytesOf's answer: `total` when proven, else null with `atLeast`. */
    formula() {
      const data = { reposRead: true, repos: [{ name: 'r', type: 'fs', location: '/m' }], snapshotTotals: { r: { whole: true } },
        snapshots: { r: kept.map((s) => ({ id: s.id, status: 'SUCCESS', start: s.start, policy: s.policy })).reverse() },
        slm: [{ id: 'hourly', policy: { schedule: '0 0 * * * ?' }, modified_date_millis: 0 }] };
      const sizes = new Map(kept.map((s) => [`r/${s.id}`, s.inc]));
      const totals = new Map(kept.map((s) => [`r/${s.id}`, s.total]));
      return VOL.repoBytesOf(data, sizes, undefined, { totals, shards: new Map(kept.map((s) => [`r/${s.id}`, s.shards])) });
    },
  };
}
const takeFour = (r) => {
  r.take('s1', 1, ['a', 'b']);       // added 150
  r.take('s2', 2, ['a', 'b', 'c']);  // added 30
  r.take('s3', 3, ['a', 'd']);       // b and c merged into d: added 70
  r.take('s4', 4, ['a', 'd', 'e']);  // added 20
};

test('against a model repository: exact when deleted oldest first; one in the middle gone is "at least", lower, and says why', () => {
  const r = modelRepo();
  takeFour(r);
  assert.equal(r.formula().total, r.truth(), 'nothing deleted');
  // SLM retention: oldest first, each step exact, also with snapshots taken in between.
  r.drop('s1'); assert.equal(r.formula().total, r.truth(), 's1 gone');
  r.take('s5', 5, ['a', 'd', 'e', 'f']);
  r.drop('s2'); assert.equal(r.formula().total, r.truth(), 's2 gone');
  r.drop('s3'); assert.equal(r.formula().total, r.truth(), 's3 gone');
  // A snapshot in the middle deleted: what it alone added and later ones share is in no figure,
  // and s4's per-shard figures do not show it (s4 reuses little of it) — the schedule does.
  const m = modelRepo();
  takeFour(m);
  m.drop('s3');
  const f = m.formula();
  assert.equal(f.total, null, 'not proven: never the size');
  assert.ok(f.atLeast < m.truth(), `lower: ${f.atLeast} < ${m.truth()}`);
  assert.ok(f.why.some((w) => /policy hourly's run of .* UTC is not kept \(between s2 and s4\)/.test(w)), f.why.join(' | '));
  // Never higher, whichever one goes; exact only when it is the real size.
  for (const gone of ['s1', 's2', 's3', 's4']) {
    const x = modelRepo(); takeFour(x); x.drop(gone);
    const g = x.formula();
    assert.ok(g.atLeast <= x.truth(), `${gone} deleted: ${g.atLeast} ≤ ${x.truth()}`);
    assert.ok(g.total === null || g.total === x.truth(), `${gone} deleted: exact ${g.total} but the repository holds ${x.truth()}`);
  }
});

test('the base is the oldest SUCCESS snapshot: a partial or failed oldest one makes the size "at least"', () => {
  // s0 newest … s2 oldest. Added 100, 200, 300; totals 5000 (s0), 1000 (s1), 900 (s2).
  const rows = (oldest) => [{ id: 's0', status: 'SUCCESS', start: NOW - 3600000, policy: POLICY }, { id: 's1', status: 'SUCCESS', start: NOW - DAY - 3600000, policy: POLICY },
    { id: 's2', status: oldest, start: NOW - 2 * DAY - 3600000, policy: POLICY }];
  const sizes = new Map([['daily/s0', 100], ['daily/s1', 200], ['daily/s2', 300]]);
  const totals = new Map([['daily/s0', 5000], ['daily/s1', 1000], ['daily/s2', 900]]);
  const okData = { ...dataOf(), snapshots: { daily: rows('SUCCESS') } };
  const ok = VOL.repoBytesOf(okData, sizes, undefined, { totals, shards: shardsFor(okData, sizes, totals) });
  assert.deepEqual([ok.total, ok.notBase], [900 + 200 + 100, 0], 'a successful oldest: the size');
  for (const state of ['PARTIAL', 'FAILED']) {
    const d = { ...dataOf(), snapshots: { daily: rows(state) } };
    const m = VOL.repoBytesOf(d, sizes, undefined, { totals });
    // The base is s1 (the oldest SUCCESS); s2, older, is measured but not added: s1 usually holds what it wrote.
    assert.deepEqual([m.total, m.atLeast, m.notBase, m.counted, m.of], [null, 1000 + 100, 1, 3, 3], `${state} oldest: at least, never the size`);
    assert.match(VOL.repoMeasureText(m, String), /the oldest kept snapshot is not successful/);
    const f = B.backupDisk({ data: d, sizes, totals, capacity: 10000, lines: LINES, now: NOW });
    assert.deepEqual([f.state, f.size, f.free, f.usedPct, f.freeAtMost], ['part', null, null, null, 10000 - 1100], `${state} oldest: no free or used %, free at most capacity − at least`);
  }
  // No successful snapshot at all: what each added, at least.
  const none = VOL.repoBytesOf({ ...dataOf(), snapshots: { daily: rows('FAILED').map((r) => ({ ...r, status: 'FAILED' })) } }, sizes, undefined, { totals });
  assert.deepEqual([none.total, none.atLeast, none.notBase], [null, 600, 1]);
  // Reports' own measuring asks the base's total, not the failed oldest's.
  return (async () => {
    const asked = [];
    const cl = { snapshotStatus: async (_, id) => { asked.push(id); return { snapshots: [{ stats: { incremental: { size_in_bytes: 1 }, total: { size_in_bytes: 10 } } }] }; } };
    const cache = new Map([['daily/s0', 1], ['daily/s1', 1], ['daily/s2', 1]]);
    const shards = new Map([['daily/s0', { i: [1, 1] }], ['daily/s1', { i: [1, 1] }], ['daily/s2', { i: [1, 1] }]]);
    const m = await VOL.measureRepoBytes(cl, { ...dataOf(), snapshots: { daily: rows('PARTIAL') } }, { cache, shards });
    assert.deepEqual([asked, m.total, m.atLeast], [['s1'], null, 10 + 1], "s1's total and s0's added; s2's not");
    // A snapshot measured before without its per-shard figures is asked again for them, once.
    asked.length = 0;
    const again = new Map([['daily/s0', 1], ['daily/s1', 1], ['daily/s2', 1]]);
    await VOL.measureRepoBytes(cl, { ...dataOf(), snapshots: { daily: rows('PARTIAL') } }, { cache: again, totals: new Map([['daily/s1', 10]]), shards: new Map() });
    assert.deepEqual(asked.sort(), ['s0', 's1', 's2']);
    const per = new Map();
    await VOL.measureRepoBytes(cl, { ...dataOf(), snapshots: { daily: rows('PARTIAL') } }, { cache: again, totals: new Map([['daily/s1', 10]]), shards: per });
    asked.length = 0;
    await VOL.measureRepoBytes(cl, { ...dataOf(), snapshots: { daily: rows('PARTIAL') } }, { cache: again, totals: new Map([['daily/s1', 10]]), shards: per });
    assert.deepEqual([asked, per.get('daily/s0')], [[], null], 'an answer with no per-index sizes is kept as none, not asked for every time');
  })();
});

test('the review\'s case: a partial snapshot whose file the next successful one reuses is not counted twice', () => {
  // P (PARTIAL) wrote a = 100; S (SUCCESS) references a and b, 150 in all, adding b = 50. The repository holds 150.
  const d = { ...dataOf(), snapshots: { daily: [{ id: 'S', status: 'SUCCESS', start: NOW - DAY }, { id: 'P', status: 'PARTIAL', start: NOW - 2 * DAY }] } };
  const m = VOL.repoBytesOf(d, new Map([['daily/P', 100], ['daily/S', 50]]), undefined, { totals: new Map([['daily/P', 100], ['daily/S', 150]]) });
  assert.deepEqual([m.total, m.atLeast, m.notBase], [null, 150, 1], 'at least 150, never 250');
});

/**
 * A model repository the way Elasticsearch keeps one, for the proof (owner 2026-12-04, "exact only
 * when proven"): two indices of two shards; each shard has its current files (new ones appear,
 * merged ones go between snapshots). SLM policies take a snapshot every hour — one policy of both
 * indices, or two policies of one index each (two sets of indices in one repository, at :00 and
 * :30) — and now and then a snapshot is taken by hand (:45). A snapshot saves each of its shards
 * unless that shard fails — all: SUCCESS; some: PARTIAL; none: FAILED — and references every file
 * of each shard it saved. Per shard, what it ADDED is the bytes of the files no kept snapshot had,
 * IN ALL the bytes of its files; a failed shard is 0, 0. Retention deletes the oldest; sometimes
 * one in the middle goes. Deleting one frees the files no kept snapshot references. The real size
 * is the bytes of the files the kept snapshots reference.
 */
function slmModel(seed) {
  let x = seed >>> 0;
  const rnd = () => { x = (x + 0x6D2B79F5) >>> 0; let t = x; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296; };
  const pick = (n) => Math.floor(rnd() * n);
  const HOUR = 3600000, MIN = 60000, T0 = Date.UTC(2026, 0, 1);
  const two = rnd() < 0.4;
  const handRate = rnd() < 0.5 ? 0 : 0.15;
  const middleRate = rnd() < 0.4 ? 0 : 0.1;
  const failRate = rnd() < 0.5 ? 0 : 0.08;
  const keep = 3 + pick(6);
  const bytes = new Map();
  let next = 0;
  const fresh = () => { const f = `f${next++}`; bytes.set(f, 1 + pick(1000)); return f; };
  const SH = [['A', 0], ['A', 1], ['B', 0], ['B', 1]];
  const cur = SH.map(() => [fresh(), fresh()]);
  const kept = [];
  const goneByHand = [];   // starts of snapshots taken by hand and deleted: nothing Elasticsearch reports shows them
  const held = () => new Set(kept.flatMap((s) => s.files));
  const sum = (fs) => fs.reduce((t, f) => t + bytes.get(f), 0);
  let hour = 0, ids = 0;
  const take = (policy, set, start) => {
    const there = held();
    const saved = set.filter(() => rnd() >= failRate);
    const status = saved.length === set.length ? 'SUCCESS' : saved.length ? 'PARTIAL' : 'FAILED';
    const shards = {};
    for (const i of set) shards[SH[i][0]] = shards[SH[i][0]] || [0, 0, 0, 0];
    const files = [];
    for (const i of saved) {
      const [ix, n] = SH[i];
      shards[ix][2 * n] = sum(cur[i].filter((f) => !there.has(f)));
      shards[ix][2 * n + 1] = sum(cur[i]);
      files.push(...cur[i]);
    }
    kept.push({ id: `s${ids++}`, start, status, policy, files, shards, inc: sum(files.filter((f) => !there.has(f))), total: sum(files) });
  };
  const drop = (k) => { const [s] = kept.splice(k, 1); if (!s.policy) goneByHand.push(s.start); };
  const step = () => {
    hour++;
    for (let i = 0; i < SH.length; i++) {
      if (rnd() < 0.5) cur[i].push(fresh());
      if (rnd() < 0.2) cur[i] = [fresh()];
    }
    const at = T0 + hour * HOUR;
    if (two) { take('pa', [0, 1], at + 5000); take('pb', [2, 3], at + 30 * MIN + 5000); } else take('all', [0, 1, 2, 3], at + 5000);
    if (rnd() < handRate) {
      // Data written since the :00 run, then a snapshot by hand: what it adds, the next run reuses.
      for (let i = 0; i < SH.length; i++) if (rnd() < 0.5) cur[i].push(fresh());
      take(null, rnd() < 0.5 ? [0, 1, 2, 3] : [0, 1], at + 45 * MIN);
    }
    while (kept.length > keep) drop(0);
    if (rnd() < middleRate && kept.length > 2) drop(1 + pick(kept.length - 2));
  };
  const slm = two
    ? [{ id: 'pa', policy: { schedule: '0 0 * * * ?' }, modified_date_millis: 0 }, { id: 'pb', policy: { schedule: '0 30 * * * ?' }, modified_date_millis: 0 }]
    : [{ id: 'all', policy: { schedule: '0 0 * * * ?' }, modified_date_millis: 0 }];
  const data = () => ({ reposRead: true, repos: [{ name: 'r', type: 'fs', location: '/m' }], snapshotTotals: { r: { whole: true } },
    snapshots: { r: kept.map((s) => ({ id: s.id, status: s.status, start: s.start, policy: s.policy })) }, slm });
  const sizes = () => new Map(kept.map((s) => [`r/${s.id}`, s.inc]));
  const totals = () => new Map(kept.map((s) => [`r/${s.id}`, s.total]));
  return {
    step, kept,
    truth: () => sum([...held()]),
    /** With the per-shard figures, as the server keeps them. */
    proof: () => VOL.repoBytesOf(data(), sizes(), undefined, { totals: totals(), shards: new Map(kept.map((s) => [`r/${s.id}`, s.shards])) }),
    /** The plain figures alone (the base's total plus each later one's incremental). */
    plain: () => VOL.repoBytesOf(data(), sizes(), undefined, { totals: totals() }),
    /** A snapshot taken by hand after the oldest kept successful one was deleted again: nothing reported shows it. */
    unseen: () => { const b = VOL.baseSnapshot(kept); return !!b && goneByHand.some((t) => t > b.start); },
  };
}

test('across random sequences (SLM schedules, two sets of indices, snapshots by hand, partial and failed ones, deletions in the middle): never above the real bytes, exact only when it is them', () => {
  let exact = 0, atLeast = 0, bySchedule = 0, byShards = 0, byHand = 0, tighter = 0, unseenExact = 0, unseenWrong = 0;
  for (let seed = 1; seed <= 600; seed++) {
    const r = slmModel(seed);
    for (let i = 0; i < 30; i++) {
      r.step();
      const m = r.proof(), p = r.plain(), real = r.truth();
      const at = `seed ${seed} step ${i}: ${r.kept.map((s) => `${s.id}:${s.status}:${s.policy || 'hand'}`).join(' ')}`;
      if (m.total !== null) {
        exact++;
        assert.ok(m.total <= real, `${at}: size ${m.total} > real ${real}`);
        if (r.unseen()) { unseenExact++; if (m.total !== real) unseenWrong++; }
        else assert.equal(m.total, real, `${at}: said exact, ${m.total}, but the repository holds ${real}`);
      }
      if (m.atLeast !== null) { atLeast++; assert.ok(m.atLeast <= real, `${at}: at least ${m.atLeast} > real ${real}`); }
      // The per-shard bound is never below the plain one.
      if (m.atLeast !== null && p.atLeast !== null) {
        assert.ok(m.atLeast >= p.atLeast, `${at}: per shard ${m.atLeast} < plain ${p.atLeast}`);
        if (m.atLeast > p.atLeast) tighter++;
      }
      // Without the per-shard figures a repository with snapshots after its base is never exact.
      const base = VOL.baseSnapshot(VOL.keptSnapshots(r.kept));
      if (base && r.kept[r.kept.length - 1] !== base) assert.equal(p.total, null, `${at}: exact without per-shard figures`);
      const why = (m.why || []).join(' | ');
      if (/is not kept \(/.test(why)) bySchedule++;
      if (/was deleted|more than one set of indices/.test(why)) byShards++;
      if (/taken by hand/.test(why)) byHand++;
    }
  }
  // Every path was taken: exact, "at least" by the schedule, by the per-shard figures, by hand.
  assert.ok(exact > 1000 && atLeast > exact && bySchedule > 50 && byShards > 50 && byHand > 50 && tighter > 50,
    `exact ${exact}, at least ${atLeast}, schedule ${bySchedule}, shards ${byShards}, by hand ${byHand}, tighter ${tighter}`);
  // The one case no figure shows: a snapshot taken by hand and deleted again. Said in the ⓘ; counted here.
  console.log(`# proof model: exact ${exact}; of them after an unseen deleted hand snapshot ${unseenExact}, wrong ${unseenWrong}`);
});

test('a snapshot taken by hand is "at least" while kept; taken and deleted again it leaves nothing to see (the one case not proven)', () => {
  // s0, s1, s2 hourly; m by hand at 2:45 writes c, which s2 reuses.
  const take = (r) => {
    r.take('s0', 1, ['a', 'b']);
    r.take('s1', 2, ['a', 'e']);            // b merged away into e
    r.take('m', 2.75, ['a', 'e', 'c'], null);
    r.take('s2', 3, ['a', 'e', 'c', 'd']);
  };
  const kept = modelRepo(); take(kept);
  const k = kept.formula();
  assert.deepEqual([k.total, k.atLeast <= kept.truth()], [null, true], 'kept: "at least"');
  assert.ok(k.why.some((w) => /a snapshot taken by hand after the oldest kept one cannot be checked/.test(w)), k.why.join(' | '));
  // Deleted: what Elasticsearch reports is the same as if m had never been, yet s2 holds c.
  const gone = modelRepo(); take(gone); gone.drop('m');
  const g = gone.formula();
  assert.deepEqual([g.total, gone.truth()], [240, 270], 'the figure is 30 short and every check passes: said in the ⓘ');
  assert.match(VOL.repoProofText(g), /taken by hand and deleted again/);
});

test('snapshots of different indices in one repository: the figure is lower, never higher, and says so', () => {
  // Two sets of indices in one repository: set A writes a, b, e; set B writes c, d.
  const indexOf = (n) => (['c', 'd'].includes(n) ? 'B' : 'A');
  for (const gone of ['p1', 'p2', 'p3', 'p4', 'p5']) {
    const r = modelRepo(indexOf);
    r.take('p1', 1, ['a']);          // A
    r.take('p2', 2, ['c']);          // B
    r.take('p3', 3, ['a', 'b']);     // A
    r.take('p4', 4, ['c', 'd']);     // B
    r.take('p5', 5, ['a', 'b', 'e']); // A
    r.drop(gone);
    const m = r.formula();
    assert.ok(m.atLeast <= r.truth(), `${gone} deleted: ${m.atLeast} ≤ ${r.truth()}`);
    assert.ok(m.total === null || m.total === r.truth(), `${gone} deleted: exact ${m.total} but the repository holds ${r.truth()}`);
  }
  // B's oldest deleted by its own retention: p4's per-shard figures show files from a snapshot no
  // longer kept, so "at least". The plain sum (p4's added bytes alone) is too low; the per-shard
  // bound counts p4's whole size, here the real one — still not said to be exact.
  const r = modelRepo(indexOf);
  r.take('p1', 1, ['a']); r.take('p2', 2, ['c']); r.take('p3', 3, ['a', 'b']); r.take('p4', 4, ['c', 'd']);
  r.drop('p2');
  const m = r.formula();
  assert.deepEqual([m.total, m.atLeast, r.truth()], [null, 250, 250]);
  assert.ok(m.why.some((w) => /more than one set of indices \(p4 has indices the oldest kept snapshot has not/.test(w)), m.why.join(' | '));
  assert.ok(m.checks.some((c) => !c.ok && /per-index sizes show no file from a deleted snapshot/.test(c.what)));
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
  const shards = shardsFor(twin, sizes, totals);
  assert.equal(VOL.repoBytesOf(twin, sizes, undefined, { totals, shards }).total, 6 * GiB, 'counted once: 4 + 1 + 1');
  assert.equal(VOL.repoBytesOf(twin, sizes, undefined, { only: 'daily-ro', totals, shards }).total, 6 * GiB, 'on its own it still has its size');
  const f = B.backupDisk({ data: twin, sizes, totals, shards, capacity: 12 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([f.size, f.usedPct], [6 * GiB, 50], 'against the capacity once');
  assert.equal(B.addedLastDays(twin, sizes, NOW).bytes, 2 * GiB, 'added once');
});

test('free, used % and the level follow the capacity; over it, nothing is free', () => {
  const d = dataOf({ days: 10 });
  const sizes = sizesFor(d, () => 100 * GiB);
  const totals = oldestTotals(d, 100 * GiB);
  const shards = shardsFor(d, sizes, totals);
  const f = B.backupDisk({ data: d, sizes, totals, shards, capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.equal(f.state, 'full');
  assert.equal(f.size, 1000 * GiB);
  assert.equal(f.free, 250 * GiB);
  assert.equal(f.usedPct, 80);
  assert.equal(f.level, 'high');
  assert.equal(B.levelClass(f.level), 'low', 'High is amber, as on the node disk');
  const crit = B.backupDisk({ data: d, sizes, totals, shards, capacity: 1100 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([crit.level, B.levelClass(crit.level)], ['critical', 'high'], 'Critical is red');
  const ok = B.backupDisk({ data: d, sizes, totals, shards, capacity: 2000 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([ok.usedPct, ok.level, B.levelClass(ok.level)], [50, null, 'ok']);
  const over = B.backupDisk({ data: d, sizes, totals, shards, capacity: 900 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([over.free, over.lasts], [-100 * GiB, 0], 'over the capacity: no free space, lasts 0');
  // The same figures not proven (no per-shard figures yet): at least 1000 GiB, so free at most 250 GiB
  // and lasts at most 2 days at 100 GiB a day — no used %, no level.
  const low = B.backupDisk({ data: d, sizes, totals, capacity: 1250 * GiB, lines: LINES, now: NOW });
  assert.deepEqual([low.state, low.size, low.free, low.usedPct, low.level, low.freeAtMost, low.lastsAtMost],
    ['part', null, null, null, null, 250 * GiB, Math.floor(250 / 100)]);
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
  const sz = sizesFor(d, () => 10 * GiB), tt = oldestTotals(d, 10 * GiB);
  const f = B.backupDisk({ data: d, sizes: sz, totals: tt, shards: shardsFor(d, sz, tt), capacity: 170 * GiB, lines: LINES, now: NOW });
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
  const shards = shardsFor(d, sizes, totals);
  const none = B.backupDisk({ data: d, sizes, totals, shards, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([none.state, none.size, none.free, none.usedPct, none.level, none.lasts], ['noCapacity', 4 * GiB, null, null, null, null]);
  const s3 = dataOf({ days: 4, type: 's3' });
  const obj = B.backupDisk({ data: s3, sizes, totals, shards, capacity: null, lines: LINES, now: NOW });
  assert.deepEqual([obj.state, obj.objectOnly, obj.usedPct], ['object', true, null], 'object storage: no bar without a capacity');
  assert.equal(B.backupDisk({ data: s3, sizes, totals, shards, capacity: 8 * GiB, lines: LINES, now: NOW }).state, 'full', 'a quota set: the bar is drawn');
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
  assert.deepEqual(whole, { def: VOL.REPO_SIZE_DEF, bytes: 1500, atLeast: null, counted: 3, failed: 0, sizesAt: 1000, why: null });
  const part = VOL.repoShareData({ total: null, atLeast: 1100, counted: 3, failed: 0, notBase: 1 }, 1000);
  assert.deepEqual([part.bytes, part.atLeast], [null, 1100], 'an "at least" is shared, so it replaces an exact size shared before');
  const none = VOL.repoShareData({ total: null, atLeast: null, counted: 0, failed: 2 }, NaN);
  assert.deepEqual([none.bytes, none.atLeast, none.sizesAt], [null, null, null]);
});

test('"at least" because the oldest kept snapshot failed says so, and does not send anyone to Measure', () => {
  const d = { ...dataOf(), snapshots: { daily: [{ id: 'S', status: 'SUCCESS', start: NOW - DAY }, { id: 'P', status: 'FAILED', start: NOW - 2 * DAY }] } };
  const m = VOL.repoBytesOf(d, new Map([['daily/P', 100], ['daily/S', 50]]), undefined, { totals: new Map([['daily/S', 150]]) });
  assert.equal(VOL.repoMeasureLeft(m), false, 'every snapshot is measured: measuring again changes nothing');
  assert.match(VOL.repoMeasureText(m, String), /^at least 150 · the oldest kept snapshot is not successful/);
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
