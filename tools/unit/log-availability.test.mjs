/**
 * Log availability (0.3.98 map; 0.3.103 redesign, owner 2026-11-29): one state per day for the
 * indices of one pattern. Dark green when every live index of the day is also in a SUCCESS
 * snapshot, light green when it is live but not all of it is, blue when only a successful
 * snapshot holds it, grey (Missing) when nothing successful does — a day only partial
 * snapshots name is Missing, and they are named — and hatched, never Missing, when not every
 * snapshot could be read. The periods, tiles and map all come from that one per-day state.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
globalThis.indexedDB = undefined;
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
globalThis.document = { addEventListener() {}, createElement: () => ({ style: {}, classList: { add() {} }, append() {} }), body: { append() {} } };
globalThis.window = { addEventListener() {}, matchMedia: () => ({ matches: false, addEventListener() {} }) };
const at = (p) => import(pathToFileURL(path.join(ROOT, p)).href);
const A = await at('ui/js/core/log-availability.js');

const DAY = 86400000;
const iso = (ms) => new Date(ms).toISOString().slice(0, 10);
const daysFrom = (from, to) => { const out = []; for (let t = Date.parse(`${from}T00:00:00Z`); t <= Date.parse(`${to}T00:00:00Z`); t += DAY) out.push(iso(t)); return out; };
const name = (d, fam = 'logstash') => `${fam}-${d.replace(/-/g, '.')}`;
const dayOf = (n) => { const m = /(\d{4})\.(\d{2})\.(\d{2})/.exec(n); return m ? `${m[1]}-${m[2]}-${m[3]}` : null; };
const idx = (days, fam = 'logstash') => days.map((d) => ({ index: name(d, fam), day: d, docs: 10, size: 100, health: 'green' }));
const snap = (id, status, names, extra = {}) => ({ id, status, indexNames: names, failedIndices: [], failed: 0, start: 1, ...extra });
const snapDays = (id, status, days, extra = {}) => snap(id, status, days.map((d) => name(d)), extra);
const data = (rows, more = {}) => ({ repos: [{ name: 'r1' }], reposRead: true, snapshots: { r1: rows }, snapshotTotals: { r1: { total: rows.length } }, ...more });
const TODAY = '2026-11-26';
const av0 = (o) => A.logAvailability({ dayOf, today: TODAY, pattern: A.DEFAULT_PATTERN, ...o });

test('the five day states: both, live (partly backed up), ok, none, unknown', () => {
  const live = [...idx(daysFrom('2026-11-20', TODAY)), { index: 'logstash-app-2026.11.22', day: '2026-11-22' }];
  const av = av0({
    indices: live,
    data: data([
      snapDays('s-ok', 'SUCCESS', daysFrom('2026-11-10', '2026-11-23')),
      snap('s-app', 'SUCCESS', []),
    ]),
  });
  assert.equal(av.stateOf('2026-11-21'), 'both', 'every live index of the day is in a successful snapshot: dark green');
  assert.equal(av.stateOf('2026-11-22'), 'live', 'logstash-app-2026.11.22 is in no snapshot: light green');
  assert.equal(av.dayInfo('2026-11-22').backed, 1);
  assert.equal(av.dayInfo('2026-11-22').of, 2, '"1 of 2 backed up"');
  assert.equal(av.stateOf('2026-11-24'), 'live', 'live, in no snapshot at all');
  assert.equal(av.stateOf('2026-11-15'), 'ok', 'no live index, a successful snapshot holds it: blue');
  assert.equal(av.stateOf('2026-12-01'), 'future');
  const gap = av0({ indices: idx(['2026-11-25']), data: data([snapDays('s', 'SUCCESS', ['2026-11-20'])]) });
  assert.equal(gap.stateOf('2026-11-22'), 'none', 'nothing holds it: Missing');
  const unk = av0({ indices: idx(['2026-11-25']), data: { repos: [{ name: 'r1' }], reposRead: true, snapshots: {} } });
  assert.equal(unk.stateOf('2026-11-22'), 'unknown');
  assert.match(unk.reasons[0].why, /not read yet/);
  assert.ok(unk.reasons[0].fix, 'every not-known reason names what fixes it');
});

test('backup = SUCCESS snapshots only: a day only partial ones name is Missing, and they are named', () => {
  const av = av0({
    indices: idx(['2026-11-25']),
    data: data([
      snapDays('p1', 'PARTIAL', ['2026-11-20', '2026-11-21'], { failed: 1, failedIndices: [name('2026-11-20')] }),
      snapDays('sf', 'SUCCESS', ['2026-11-22'], { failed: 2, failedIndices: [name('2026-11-22')] }),
      snapDays('f', 'FAILED', ['2026-11-23']),
      snapDays('ip', 'IN_PROGRESS', ['2026-11-25']),
    ]),
  });
  assert.equal(av.stateOf('2026-11-20'), 'none');
  assert.equal(av.stateOf('2026-11-21'), 'none', 'restorable inside a PARTIAL snapshot still does not count');
  assert.equal(av.stateOf('2026-11-22'), 'none', 'SUCCESS with a failed shard is not a successful snapshot');
  assert.equal(av.stateOf('2026-11-23'), 'none');
  assert.equal(av.stateOf('2026-11-25'), 'live', 'a running snapshot does not make the day backed up');
  const p = av.periods.find((x) => x.from === '2026-11-20');
  assert.equal(p.state, 'none');
  assert.equal(p.to, '2026-11-24');
  assert.match(p.why, /named only in snapshots that did not succeed/);
  assert.deepEqual(p.notCounted.map((e) => e.name).sort(), ['f', 'p1', 'sf']);
  const onlyPartial = av0({ indices: idx(['2026-11-25']), data: data([snapDays('p1', 'PARTIAL', ['2026-11-20'], { failed: 1, failedIndices: [] })]) });
  assert.match(onlyPartial.periods[0].why, /^named only in PARTIAL snapshots \(p1\): not counted/);
  assert.match(av.describe('2026-11-20'), /Not counted: named in p1 \(PARTIAL\)/);
  assert.equal(av.dayInfo('2026-11-21').notCounted[0].state, 'PARTIAL');
  assert.equal(av.counts.both + av.counts.ok, 0);
});

test('a successful snapshot outranks a partial one for the same day', () => {
  const av = av0({
    indices: [],
    data: data([snapDays('p', 'PARTIAL', ['2026-11-20'], { failed: 1, failedIndices: [name('2026-11-20')] }), snapDays('s', 'SUCCESS', ['2026-11-20'])]),
  });
  assert.equal(av.stateOf('2026-11-20'), 'ok');
  assert.match(av.describe('2026-11-20'), /in 1 successful snapshot[\s\S]*Not counted: named in p \(PARTIAL\)/);
});

test('not known is never Missing: unread names, a cut listing, an unread repository, switched off, ULM', () => {
  const cat = { id: 'c', status: 'SUCCESS', indexNames: null, failedIndices: null, failed: 0 };
  const cases = [
    [data([snapDays('s', 'SUCCESS', ['2026-11-20']), cat]), /index names not read/],
    [data([snapDays('s', 'SUCCESS', ['2026-11-20'])], { snapshotTotals: { r1: { total: 900 } } }), /only the newest 1 of 900/],
    [{ repos: [{ name: 'r1' }], reposRead: true, snapshots: {} }, /not read yet/],
    [{ repos: [], reposRead: false }, /repository list has not been read/],
    [data([], { switchedOff: { snapshots: true } }), /switched off/],
  ];
  for (const [d, why] of cases) {
    const av = av0({ indices: idx(['2026-11-10']), data: d });
    assert.equal(av.stateOf('2026-11-15'), 'unknown', String(why));
    assert.equal(av.stateOf('2026-11-10'), 'live');
    assert.match(av.reasons.map((r) => r.why).join(' '), why);
    assert.equal(av.counts.none, 0);
  }
  // A partial snapshot with unread names cannot make a day backed up, so it does not make days unknown.
  const pcat = av0({ indices: idx(['2026-11-10']), data: data([{ ...cat, status: 'PARTIAL', failed: 1 }]) });
  assert.equal(pcat.stateOf('2026-11-15'), 'none');
  const ulm = av0({ indices: idx(['2026-11-10']), data: { repos: [], reposRead: true }, ulm: true });
  assert.equal(ulm.stateOf('2026-11-15'), 'unknown');
  assert.match(ulm.reasons[0].why, /ULM/);
  const none = av0({ indices: idx(['2026-11-10']), data: { repos: [], reposRead: true } });
  assert.equal(none.stateOf('2026-11-15'), 'none', 'no repository registered, and that was read: Missing');
  // A live day partly backed up while not every snapshot was read says so.
  const part = av0({ indices: idx(['2026-11-10']), data: data([cat]) });
  assert.match(part.periods.find((p) => p.state === 'live').why, /not every snapshot could be read/);
});

test('periods: runs of one state, boundaries, day counts, and the gap at the end', () => {
  const av = av0({
    indices: idx([...daysFrom('2026-11-01', '2026-11-05'), ...daysFrom('2026-11-10', '2026-11-15')]),
    data: data([snapDays('s1', 'SUCCESS', daysFrom('2026-10-25', '2026-11-03')), snapDays('s2', 'SUCCESS', daysFrom('2026-10-28', '2026-10-30'))]),
  });
  const shape = av.periods.map((p) => [p.from, p.to, p.days, p.state]);
  assert.deepEqual(shape, [
    ['2026-10-25', '2026-10-31', 7, 'ok'],
    ['2026-11-01', '2026-11-03', 3, 'both'],
    ['2026-11-04', '2026-11-05', 2, 'live'],
    ['2026-11-06', '2026-11-09', 4, 'none'],
    ['2026-11-10', '2026-11-15', 6, 'live'],
    ['2026-11-16', '2026-11-25', 10, 'none'], // today, with nothing yet, is not over: not Missing
  ]);
  assert.equal(av.periods.reduce((n, p) => n + p.days, 0), 32, 'every day from the first to yesterday is in one period (today, with nothing yet, is not over)');
  // The counts, the tiles and the periods are one result.
  for (const s of A.STATES) assert.equal(av.counts[s], av.periods.filter((p) => p.state === s).reduce((n, p) => n + p.days, 0), s);
  assert.deepEqual(av.ranges.live, { days: 11, from: '2026-11-01', to: '2026-11-15' });
  assert.deepEqual(av.ranges.backed, { days: 10, from: '2026-10-25', to: '2026-11-03' });
  assert.deepEqual(av.ranges.both, { days: 3, from: '2026-11-01', to: '2026-11-03' });
  assert.deepEqual(av.ranges.none, { days: 14, from: '2026-11-06', to: '2026-11-25' });
  assert.equal(av.periods[0].held.length, 2);
  assert.equal(A.heldText(av.periods[0].held), 's1, s2');
  assert.equal(A.heldText([]), '—');
  assert.equal(A.heldText([{ name: 'a' }, { name: 'b' }, { name: 'c' }]), '3 snapshots (a … c)');
  assert.match(av.periods[5].why, /at the end: no live index since 2026-11-15/);
  assert.match(av.periods[3].why, /no live index, and no successful snapshot holds these days/);
  assert.equal(av.periods[2].live, 2);
  assert.equal(av.periods[2].backed, 0);
  assert.equal(av.gap.newest, '2026-11-15');
  assert.ok(av.periods.every((p, i) => p.n === i));
});

test('a day is the date in the index name, never the run date; undated indices go on no day', () => {
  // A snapshot that ran on 2026-11-25 holding October's indices fills October's days.
  const av = av0({ indices: [{ index: 'logstash-current', day: null }, ...idx([TODAY])], data: data([{ ...snapDays('nov', 'SUCCESS', ['2026-10-12']), start: Date.parse('2026-11-25T01:00:00Z') }]) });
  assert.equal(av.stateOf('2026-10-12'), 'ok');
  assert.equal(av.stateOf('2026-11-25'), 'none');
  assert.equal(av.undated, 1);
  assert.equal(A.logAvailability({ indices: null, data: {}, dayOf, today: TODAY }), null, 'nothing while the index list is unread');
});

test('the pattern decides which indices count, live and inside snapshots', () => {
  const indices = [...idx(['2026-11-20']), ...idx(['2026-11-21'], 'filebeat'), ...idx(['2026-11-22'], 'logstash-app')];
  const rows = data([snap('s', 'SUCCESS', [name('2026-11-21', 'filebeat'), name('2026-11-20')])]);
  const ls = av0({ indices, data: rows });
  assert.equal(ls.stateOf('2026-11-21'), 'none', 'filebeat is not logstash-*');
  assert.equal(ls.stateOf('2026-11-20'), 'both');
  assert.equal(ls.stateOf('2026-11-22'), 'live', 'logstash-app-* is inside logstash-*');
  const fb = av0({ indices, data: rows, pattern: 'filebeat-*' });
  assert.equal(fb.from, '2026-11-21');
  assert.equal(fb.stateOf('2026-11-21'), 'both');
  const all = av0({ indices, data: rows, pattern: A.ALL_DATED });
  assert.equal(all.liveIndices, 3);
  assert.ok(A.patternTest('logstash-*')('logstash-app-2026.11.22'));
  assert.ok(!A.patternTest('logstash-*')('filebeat-2026.11.22'));
  assert.ok(A.patternTest(A.ALL_DATED)('anything'));
  assert.deepEqual(A.rowsOfPattern(indices, 'filebeat-*').map((r) => r.index), ['filebeat-2026.11.21']);
  assert.equal(A.rowsOfPattern(null, 'x'), null);
});

test('families: the name without its date, rest kept; the menu and the family table', () => {
  assert.equal(A.familyOf('logstash-app-2026.11.16', '2026-11-16'), 'logstash-app-*');
  assert.equal(A.familyOf('logstash-2026-11-16', '2026-11-16'), 'logstash-*');
  assert.equal(A.familyOf('logstash-2026.11.16-000001', '2026-11-16'), 'logstash-*-000001');
  assert.equal(A.familyOf('a-2025.01.01-b-2026.11.16', '2026-11-16'), 'a-2025.01.01-b-*', 'the date that was read, not the first one');
  assert.equal(A.familyOf('logstash-app', null), null);
  assert.equal(A.familyOf('logstash-2026.11.16', '2026-02-30'), null);
  const indices = [...idx(['2026-11-20'], 'logstash-acme'), ...idx(['2026-11-21'], 'logstash-beta'), { index: '.kibana', day: null }];
  const d = data([snap('s', 'SUCCESS', [name('2026-10-01', 'filebeat'), name('2026-11-20', 'logstash-acme')])]);
  const o = { indices, data: d, dayOf, today: TODAY };
  assert.deepEqual(A.familiesIn({ ...o, pattern: A.ALL_DATED }), ['filebeat-*', 'logstash-acme-*', 'logstash-beta-*']);
  assert.deepEqual(A.familiesIn({ ...o, pattern: 'logstash-*' }), ['logstash-acme-*', 'logstash-beta-*']);
  assert.deepEqual(A.patternChoices(o), ['logstash-*', 'filebeat-*', 'logstash-acme-*', 'logstash-beta-*', A.ALL_DATED]);
  const rows = A.familyRows({ ...o, pattern: 'logstash-*' });
  assert.deepEqual(rows.map((r) => [r.family, r.shown]), [['logstash-*', true], ['logstash-acme-*', false], ['logstash-beta-*', false]]);
  const acme = rows[1];
  assert.deepEqual(acme.live, { days: 1, from: '2026-11-20', to: '2026-11-20' });
  assert.deepEqual(acme.backed, { days: 1, from: '2026-11-20', to: '2026-11-20' });
  assert.equal(acme.missing, 5, 'its own gap up to yesterday (today is not over)');
  assert.equal(acme.newest, '2026-11-20');
  // The shown row is the page's own result, not a second count.
  const av = av0({ indices, data: d });
  assert.equal(A.familyRows({ ...o, pattern: 'logstash-*' }, av)[0].missing, av.counts.none);
});

test('the day map: 6 months to 5 years back, a dashed square before the first day, blank after today', () => {
  assert.deepEqual(A.monthWindow(6, '2026-11-29'), ['2026-06', '2026-07', '2026-08', '2026-09', '2026-10', '2026-11']);
  assert.equal(A.monthWindow(12, '2026-11-29')[0], '2025-12');
  assert.equal(A.monthWindow(24, '2026-11-29')[0], '2024-12');
  assert.equal(A.monthWindow(48, '2026-11-29')[0], '2022-12');
  assert.equal(A.monthWindow(60, '2026-01-05')[0], '2021-02');
  assert.deepEqual(A.RANGE_CHOICES.map(([n]) => n), [6, 12, 24, 48, 60]);
  assert.equal(A.DEFAULT_RANGE, 6);
  const av = av0({ indices: idx(['2026-11-20', '2026-11-25']), data: { repos: [], reposRead: true } });
  const rows = A.mapMonths(av, 6);
  assert.equal(rows.length, 6);
  const nov = rows[5].cells;
  assert.equal(nov.length, 30);
  assert.equal(nov.find((c) => c.day === '2026-11-19').state, 'pre');
  assert.equal(nov.find((c) => c.day === '2026-11-20').state, 'live');
  assert.equal(nov.find((c) => c.day === '2026-11-22').state, 'none');
  assert.equal(nov.find((c) => c.day === '2026-11-27').state, 'future');
  assert.ok(rows[0].cells.every((c) => c.state === 'pre'));
  assert.equal(A.mapMonths(av, 12).length, 12);
  // The map's cells are the periods' days.
  const drawn = rows.flatMap((r) => r.cells).filter((c) => A.STATES.includes(c.state)).length;
  assert.equal(drawn, av.periods.reduce((n, p) => n + p.days, 0));
});

test('trailing gap: days since the newest live index, flagged past 7, future days ignored', () => {
  assert.deepEqual(A.trailingGap(idx([TODAY]), TODAY), { newest: TODAY, days: 0, stale: false });
  assert.deepEqual(A.trailingGap(idx(['2026-11-19']), TODAY), { newest: '2026-11-19', days: 7, stale: false });
  assert.deepEqual(A.trailingGap(idx(['2026-11-18']), TODAY), { newest: '2026-11-18', days: 8, stale: true });
  assert.deepEqual(A.trailingGap(idx(['2026-11-02', '2026-12-10']), TODAY), { newest: '2026-11-02', days: 24, stale: true });
  assert.equal(A.trailingGap(null, TODAY), null, 'not read is not "no gap"');
  assert.deepEqual(A.trailingGap([{ index: 'x', day: null }], TODAY), { newest: null, days: null, stale: false });
  assert.equal(A.trailingGapText({ newest: '2026-11-02', days: 24 }), 'No live index for 24 days (newest 2026-11-02)');
  assert.equal(A.trailingGapText({ newest: '2026-11-25', days: 1 }), 'No live index for today yet (newest 2026-11-25)');
  assert.equal(A.trailingGapText({ newest: TODAY, days: 0 }), '');
});

test('future-dated days are counted apart and kept off the periods', () => {
  const av = av0({ indices: idx(['2026-11-25', '2026-12-10']), data: { repos: [], reposRead: true } });
  assert.equal(av.to, '2026-12-10');
  assert.equal(av.lastDay, TODAY);
  assert.equal(av.ahead, 1);
  assert.equal(av.stateOf('2026-12-01'), 'future');
  assert.equal(av.stateOf('2026-12-10'), 'live');
  assert.equal(av.periods.at(-1).to, '2026-11-25', 'today with nothing yet is in no period');
  assert.match(av.describe('2026-12-10'), /Dated after today/);
});

test('a date that does not exist, or one far away, cannot stretch or break the days', () => {
  assert.equal(A.realDay('2026-02-29'), false);
  assert.equal(A.realDay('2028-02-29'), true);
  const indices = [...idx(['2026-11-20']), { index: 'logstash-x', day: '2026-13-45' }, { index: 'logstash-a', day: '9999-12-31' }, { index: 'logstash-b', day: '0001-01-01' }];
  const t0 = Date.now();
  const av = av0({ indices, data: data([snapDays('s', 'SUCCESS', ['2026-11-21', '9999-01-01', '2026-04-31'])]) });
  assert.ok(Date.now() - t0 < 1000, 'the walk stays inside the window');
  assert.equal(av.from, '2026-11-20');
  assert.equal(av.badDates, 1);
  assert.equal(av.outside.after, 2);
  assert.equal(av.outside.before, 1);
  assert.equal(av.stateOf('2026-11-21'), 'ok');
});

test('the day panel: live indices, the snapshots that hold them (N of M), names only in snapshots', () => {
  const av = av0({
    indices: [...idx(['2026-11-20']), { index: 'logstash-app-2026.11.20', day: '2026-11-20', docs: null, size: null, health: 'red' }],
    data: data([snapDays('a', 'SUCCESS', ['2026-11-20']), snapDays('b', 'SUCCESS', ['2026-11-18'])]),
  });
  const d = av.dayInfo('2026-11-20');
  assert.equal(d.state, 'live');
  assert.equal(d.live.length, 2);
  assert.deepEqual(d.snaps.map((s) => [s.name, s.holds, s.of]), [['a', 1, 2]]);
  const blue = av.dayInfo('2026-11-18');
  assert.equal(blue.state, 'ok');
  assert.deepEqual(blue.heldOnly, ['logstash-2026.11.18']);
  assert.deepEqual(blue.snaps.map((s) => [s.holds, s.of]), [[1, 1]]);
});

test('review 0.3.103: "Backed up" counts only fully backed-up days, the same days the map colours', () => {
  // 11-22 has two live indices and only one is in a snapshot: light green, so not backed up.
  const live = [...idx(['2026-11-21', '2026-11-22']), { index: 'logstash-app-2026.11.22', day: '2026-11-22' }];
  const av = av0({ indices: live, data: data([snapDays('s', 'SUCCESS', ['2026-11-20', '2026-11-21', '2026-11-22'])]) });
  assert.equal(av.stateOf('2026-11-22'), 'live');
  assert.equal(av.ranges.backed.days, 2, '11-20 (blue) and 11-21 (dark green); not the partly backed 11-22');
  assert.equal(av.ranges.backed.to, '2026-11-21');
});

test('review 0.3.103: today with nothing yet is not over, never Missing', () => {
  const av = av0({ indices: idx(['2026-11-24', '2026-11-25']), data: data([snapDays('s', 'SUCCESS', ['2026-11-24', '2026-11-25'])]) });
  assert.equal(av.stateOf(TODAY), 'pending');
  assert.equal(av.counts.none, 0, 'today is not counted as a Missing day');
  assert.ok(!av.periods.some((p) => p.state === 'none'), 'no Missing period ending today');
  assert.ok(!av.periods.some((p) => p.to === TODAY), 'today is in no period until something holds it');
  const nov = A.mapMonths(av, 1).find((r) => r.ym === '2026-11');
  assert.equal(nov.cells.find((c) => c.day === TODAY).state, 'pending');
  const withToday = av0({ indices: idx(['2026-11-25', TODAY]), data: data([]) });
  assert.equal(withToday.stateOf(TODAY), 'live', 'once today has an index it is a day like any other');
});
