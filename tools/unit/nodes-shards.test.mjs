/**
 * What the Nodes & shards page decides before it draws (core/nodes-shards.js): how a shard
 * population splits, which indices are hidden and when they show anyway, the usage levels
 * the bars are coloured by, and how a load average becomes a bar — or does not.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { isHiddenIndex, wantsHidden, visibleShards, USAGE_THRESHOLDS, usageLevel, loadPercent, coresByNode,
  diskUse, danglingAnswer, danglingProblem, fullestNode, diskRing, tickDelay, tickDue } =
  await import(pathToFileURL(path.join(ROOT, 'ui/js/core/nodes-shards.js')).href);

const rows = [
  { index: 'logstash-a', state: 'STARTED' },
  { index: 'logstash-a', state: 'STARTED' },
  { index: 'logstash-b', state: 'RELOCATING' },
  { index: 'logstash-b', state: 'initializing' },
  { index: 'logstash-c', state: 'UNASSIGNED' },
  { index: '.kibana_1', state: 'STARTED' },
  { index: '.security-7', state: 'STARTED' },
];

test('hidden indices are the ones whose name starts with "."', () => {
  assert.equal(isHiddenIndex('.kibana_1'), true);
  assert.equal(isHiddenIndex('logstash-2026.11.14'), false);
  assert.equal(isHiddenIndex(''), false);
  assert.equal(isHiddenIndex(null), false);
});

test('hidden indices are wanted when the box is ticked or the filter starts with "."', () => {
  assert.equal(wantsHidden(false, ''), false);
  assert.equal(wantsHidden(true, ''), true);
  assert.equal(wantsHidden(false, '.kib'), true);
  assert.equal(wantsHidden(false, '  .kib'), true);
  assert.equal(wantsHidden(false, 'kib.'), false);
});

test('visibleShards keeps hidden indices out by default and counts them', () => {
  const off = visibleShards(rows, false, '');
  assert.equal(off.rows.length, 5);
  assert.equal(off.hidden, 2);
  assert.ok(off.rows.every((r) => !r.index.startsWith('.')));
  const on = visibleShards(rows, true, '');
  assert.equal(on.rows.length, 7);
  assert.equal(on.hidden, 0);
  const asked = visibleShards(rows, false, '.sec');
  assert.equal(asked.rows.length, 7, 'a "." filter is asking for them');
  assert.equal(asked.hidden, 0);
});

test('usage levels: heap amber from 75, red above 85 (the High alert\'s line); everything else at the disk watermark shape 80/90', () => {
  assert.deepEqual(USAGE_THRESHOLDS.heap, { warn: 75, crit: 85 });
  assert.deepEqual(USAGE_THRESHOLDS.disk, { warn: 80, crit: 90 });
  assert.equal(usageLevel(74.9, 'heap'), 'ok');
  assert.equal(usageLevel(75, 'heap'), 'warn');
  assert.equal(usageLevel(85, 'heap'), 'warn');
  assert.equal(usageLevel(85.1, 'heap'), 'crit');
  assert.equal(usageLevel(79, 'disk'), 'ok');
  assert.equal(usageLevel(80, 'disk'), 'warn');
  assert.equal(usageLevel(90, 'disk'), 'crit');
  assert.equal(usageLevel(80), 'warn', 'disk is the default kind');
  assert.equal(usageLevel(80, 'no-such-kind'), 'warn', 'an unknown kind reads as disk');
});

test('usage level of an unknown figure is null, not ok and not zero', () => {
  assert.equal(usageLevel(NaN), null);
  assert.equal(usageLevel(''), null);
  assert.equal(usageLevel(null), null);
  assert.equal(usageLevel('61', 'heap'), 'ok', 'a _cat string is a number');
});

test('loadPercent is load over cores, capped at 100', () => {
  assert.equal(loadPercent('3.55', 4), 88.75);
  assert.equal(loadPercent(2, 4), 50);
  assert.equal(loadPercent('9.5', 4), 100, 'capped');
  assert.equal(loadPercent(0, 4), 0, 'an idle node is a real zero');
});

test('loadPercent is null when the load or the core count is not known', () => {
  assert.equal(loadPercent('', 4), null);
  assert.equal(loadPercent(null, 4), null);
  assert.equal(loadPercent('1.2', undefined), null);
  assert.equal(loadPercent('1.2', null), null);
  assert.equal(loadPercent('1.2', 0), null, 'zero cores is not a scale');
  assert.equal(loadPercent('1.2', NaN), null);
  assert.equal(loadPercent('n/a', 4), null);
});

test('coresByNode reads allocated_processors by node name and skips nodes without one', () => {
  const m = coresByNode({ nodes: {
    a: { name: 'node-1', os: { allocated_processors: 4, available_processors: 8 } },
    b: { name: 'node-2', os: { allocated_processors: '2' } },
    c: { name: 'node-3' },
    d: { name: 'node-4', os: { allocated_processors: 0 } },
  } });
  assert.deepEqual([...m.entries()], [['node-1', 4], ['node-2', 2]]);
  assert.equal(coresByNode(null).size, 0);
  assert.equal(coresByNode({ acknowledged: true }).size, 0, 'a fixture answering nothing useful is nobody’s core count');
});

const { unassignedByReason, allocationSetting, queueSizes, shortNodeId, ALLOCATION_VALUES, ALLOCATION_MEANING } =
  await import(pathToFileURL(path.join(ROOT, 'ui/js/core/nodes-shards.js')).href);

test('unassignedByReason counts the unassigned shards per recorded reason, most frequent first', () => {
  assert.deepEqual(unassignedByReason([
    { state: 'UNASSIGNED', reason: 'NODE_LEFT' }, { state: 'UNASSIGNED', reason: 'ALLOCATION_FAILED' },
    { state: 'UNASSIGNED', reason: 'NODE_LEFT' }, { state: 'STARTED', reason: '' }, { state: 'unassigned', reason: '' }]),
    [{ reason: 'NODE_LEFT', count: 2 }, { reason: 'ALLOCATION_FAILED', count: 1 }, { reason: 'not recorded', count: 1 }]);
  assert.deepEqual(unassignedByReason([]), []);
});

test('allocationSetting reads transient over persistent over default, and is null when none says', () => {
  const nested = (v) => ({ cluster: { routing: { allocation: { enable: v } } } });
  assert.deepEqual(allocationSetting({ defaults: nested('all') }), { value: 'all', source: 'default' });
  assert.deepEqual(allocationSetting({ persistent: nested('none'), defaults: nested('all') }), { value: 'none', source: 'persistent' });
  assert.deepEqual(allocationSetting({ transient: nested('PRIMARIES'), persistent: nested('none'), defaults: nested('all') }), { value: 'primaries', source: 'transient' });
  assert.deepEqual(allocationSetting({ persistent: { 'cluster.routing.allocation.enable': 'new_primaries' } }), { value: 'new_primaries', source: 'persistent' }, 'flat settings');
  assert.equal(allocationSetting({ persistent: {}, transient: {}, defaults: {} }), null, 'nobody said: not known');
  assert.equal(allocationSetting({ acknowledged: true }), null);
  assert.equal(allocationSetting(null), null);
  assert.deepEqual(ALLOCATION_VALUES, ['all', 'primaries', 'new_primaries', 'none']);
  for (const v of ALLOCATION_VALUES) assert.ok(ALLOCATION_MEANING[v].length > 20, v);
});

test('queueSizes is the one size every node reported, or null when they differ or none did', () => {
  const a = { nodes: {
    x: { thread_pool: { search: { queue_size: 1000 }, write: { queue_size: '10k' } } },
    y: { thread_pool: { search: { queue_size: 1000 }, write: { queue_size: 200 } } },
    z: { thread_pool: { search: { queue_size: 1000 } } } } };
  assert.deepEqual(queueSizes(a), { search: { size: 1000, nodes: 3 }, write: { size: null, nodes: 2 } });
  assert.deepEqual(queueSizes({ nodes: {} }), { search: { size: null, nodes: 0 }, write: { size: null, nodes: 0 } });
  assert.deepEqual(queueSizes(null).search, { size: null, nodes: 0 });
  assert.equal(queueSizes({ nodes: { x: { thread_pool: { search: { queue_size: -1 } } } } }).search.size, -1, 'unbounded is kept');
});

test('shortNodeId is the first eight characters', () => {
  assert.equal(shortNodeId('Xk3pQ9aTn1'), 'Xk3pQ9aT');
  assert.equal(shortNodeId('abc'), 'abc');
  assert.equal(shortNodeId(null), '');
});

/* Staging's own figures: 41.5 GB used, of which 83.6 MB is index data. */
const ROW = { node: 'a', 'disk.indices': '87669888', 'disk.used': '41538945024', 'disk.avail': '22684168192', 'disk.total': '64223113216' };

