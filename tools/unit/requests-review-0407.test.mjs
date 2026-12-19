/**
 * The 0.3.106 review (feat/requests-ui-0407): each finding has a test here that failed before its
 * fix. Summary's address, the Daily volume ring and Top 10 with a record that could not be
 * read, the one shard split, the not-green list's rows, and the heap line. (The hover view's tests
 * went with it in 0.3.114; the expanded row's are in tools/behaviour-check.mjs.)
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
const NS = await at('ui/js/pages/shards.js');
const RO = await at('ui/js/reports/overview.js');
const CO = await at('ui/js/pages/overview.js');
const PS = await at('ui/js/play/status.js');

/* ---- 1. an address that names a cluster is obeyed on arrival, and an unknown one is said ---- */

test("Summary: arriving at #/shards/A moves the chooser to A, even when A was this page's last address", () => {
  // On A, then away (Indices), B chosen there, then a bookmark / Back to #/shards/A.
  assert.deepEqual(NS.addressChoice('#/shards/A', { lastAddr: '#/shards/A', arriving: true, selected: 'B', known: ['A', 'B'] }), { select: 'A' });
  // Within one visit, the page's own address put back by the shell is not a choice.
  assert.equal(NS.addressChoice('#/shards/A', { lastAddr: '#/shards/A', arriving: false, selected: 'B', known: ['A', 'B'] }), null);
  assert.equal(NS.addressChoice('#/shards/A', { arriving: true, selected: 'A', known: ['A', 'B'] }), null);
  assert.equal(NS.addressChoice('#/shards', { arriving: true, selected: 'A', known: ['A'] }), null);
});

test('Summary: an address naming a cluster that is not known is said, not replaced by the chosen one', () => {
  assert.deepEqual(NS.addressChoice('#/shards/gone', { arriving: true, selected: 'A', known: ['A', 'B'] }), { unknown: 'gone' });
  assert.deepEqual(NS.addressChoice('#/shards/gone', { lastAddr: '#/shards/A', arriving: false, selected: 'A', known: ['A'] }), { unknown: 'gone' });
});

test('Summary: a switched-off cluster in the address is named as switched off, not as unknown', () => {
  const all = [{ id: 'A', name: 'Alpha', enabled: true }, { id: 'off1', name: 'Old East', enabled: false }];
  const off = NS.unknownNotice('off1', all);
  assert.match(off.title, /“Old East” is switched off/);
  assert.match(off.detail, /disabled in the configuration/);
  const gone = NS.unknownNotice('gone', all);
  assert.equal(gone.title, 'No cluster “gone” here');
  assert.match(gone.detail, /not configured, or that your account cannot see/);
  assert.equal(NS.unknownNotice('gone', null).title, 'No cluster “gone” here');
});

/* ---- 2. a daily record that could not be read is said so, never "no daily record" ---- */

const vrow = (o) => ({ record: null, recordError: null, why: null, lasts: null, waiting: false, data: {}, plan: {}, ...o });

test('the ring: a record that could not be read names the error, apart from a cluster with no record', () => {
  const d = RO.donutSlices([
    vrow({ cluster: { id: 'x', name: 'x' }, recordError: 'timeout after 30 s' }),
    vrow({ cluster: { id: 'y', name: 'y' } }),
  ], '30d', { today: '2026-11-24' });
  const x = d.none.find((n) => n.name === 'x');
  assert.match(x.why, /could not be read: timeout after 30 s/);
  assert.equal(d.none.find((n) => n.name === 'y').why, 'no daily record');
  const note = RO.noneNote(d.none);
  assert.match(note, /x: the daily record could not be read: timeout after 30 s/);
  assert.match(note, /y has no daily record for this period/);
  assert.ok(!/x[^·]*no daily record/.test(note), `x is not said to have no record: ${note}`);
});

