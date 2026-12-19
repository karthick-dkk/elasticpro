/**
 * Disk colours, one rule (0.3.114, the owner: "80 % above Yellow. 85 % Red. 90 % Dark Red").
 *
 * Before: the Clusters list's Size % and Disk usage bar were the cluster AVERAGE against the
 * cluster's OWN Elasticsearch watermarks (a cluster with raised watermarks drew 90 % green),
 * the node tables had a second set of lines (80/90), the Reports bar a third (> 80 / > 90),
 * and the disk alert read the fullest node against the config lines. Now every disk percentage
 * takes its level and colour from core/alert-tuning.js diskState over the config lines, and the
 * Clusters list shows, colours and sorts by the figure the alert reads (core/nodes-shards.js
 * clusterDiskPercent: the fullest data node).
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
const imp = (p) => import(pathToFileURL(path.join(ROOT, p)).href);
const T = await imp('ui/js/core/alert-tuning.js');
const NS = await imp('ui/js/core/nodes-shards.js');
const C = await imp('ui/js/core/config.js');
const S = await imp('ui/js/core/state.js');
const P = await imp('ui/js/pages/overview.js');
const CM = await imp('ui/js/pages/common.js');
const B = await imp('ui/js/core/backup-disk.js');
const R = await imp('ui/js/reports/cells.js');

const LINES = T.diskLines(C.DEFAULTS);
const TB = 1024 ** 4, GB = 1024 ** 3;

test('the shipped lines: Warning 80, High 85, Critical 90', () => {
  assert.deepEqual([C.DEFAULTS.diskWarnPercent, C.DEFAULTS.diskHighPercent, C.DEFAULTS.diskCritPercent], [80, 85, 90]);
  assert.deepEqual(LINES, { warning: 80, high: 85, critical: 90 });
});

test('diskState: green below 80, yellow from 80, red from 85, dark red from 90', () => {
  const cases = [[0, null, 'green'], [79.9, null, 'green'], [80, 'warning', 'yellow'], [84.9, 'warning', 'yellow'],
    [85, 'high', 'red'], [89.9, 'high', 'red'], [90, 'critical', 'darkred'], [100, 'critical', 'darkred']];
  for (const [p, level, tone] of cases) {
    assert.deepEqual(T.diskState(p, LINES), { pct: p, level, tone }, `${p} %`);
  }
  assert.deepEqual(T.diskState('87', LINES), { pct: 87, level: 'high', tone: 'red' }, 'a figure _cat gave as text');
});

test('diskState: not known is no number and no colour, never green', () => {
  for (const v of [null, undefined, '', NaN, 'n/a', Infinity]) {
    assert.deepEqual(T.diskState(v, LINES), { pct: null, level: null, tone: null }, String(v));
  }
});

test('diskState: the hysteresis holds a level two points under its line, and says nothing lower', () => {
  assert.equal(T.diskState(83.5, LINES, 'high').tone, 'red', 'raised at 85, held until under 83');
  assert.equal(T.diskState(82.9, LINES, 'high').tone, 'yellow');
  assert.equal(T.diskState(79, LINES, 'warning').tone, 'yellow');
  assert.equal(T.diskState(77.9, LINES, 'warning').tone, 'green');
  assert.equal(T.diskState(91, LINES, 'warning').tone, 'darkred', 'a held lower level never hides a higher one');
});

test('a config that saved its own lines keeps them: no Warning line, High 80, Critical 90', () => {
  const old = T.diskLines({ diskWarnPercent: null, diskHighPercent: 80, diskCritPercent: 90 });
  assert.deepEqual([79, 80, 89, 90].map((p) => T.diskState(p, old).tone), ['green', 'red', 'red', 'darkred']);
  // A config made from the 0.3.96–0.3.113 example (diskHighPercent 80, diskCritPercent 90, no
  // diskWarnPercent key) over the new DEFAULTS: Warning 80 from the defaults, but High at the same
  // line is checked first — red from 80, no yellow. Kept as written; the release note says how to change it.
  const fromExample = T.diskLines({ ...C.DEFAULTS, diskHighPercent: 80, diskCritPercent: 90 });
  assert.deepEqual([79, 80, 85, 90].map((p) => T.diskState(p, fromExample).tone), ['green', 'red', 'red', 'darkred']);
});

test('one level-to-tone map: DISK_TONE, read by the backup bar and the reports bar too', () => {
  assert.deepEqual({ ...T.DISK_TONE }, { critical: 'darkred', high: 'red', warning: 'yellow' });
  assert.deepEqual(['critical', 'high', 'warning', null].map(B.levelClass), ['darkred', 'red', 'yellow', 'green']);
  const fill = (used, total) => R.diskBar(used, total, { lines: LINES }).querySelector('.rp-df').className;
  assert.equal(fill(79, 100), 'rp-df green');
  assert.equal(fill(80, 100), 'rp-df yellow', 'was "over 80": at 80 it is yellow');
  assert.equal(fill(85, 100), 'rp-df red');
  assert.equal(fill(90, 100), 'rp-df darkred', 'was "over 90": at 90 it is dark red');
  assert.equal(R.diskBar(90, 100).querySelector('.rp-df').className, 'rp-df none', 'no lines: no level colour');
});

test('the node tables: a disk bar by diskState, RAM/CPU/load by their own lines, and usageLevel refuses a disk', () => {
  S.state.defaults = { ...C.DEFAULTS };
  const ink = (p) => CM.usageBar(p, 'disk', 't').querySelector('.use-num').style.color;
  assert.equal(ink(79), '', 'green: plain figure');
  assert.equal(ink(80), 'var(--warning-ink)');
  assert.equal(ink(86), 'var(--critical-ink)');
  assert.equal(ink(90), '', 'dark red is a chip, not an ink');
  assert.ok(CM.usageBar(90, 'disk', 't').querySelector('.use-num').classList.contains('darkred'));
  assert.throws(() => NS.usageLevel(90, 'disk'), /diskState/);
  assert.equal(NS.usageLevel(85, 'load'), 'warn');
  assert.equal(NS.usageLevel(90, 'load'), 'crit');
  assert.equal(NS.USAGE_THRESHOLDS.disk, undefined, 'no second set of disk lines');
});

test('clusterDiskPercent: the fullest data node, else the cluster, else not known', () => {
  const nodes = [{ node: 'a', 'disk.used': 70, 'disk.total': 100 }, { node: 'b', 'disk.used': 91, 'disk.total': 100 }];
  assert.deepEqual(NS.clusterDiskPercent({ percent: 80.5, nodes }), { pct: 91, node: 'b', of: 'node' });
  assert.deepEqual(NS.clusterDiskPercent({ percent: 80.5, nodes: [] }), { pct: 80.5, node: null, of: 'cluster' });
  assert.deepEqual(NS.clusterDiskPercent({ percent: NaN }), { pct: null, node: null, of: null });
  assert.deepEqual(NS.clusterDiskPercent(undefined), { pct: null, node: null, of: null });
  assert.deepEqual(NS.clusterDiskPercent({ percent: null }), { pct: null, node: null, of: null }, 'null is not 0 %');
});

/* ------------------------------ the Clusters list rows ------------------------------ */