test('what is not index data is used minus indices, summed over the nodes', () => {
  assert.equal(diskUse([ROW]).notIndices, 41538945024 - 87669888);
  const two = diskUse([ROW, ROW]);
  assert.deepEqual([two.total, two.used, two.free], [2 * 64223113216, 2 * 41538945024, 2 * 22684168192]);
  assert.equal(two.indices + two.notIndices + two.free, two.total, 'the ring adds up to the disk');
});

test('a figure one node did not report is unknown, never zero', () => {
  const u = diskUse([ROW, { ...ROW, 'disk.indices': '' }]);
  assert.deepEqual([u.indices, u.notIndices], [null, null]);
  assert.equal(u.used, 2 * 41538945024);
  assert.equal(diskUse([{ ...ROW, 'disk.used': '1' }]).notIndices, null, 'a minus figure is not a measurement');
  assert.equal(diskUse([]).total, null);
  assert.equal(diskUse(null).total, null);
});

test('no dangling indices is only said of a list', () => {
  assert.deepEqual(danglingAnswer({ _nodes: { total: 3, successful: 2, failed: 1 }, dangling_indices: [] }), { indices: [], answered: 2, failed: 1 });
  assert.equal(danglingAnswer({ acknowledged: true }), null);
  assert.match(danglingProblem(403, 'x').fix, /"manage"/);
  assert.match(danglingProblem(400, 'x').fix, /7\.9/);
});