test('Top 10: a record that could not be read is named as such, not as "fewer than 14 complete days"', () => {
  const items = RO.changeItems([
    vrow({ cluster: { id: 'x', name: 'x' }, recordError: 'HTTP 503' }),
    vrow({ cluster: { id: 'y', name: 'y' } }),
  ], '2026-11-24');
  const n = RO.notRankedNote(items);
  assert.match(n.text, /could not be read[^·]*: x/);
  assert.ok(!/fewer than 14 complete days[^·]*\bx\b/.test(n.text), n.text);
  assert.match(n.title, /x: the daily record could not be read: HTTP 503/);
  assert.match(n.title, /y: no daily record/);
});

/* ---- 7. Top 10 ranks the last 7 and the 7 before them of the COMPLETE days there are ---- */

const V = await at('ui/js/core/volume-daily.js');
const GB = 1024 ** 3;
const T7 = '2026-11-24';
const rec7 = (n, f, extra = () => ({})) => ({ days: Array.from({ length: n }, (_, i) => ({ day: V.addDays(T7, -(i + 1)), final: true, docs: 10, eventBytes: f(i + 1), ...extra(i + 1) })) });

test('Top 10: yesterday not final yet still ranks, on the 14 complete days before it, and says which days', () => {
  // Day 1 (yesterday) not final; days 2–8 at 12 GB, days 9–15 at 10 GB.
  const r = rec7(20, (i) => (i <= 8 ? 12 * GB : 10 * GB), (i) => (i === 1 ? { final: false } : {}));
  const ch = V.avgChange(r, { today: T7 });
  assert.equal(ch.ranked, true, ch.why);
  assert.equal(ch.cur, 12 * GB);
  assert.equal(ch.prev, 10 * GB);
  assert.deepEqual([ch.curFrom, ch.curTo, ch.prevFrom, ch.prevTo], ['2026-11-16', '2026-11-22', '2026-11-09', '2026-11-15']);
  assert.deepEqual(ch.leftOut, ['2026-11-23'], 'yesterday is named as left out');
  // A gap in the earlier week: the 7 before are the 7 complete days that exist, reaching one day further back.
  const gap = rec7(20, () => GB);
  gap.days[9].eventBytes = null;
  const g = V.avgChange(gap, { today: T7 });
  assert.equal(g.ranked, true, g.why);
  assert.equal(g.prevFrom, '2026-11-09');
  assert.deepEqual(g.leftOut, ['2026-11-14']);
  // Fewer than 14 complete days in the look-back: not ranked, with the count.
  const few = V.avgChange(rec7(14, () => GB, (i) => (i === 1 ? { final: false } : {})), { today: T7 });
  assert.equal(few.ranked, false);
  assert.equal(few.have, 13);
  assert.match(few.why, /fewer than 14 complete days \(13 of 14/);
});

test('Top 10: the card says which days it compares', () => {
  const r = rec7(20, (i) => (i <= 8 ? 12 * GB : 10 * GB), (i) => (i === 1 ? { final: false } : {}));
  const items = [{ name: 'a', ch: V.avgChange(r, { today: T7 }) }, { name: 'b', ch: V.avgChange(r, { today: T7 }) }];
  const line = RO.daysUsedLine(items);
  assert.match(line, /16–22 Nov against 9–15 Nov/);
  assert.match(line, /23 Nov left out/);
});

/* ---- 3. one shard split: cluster health's (core/cluster-detail.js shardAllocation) everywhere ---- */

const CD = await at('ui/js/core/cluster-detail.js');
const HEALTH = { status: 'yellow', active_shards: 100, relocating_shards: 1, initializing_shards: 2, unassigned_shards: 3, active_shards_percent_as_number: 95.2 };

test("Summary's allocation card reads cluster health's split, not the shard listing's", () => {
  const a = CD.shardAllocation(HEALTH);
  // Listing not read yet (no rows): the card still has health's figures, initialising counted.
  const m = NS.shardMix([], { health: HEALTH });
  assert.equal(m.total, a.total, 'the whole is active + initialising + unassigned (105), not active + unassigned');
  assert.deepEqual([m.assigned, m.moving, m.unassigned], [a.assigned, a.moving, a.unassigned]);
  // A listing of 4 rows does not replace the cluster's own count.
  const rows = [{ state: 'STARTED' }, { state: 'STARTED' }, { state: 'STARTED' }, { state: 'UNASSIGNED' }];
  assert.equal(NS.shardMix(rows, { health: HEALTH }).total, a.total);
});

test('Summary: health not read yet says "not read yet", never "all assigned" beside zero tiles', () => {
  const m = NS.shardMix([], {});
  assert.equal(m.known, false);
  assert.match(m.sub, /not read yet/);
  assert.ok(!/all assigned/.test(m.sub));
  const calm = NS.shardMix([], { health: { status: 'green', active_shards: 102, relocating_shards: 0, initializing_shards: 0, unassigned_shards: 0 } });
  assert.equal(calm.sub, 'all assigned');
  assert.equal(calm.assigned, 102);
});

// The "Unassigned" sort and Play's count read shardAllocation too, but for every health the app can
// hold they equal the raw unassigned_shards they read before, so no assertion of them could fail on
// that code. The ones kept below (a health without active_shards) guard a later regression instead:
// a split that returned null for such a health made both null (fixed in db71ece).
test('the Clusters list sorts "Shards" by the same whole as every card', () => {
  const a = CD.shardAllocation(HEALTH);
  const r = { c: { id: 'x', name: 'x' }, d: { health: HEALTH }, cl: null };
  assert.equal(CO.SORTS.shards.get(r), a.total, 'all shards, initialising and unassigned too: not active_shards alone');
  assert.equal(CO.SORTS.shards.get({ c: { id: 'y' }, d: {}, cl: null }), null, 'not read is unknown, not 0');
});

/* ---- 6. the not-green list under its button shows what fits ---- */

test('problemRows: the not-green list shows what fits under its button, at least three', () => {
  assert.equal(CO.problemRows(600), Math.floor((600 - 92) / 29));
  assert.equal(CO.problemRows(50), 3);
});

test('the hover view is gone (0.3.114): no placement, fitting, idle close or hover switch is left', () => {
  for (const k of ['hoverPlacement', 'fitRows', 'idleCloser', 'HOVER_IDLE_MS', 'HOVER_NODES', 'setHoverIdleMs', 'onKey']) assert.equal(CO[k], undefined, k);
  assert.equal(CO.DETAIL_NODES, 10, 'the expanded row lists the busiest 10 nodes');
});

/* ---- 9. the old "open every row" choice and the hover switch are dropped from what is stored ---- */

const CV = await at('ui/js/core/cluster-view.js');

test('a stored "expand" choice is dropped harmlessly; nothing reads or writes it', () => {
  assert.equal(CV.expandByDefault, undefined);
  assert.equal(CV.setExpandByDefault, undefined);
  const p = CV.sanitizePrefs({ expand: true, columns: { order: ['name', 'health'] } });
  assert.ok(!('expand' in p), 'not carried into the preferences');
  assert.deepEqual(p.columns.order, ['name', 'health'], 'the rest of what was stored is kept');
  assert.ok(!('expand' in CV.resetColumns({ expand: true })));
});

test('a stored "hover" switch (0.3.112) is dropped harmlessly; the hover view has no switch left', () => {
  assert.equal(CV.hoverViewOn, undefined);
  assert.equal(CV.setHoverView, undefined);
  const p = CV.sanitizePrefs({ hover: false, columns: { order: ['name', 'health'] } });
  assert.ok(!('hover' in p), 'not carried into the preferences');
  assert.deepEqual(p.columns.order, ['name', 'health']);
});

/* ---- 10. the heap's red line is the High alert's: over 85 %, not at it ---- */

const NSC = await at('ui/js/core/nodes-shards.js');
const AR = await at('ui/js/core/alert-rules.js');
const COMMON = await at('ui/js/pages/common.js');

test('heap at exactly 85 % is amber, as the High alert does not count it; over 85 % is red', () => {
  assert.equal(AR.heapOverHigh(85), false);
  assert.equal(NSC.usageLevel(85, 'heap'), 'warn', 'the bar and the alert draw one line');
  assert.equal(NSC.usageLevel(85.1, 'heap'), 'crit');
  for (const p of [74.9, 75, 80, 84.9, 85, 85.01, 90]) {
    assert.equal(NSC.usageLevel(p, 'heap') === 'crit', AR.heapOverHigh(p), `${p} %`);
  }
  assert.throws(() => NSC.usageLevel(90, 'disk'), /diskState/, 'disk keeps its own lines, in alert-tuning.js diskState');
  assert.match(COMMON.HEAP_TITLE, /red above 85 %/);
  assert.ok(!/red from 85/.test(COMMON.HEAP_TITLE), COMMON.HEAP_TITLE);
});

/* ---- 3, again: a health with no active_shards (one built from Zabbix items) keeps what it does say ---- */

const ZH = { status: 'red', number_of_nodes: 3, unassigned_shards: 3, initializing_shards: 1, relocating_shards: 0, active_shards_percent_as_number: 92 };
const CB = await at('ui/js/core/cluster-boxes.js');

test('a health without active_shards: unassigned and moving are known, assigned and the whole are not (never 0)', () => {
  const a = CD.shardAllocation(ZH);
  assert.ok(a, 'not "not read": the health was read');
  assert.deepEqual([a.unassigned, a.moving, a.initializing], [3, 1, 1]);
  assert.deepEqual([a.active, a.assigned, a.total, a.assignedPct], [null, null, null, null]);
  assert.match(a.noTotal, /active_shards/);
  assert.equal(CD.shardAllocation({ status: 'green' }), null, 'no shard figure at all: unknown');
  // Every reader keeps the figures the health has.
  const r = { c: { id: 'z', name: 'z' }, d: { health: ZH }, cl: null };
  assert.equal(CO.SORTS.unassign.get(r), 3);
  assert.equal(CO.SORTS.shards.get(r), null, 'the whole is not known: sorts with the unknowns');
  const m = NS.shardMix([], { health: ZH });
  assert.deepEqual([m.known, m.unassigned, m.moving, m.total, m.assigned], [true, 3, 1, null, null]);
  assert.equal(m.sub, '3 unassigned');
  const card = CB.shardCard(ZH);
  assert.deepEqual(card.pill, { tone: 'red', text: '3 unassigned' });
  assert.equal(card.figure, null);
  assert.equal(card.total, null);
  const p = PS.clusterStatus({ id: 'z', name: 'z' }, { health: ZH, nodes: [] }, {}).problems.find((q) => q.family === 'health');
  assert.ok(p && p.why.startsWith('3 shards have no node'), JSON.stringify(p));
});

/* ==== second review (ce33e13) ==== */

/* ---- R2-1. a forced re-read that failed: the old record is still drawn, and said to be old ---- */

test('a failed re-read: the row keeps the old record, its time and the error', () => {
  const ent = { loading: false, reply: { days: [] }, error: 'timeout after 30 s', at: Date.UTC(2026, 10, 24, 6, 5) };
  const s = RO.recordStatus(ent.reply, ent);
  assert.deepEqual([s.recordError, s.recordAt, s.waiting], ['timeout after 30 s', ent.at, false]);
  assert.equal(RO.recordStatus(null, null).waiting, true);
});

test('the ring and Top 10 name a cluster drawn from an old record whose last read failed', () => {
  const at = Date.UTC(2026, 10, 24, 6, 5);
  const rows = [
    vrow({ cluster: { id: 'old', name: 'old' }, record: rec7(30, () => GB), recordError: 'timeout after 30 s', recordAt: at }),
    vrow({ cluster: { id: 'fine', name: 'fine' }, record: rec7(30, () => GB) }),
  ];
  const d = RO.donutSlices(rows, '30d', { today: T7 });
  assert.equal(d.slices.length, 2, 'the old figures are still drawn');
  assert.deepEqual(d.stale.map((x) => x.name), ['old']);
  const line = RO.staleLine(d.stale);
  assert.match(line, /old: showing the record read at \d{2}:\d{2}; the last read failed: timeout after 30 s/);
  const items = RO.changeItems(rows, T7);
  assert.deepEqual(items.filter((x) => x.stale).map((x) => x.name), ['old']);
  assert.equal(RO.staleLine(items.filter((x) => x.stale).map((x) => x.stale)), line, 'one wording for both');
});

/* ---- R2-2. a healthy Zabbix-fed cluster (no active_shards, 0 unassigned, 0 moving) is not "All assigned" ---- */

test('0 unassigned and 0 moving with no total: "None unassigned" on the card, the same words on Summary', () => {
  const calmZ = { status: 'green', unassigned_shards: 0, initializing_shards: 0, relocating_shards: 0 };
  const card = CB.shardCard(calmZ);
  assert.deepEqual(card.pill, { tone: 'green', text: 'None unassigned' });
  const m = NS.shardMix([], { health: calmZ });
  assert.equal(m.sub, 'none unassigned');
  assert.equal(card.pill.text.toLowerCase(), m.sub, 'one wording');
  assert.equal(CD.shardSummary(CD.shardAllocation(calmZ)), 'none unassigned');
  // With the whole known it is all assigned, on both.
  const full = { status: 'green', active_shards: 10, unassigned_shards: 0, initializing_shards: 0, relocating_shards: 0 };
  assert.equal(CB.shardCard(full).pill.text.toLowerCase(), NS.shardMix([], { health: full }).sub);
});

/* ---- R2-5. Top 10: one mean, the tooltip's reasons, the days on the row, "no record" apart ---- */

test('Top 10 averages are eventMean, the mean eventWindow takes too', () => {
  const r = rec7(20, (i) => (i <= 8 ? 12 * GB : 10 * GB), (i) => (i === 1 ? { final: false } : {}));
  const ch = V.avgChange(r, { today: T7 });
  const cur = r.days.filter((d) => d.day >= ch.curFrom && d.day <= ch.curTo);
  assert.equal(ch.cur, V.eventMean(cur).value);
  const w = V.eventWindow(r, 7, { today: T7 });
  assert.equal(w.value, V.eventMean(r.days.filter((d) => d.day >= w.from && d.day <= w.to)).value);
});

test('the Top 10 average column names both reasons it can differ from By cluster: not final, and not measured', () => {
  assert.match(RO.TOP_AVG_TITLE, /not final/);
  assert.match(RO.TOP_AVG_TITLE, /not measured/);
});

test('clusters on different windows: each row says, in its text, how many days it left out', () => {
  const a = rec7(20, () => GB);
  const b = rec7(20, () => 2 * GB, (i) => (i === 1 ? { final: false } : {}));
  const card = RO.changesCard([
    vrow({ cluster: { id: 'a', name: 'a' }, record: a }),
    vrow({ cluster: { id: 'b', name: 'b' }, record: b }),
  ], T7);
  const row = card.querySelector('.rp-ch[data-cluster="b"]');
  assert.ok(row, 'b is ranked');
  assert.match(row.textContent, /1 day left out/);
  assert.ok(!/left out/.test(card.querySelector('.rp-ch[data-cluster="a"]').textContent), 'a left nothing out');
});

test('not ranked: no daily record is its own clause, not one of "fewer than 14 complete days"', () => {
  const short = V.avgChange(rec7(10, () => GB), { today: T7 });
  const n = RO.notRankedNote([{ name: 'y', ch: null, why: 'no daily record' }, { name: 'z', ch: short }]);
  assert.match(n.text, /1 cluster has no daily record: y/);
  assert.match(n.text, /fewer than 14 complete days[^·]*z \(10 of 14\)/);
  assert.ok(!/fewer than 14 complete days[^·]*\by\b/.test(n.text), n.text);
});

/* ---- 0.3.112: Show all dangling indices; 0.3.114: the card shows only their count ---- */

test('dangling indices (0.3.114): the card says a count that opens the dialog, "no dangling indices", or that they could not be read', () => {
  const at = Date.now();
  const three = { indices: [1, 2, 3].map((i) => ({ index_name: `lost-${i}`, index_uuid: `u-${i}` })), answered: 3, failed: 0, at };
  assert.deepEqual(NS.danglingLine(three, null), { kind: 'some', count: 3, text: '3 dangling indices', warn: null });
  assert.equal(NS.danglingLine({ ...three, indices: three.indices.slice(0, 1) }, null).text, '1 dangling index');
  assert.deepEqual(NS.danglingLine({ indices: [], answered: 3, failed: 0, at }, null), { kind: 'none', text: 'no dangling indices', warn: null });
  // Some nodes did not answer: zero found is not "none", and a count is a lower bound.
  const partZero = NS.danglingLine({ indices: [], answered: 2, failed: 1, at }, null);
  assert.equal(partZero.text, 'no dangling indices found');
  assert.match(partZero.warn, /1 node did not answer, so there may be some/);
  assert.match(NS.danglingLine({ ...three, failed: 2 }, null).warn, /2 nodes did not answer, so there may be more/);
  // Unknown is not zero.
  const unread = NS.danglingLine(null, { problem: { why: 'GET /_dangling answered 403' } });
  assert.equal(unread.kind, 'unread');
  assert.equal(unread.text, 'Dangling indices could not be read');
  assert.equal(unread.note, 'GET /_dangling answered 403');
  assert.equal(NS.danglingLine(null, null).kind, 'unchecked');
  assert.equal(NS.danglingLine(null, { inflight: true }).kind, 'checking');
  assert.ok(!('DANGLING_CAP' in NS), 'the card no longer lists names');
});

test('dangling indices: the dialog lists all, in four columns', async () => {
  const indices = Array.from({ length: 33 }, (_, i) => ({ index_name: `lost-${i}`, index_uuid: `u-${i}`, creation_date_millis: 1738368000000, node_ids: ['n1'] }));
  const shown = NS.danglingDialog({ id: 'c1', name: 'prod' }, { indices, answered: 3, failed: 0, at: Date.now() });
  const m = document.querySelector('.modal-overlay .modal');
  assert.ok(m, 'no dialog');
  assert.equal(m.querySelectorAll('tbody tr').length, 33);
  assert.deepEqual([...m.querySelectorAll('thead th')].map((th) => th.textContent), ['Index', 'Created', 'On node', '']);
  assert.match(m.querySelector('tbody tr .ns-name').title, /UUID u-0/, 'the UUID is in the name\'s tooltip, not a column');
  assert.match(m.querySelector('h2').textContent, /Dangling indices · prod/);
  [...m.querySelectorAll('.modal-foot button')].find((b) => b.textContent === 'Close').click();
  assert.equal(await shown, null);
  assert.equal(document.querySelector('.modal-overlay'), null);
});

test('the not-green list goes over its button when the room under it cannot hold three rows (0.3.112)', () => {
  const r = (top) => ({ top, bottom: top + 22 });
  const b = CO.problemPlacement(r(100), 800);
  assert.deepEqual([b.side, b.top, b.rows], ['below', 124, CO.problemRows(800 - 122 - 10)]);
  const a = CO.problemPlacement(r(700), 800);
  assert.equal(a.side, 'above');
  assert.equal(a.bottom, 800 - 700 + 2);
  assert.equal(a.maxHeight, 690);
  assert.ok(a.rows >= 3);
  // Little room either side: the larger, and the list scrolls inside itself (app.css).
  const t = CO.problemPlacement(r(60), 200);
  assert.equal(t.side, 'below');
});