const T0 = Date.now();
let n = 0;
/** A reachable cluster whose one data node holds `used` of `total` bytes: the screenshot's rows. */
const row = (used, total, extraNodes = []) => {
  const id = `c${++n}`;
  const nodes = [{ node: `${id}-n1`, 'disk.used': used, 'disk.total': total }, ...extraNodes];
  const u = nodes.reduce((s, x) => s + x['disk.used'], 0), t = nodes.reduce((s, x) => s + x['disk.total'], 0);
  return { c: { id, name: id, url: `http://${id}:9200`, enabled: true },
    d: { updatedAt: T0, reachable: true, health: { status: 'green', number_of_nodes: nodes.length, number_of_data_nodes: nodes.length },
      disk: { used: u, total: t, percent: (u / t) * 100, indicesBytes: 3.56 * TB, nodes } },
    cl: { state: 'online' } };
};
const sizePct = (r) => P.summaryCell('size', r).querySelector('.cl-size-pct');
const bar = (r) => P.summaryCell('disk', r).querySelector('.disk-fill');
const toneOf = (el) => ['green', 'yellow', 'red', 'darkred'].filter((t) => el.classList.contains(t));

test('the screenshot: every row coloured by the owner rule, the % and the bar alike', () => {
  S.state.defaults = { ...C.DEFAULTS };
  // [what the Size cell said, used, total, the colour it must be now]
  const cases = [
    ['90 %', 4.16 * TB, 4.61 * TB, 'darkred'],      // was a green bar
    ['89 %', 89.4 * GB, 100 * GB, 'red'],
    ['88 %', 88 * GB, 100 * GB, 'red'],
    ['87 %', 699 * GB, 800 * GB, 'red'],            // was brown text, yellow bar
    ['86 %', 86.2 * GB, 100 * GB, 'red'],
    ['85 %', 426 * GB, 500 * GB, 'red'],            // was a yellow bar
    ['84 %', 84.7 * GB, 100 * GB, 'yellow'],
    ['80 %', 80 * GB, 100 * GB, 'yellow'],
    ['79 %', 79.9 * GB, 100 * GB, 'green'],
  ];
  for (const [text, used, total, tone] of cases) {
    const r = row(used, total);
    const pct = sizePct(r);
    assert.equal(pct.textContent, text, `${text}: the figure`);
    assert.deepEqual(toneOf(pct), tone === 'green' ? ['green'] : [tone], `${text}: the Size % is ${toneOf(pct)}, not ${tone}`);
    assert.deepEqual(toneOf(bar(r)), [tone], `${text}: the bar is ${toneOf(bar(r))}, not ${tone}`);
    assert.match(P.summaryCell('size', r).title, /Fullest data node c\d+-n1: \d+\.\d % of its disk used/, `${text}: the tooltip names the figure`);
  }
});