test('the cluster disk ring and the fullest node: one definition, unknown free is not drawn', () => {
  const G = 1024 ** 3;
  const a = { node: 'a', 'disk.total': String(100 * G), 'disk.used': String(60 * G), 'disk.avail': String(40 * G), 'disk.indices': String(50 * G), 'disk.percent': '60' };
  const b = { node: 'b', 'disk.total': String(100 * G), 'disk.used': String(91 * G), 'disk.avail': String(9 * G), 'disk.indices': String(80 * G), 'disk.percent': '91' };
  const r = diskRing([a, b]);
  assert.deepEqual([r.known, r.drawn, Math.round(r.inUse), r.fullest.name, Math.round(r.fullest.percent)], [true, true, 76, 'b', 91]);
  const noFree = diskRing([{ ...a, 'disk.avail': '' }]);
  assert.deepEqual([noFree.known, noFree.drawn, noFree.inUse], [false, false, null], 'free not reported: no ring, never a zero slice');
  assert.deepEqual(fullestNode([{ node: 'x', 'disk.percent': '42' }]), { name: 'x', percent: 42 }, 'no sizes: its disk.percent');
  assert.equal(fullestNode([]), null);
});

test('a refresh tick never lands just inside the core\'s minimum gap after the reading', () => {
  assert.equal(tickDelay(30000, 0, 5000), 30000, 'no reading: the interval');
  assert.equal(tickDelay(30000, 1000, 1200), 31300, 'no gap known to it: the interval after the reading, and a little');
  assert.equal(tickDelay(30000, 1000, 20000), 30000, 'an older reading: never sooner than the interval');
  assert.ok(tickDelay(30000, 1000, 0) <= 33000, 'at most 3 s past the interval');
  // 0.3.108: the gap in force is 60 s by default (policy.rs GAP_DEFAULT_SEC), not 30 s.
  assert.equal(tickDelay(30000, 1000, 1200, 60000), 61300, '30 s interval, 60 s gap: past the gap, not at 30 s');
  assert.equal(tickDelay(10000, 1000, 1200, 60000), 61300, '10 s interval, 60 s gap: past the gap');
  assert.equal(tickDelay(300000, 1000, 1200, 60000), 301300, '5 min interval: the interval, the gap is shorter');
  assert.ok(tickDelay(10000, 1000, 0, 60000) <= 63000, 'at most 3 s past the longer of the two');
  assert.equal(tickDelay(30000, 1000, 70000, 60000), 30000, 'a reading older than the gap: the interval from now');
  // The nodes landed 4 s after the health: the tick waits out their gap too (L11).
  assert.equal(tickDelay(30000, 1000, 5000, 60000, 5000), 61500, 'past the gap of the newest of the page\'s readings');
  assert.equal(tickDue(30000, 1000, 60000, 5000), 66500);
  assert.equal(tickDue(30000, 0, 60000, 0), null, 'no reading: nothing to wait for');
});