test('89.96 % reads "89 %" in red: the figure never shows a higher level than its colour', () => {
  const r = row(89.96 * GB, 100 * GB);
  assert.equal(sizePct(r).textContent, '89 %');
  assert.deepEqual(toneOf(sizePct(r)), ['red']);
});

test('the cluster\'s own watermarks no longer colour it: raised watermarks, 90 % is still dark red', () => {
  const r = row(90.5 * GB, 100 * GB);
  r.d.clusterSettings = { defaults: {}, persistent: { cluster: { routing: { allocation: { disk: { watermark: { low: '93%', high: '95%', flood_stage: '97%' } } } } } } };
  assert.deepEqual(toneOf(bar(r)), ['darkred']);
  assert.match(P.summaryCell('disk', r).querySelector('.cl-dcell').title, /Low watermark 93 %, high 95 %/, 'the watermarks are still said');
});

test('an uneven cluster: the % and the colour are its fullest node, the bar text its total', () => {
  // 78 % across the cluster, one node at 91 %.
  const r = row(91 * GB, 100 * GB, [{ node: 'x-n2', 'disk.used': 65 * GB, 'disk.total': 100 * GB }]);
  assert.equal(sizePct(r).textContent, '91 %');
  assert.deepEqual(toneOf(sizePct(r)), ['darkred']);
  assert.deepEqual(toneOf(bar(r)), ['darkred']);
  assert.equal(P.summaryCell('disk', r).querySelector('.cl-dtext').textContent, '156 / 200 GB', 'the bar\'s own words are the whole cluster');
  assert.equal(bar(r).style.width, '78%', 'the bar\'s length is the whole cluster');
});

test('no disk figure: a dash, no colour', () => {
  const r = row(1, 1);
  r.d.disk = undefined;
  assert.equal(sizePct(r), null);
  assert.equal(P.summaryCell('disk', r).querySelector('.disk-fill'), null);
});

test('the Disk sort runs on the coloured figure, so the order and the colours agree', () => {
  const rows = [row(80 * GB, 100 * GB), row(91 * GB, 100 * GB, [{ node: 'y-n2', 'disk.used': 50 * GB, 'disk.total': 100 * GB }]), row(86 * GB, 100 * GB)];
  const sorted = P.sortRows(rows, 'disk', -1);
  assert.deepEqual(sorted.map((r) => toneOf(sizePct(r))[0]), ['darkred', 'red', 'yellow'], 'the 70 %-average cluster with a 91 % node first');
});

test('the alert and the row agree: same figure, same level, and the row shows a held level', () => {
  S.state.defaults = { ...C.DEFAULTS };
  const r = row(86 * GB, 100 * GB);
  S.state.config = { clusters: [r.c] };
  S.state.data.set(r.c.id, r.d);
  const diskAlert = () => S.alerts().find((a) => a.key === `${r.c.id}:disk`) || null;
  assert.equal(diskAlert().level, 'high');
  assert.equal(CM.clusterDiskOf(r.c, r.d).level, 'high');
  assert.deepEqual(toneOf(sizePct(r)), ['red']);
  // Falls to 84 %: the alert holds High until under 83 %; the row says the same, and why.
  r.d.disk.nodes[0]['disk.used'] = 84 * GB; r.d.disk.used = 84 * GB; r.d.disk.percent = 84;
  assert.equal(diskAlert().level, 'high', 'the alert is held');
  const k = CM.clusterDiskOf(r.c, r.d);
  assert.deepEqual([k.level, k.tone, k.held], ['high', 'red', true]);
  assert.match(P.summaryCell('size', r).title, /High, held until it falls below 83 %/);
  r.d.disk.nodes[0]['disk.used'] = 82 * GB; r.d.disk.used = 82 * GB; r.d.disk.percent = 82;
  assert.equal(diskAlert().level, 'warning');
  assert.deepEqual(toneOf(sizePct(r)), ['yellow']);
  S.state.config = null;
  S.state.data.delete(r.c.id);
});
