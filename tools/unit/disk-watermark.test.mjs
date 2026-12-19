/**
 * Where a cluster's disk use stands against ITS OWN watermarks (core/disk-balance.js
 * diskAgainstWatermarks) — the one answer the Clusters page's bar, its tick, its tooltip and
 * its CSV all read. The cases that matter are the ones where a guess would pass for a
 * measurement: settings never read, settings read and nothing set, and a watermark written
 * as free space ("50gb") that must never be taken for a percentage.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const imp = (p) => import(pathToFileURL(path.join(ROOT, p)).href);
const { diskAgainstWatermarks: W, watermarks, settingsRead, floodStage: floodStage0 } = await imp('ui/js/core/disk-balance.js');
const await0 = { settingsRead };
const { diskUseText } = await imp('ui/js/lib/fmt.js');

const GB = 1024 ** 3;
const disk = (percent, used = 0, total = 0) => ({ percent, used, total });
const K = (n) => `cluster.routing.allocation.disk.watermark.${n}`;
/** A `_cluster/settings?include_defaults=true&flat_settings=true` answer. */
const settings = ({ persistent = {}, transient = {}, defaults = { [K('low')]: '85%', [K('high')]: '90%', [K('flood_stage')]: '95%' } } = {}) =>
  ({ persistent, transient, defaults });

test('set as percentages on the cluster: those, and the level follows them', () => {
  const s = settings({ persistent: { [K('low')]: '70%', [K('high')]: '80%' } });
  const at = (p) => W(disk(p), s);
  assert.deepEqual([at(40).level, at(69.9).level, at(70).level, at(79.9).level, at(80).level, at(99).level], ['ok', 'ok', 'low', 'low', 'high', 'high']);
  const w = at(75);
  assert.deepEqual([w.known, w.low, w.high, w.source, w.label], [true, 70, 80, 'set', 'above low']);
  assert.equal(at(85).label, 'above high');
  assert.equal(at(10).label, 'below low');
});

test('a ratio is a percentage too', () => {
  const w = W(disk(50), settings({ persistent: { [K('low')]: '0.6', [K('high')]: '0.75' } }));
  assert.deepEqual([w.low, w.high, w.known], [60, 75, true]);
});

test('set as free space ("50gb") is unknown — never read as a percentage, never the default', () => {
  const s = settings({ persistent: { [K('low')]: '100gb', [K('high')]: '50gb', [K('flood_stage')]: '20gb' } });
  const w = W(disk(95, 95 * GB, 100 * GB), s);
  assert.equal(w.known, false);
  assert.equal(w.level, 'unknown');
  assert.equal(w.label, 'unknown');
  assert.equal(w.high, null);
  assert.match(w.why, /low watermark is set as free space \(100gb\), not a percentage/);
  // Only the high one in bytes: still unknown, and it is the high one that is named.
  const w2 = W(disk(50), settings({ persistent: { [K('high')]: '50gb' } }));
  assert.equal(w2.known, false);
  assert.match(w2.why, /high watermark is set as free space \(50gb\)/);
  // The weaker scope's "90%" does not stand in for it.
  assert.equal(w2.high, null);
  // The old reader fell through to the default for it; the figures it hands the alert text still do.
  assert.equal(watermarks(settings({ persistent: { [K('high')]: '50gb' } })).high, 90);
});

test('settings never read: unknown, no thresholds, and it says which data would give them', () => {
  for (const s of [null, undefined, 'x', 7]) {
    const w = W(disk(88), s);
    assert.deepEqual([w.known, w.level, w.low, w.high, w.flood], [false, 'unknown', null, null, null]);
    assert.match(w.why, /_cluster\/settings/);
    assert.match(w.why, /policies/);
    assert.match(w.why, /Read all/);
    assert.equal(w.percent, 88, 'the usage itself is still a measurement');
  }
});

test('read and set nowhere: Elasticsearch’s documented 85 / 90 / 95 %', () => {
  const w = W(disk(86), { persistent: {}, transient: {}, defaults: {} });   // read, and no scope names them
  assert.deepEqual([w.known, w.low, w.high, w.flood, w.source, w.level], [true, 85, 90, 95, 'default', 'low']);
  const w2 = W(disk(50), { defaults: {} });
  assert.deepEqual([w2.known, w2.high, w2.source, w2.level], [true, 90, 'default', 'ok']);
});

test('an answer with no defaults scope was not read: unknown, never "set nowhere" (0.3.112)', () => {
  // The old flat filter's {} — which the fleet cache can hand back after an upgrade — and any answer
  // without include_defaults' `defaults` are not a reading of the cluster's settings.
  const { settingsRead } = await0;
  for (const s of [{}, { persistent: {}, transient: {} }, { persistent: { [K('high')]: '80%' } }, { defaults: null }]) {
    assert.equal(settingsRead(s), false, JSON.stringify(s));
    const w = W(disk(86), s);
    assert.deepEqual([w.known, w.level, w.low, w.high, w.flood, w.source], [false, 'unknown', null, null, null, null], JSON.stringify(s));
    assert.match(w.why, /have not been read/);
    const f = floodStage0(s);
    assert.equal(f.state, 'unknown', JSON.stringify(s));
  }
  assert.equal(settingsRead({ defaults: {} }), true);
});

test('read with include_defaults and not changed: the cluster’s own defaults, said as such', () => {
  const w = W(disk(91), settings());
  assert.deepEqual([w.known, w.low, w.high, w.source, w.level], [true, 85, 90, 'reported-default', 'high']);
  // A cluster whose defaults differ (they do, between versions) is believed over our table.
  const w2 = W(disk(91), settings({ defaults: { [K('low')]: '88%', [K('high')]: '95%' } }));
  assert.deepEqual([w2.low, w2.high, w2.level], [88, 95, 'low']);
});

test('transient beats persistent beats the defaults', () => {
  const s = settings({ persistent: { [K('high')]: '92%' }, transient: { [K('high')]: '96%' } });
  assert.equal(W(disk(50), s).high, 96);
  assert.equal(W(disk(50), settings({ persistent: { [K('high')]: '92%' } })).high, 92);
});

test('nested (non-flat) settings read the same', () => {
  const s = { persistent: { cluster: { routing: { allocation: { disk: { watermark: { low: '60%', high: '70%' } } } } } }, defaults: {} };
  const w = W(disk(65), s);
  assert.deepEqual([w.low, w.high, w.level, w.source], [60, 70, 'low', 'set']);
});

test('a usage that is not known stays unknown even with known watermarks', () => {
  for (const d of [null, undefined, {}, { percent: NaN }, { percent: null }]) {
    const w = W(d, settings());
    assert.equal(w.percent, null);
    assert.equal(w.level, 'unknown');
    assert.equal(w.known, true, 'the thresholds are still known');
  }
});

test('disk use is written once: "56 % · 156 of 279 GB"', () => {
  assert.equal(diskUseText(disk(55.9, 156 * GB, 279 * GB)), '56 % · 156 of 279 GB');
  assert.equal(diskUseText(disk(5, 512 * 1024 ** 2, 100 * GB)), '5 % · 512 MB of 100 GB', 'units differ: both said');
  assert.equal(diskUseText(null), '');
  assert.equal(diskUseText({ percent: NaN }), '');
});

/* ---- 0.3.112: the settings request a real cluster answers, and the fixture that hid it ---- */

import fs from 'node:fs';
const { floodStage, allocationSettings, CLUSTER_SETTINGS_PATH } = await imp('ui/js/core/disk-balance.js');
const MS = await imp('tools/lib/mock-settings.mjs');
const fixture = (n) => JSON.parse(fs.readFileSync(path.join(ROOT, 'tools/unit/fixtures', n), 'utf8'));
/** The request every reader was fed until 0.3.112: `{}` on a real cluster. */
const OLD_PATH = '/_cluster/settings?include_defaults=true&flat_settings=true&filter_path=**.disk.watermark**,**.allocation.enable,**.rebalance.enable';

test('one definition: the browser and the core ask the same settings path, and it is the nested one', () => {
  const rs = fs.readFileSync(path.join(ROOT, 'crates/elasticpro-core/src/fleet/catalogue.rs'), 'utf8');
  const m = /pub const CLUSTER_SETTINGS_PATH: &str = "([^"]+)";/.exec(rs);
  assert.ok(m, 'catalogue.rs has no CLUSTER_SETTINGS_PATH');
  assert.equal(m[1], CLUSTER_SETTINGS_PATH, 'catalogue.rs and disk-balance.js ask different paths');
  assert.ok(/q\("clusterSettings", CLUSTER_SETTINGS_PATH/.test(rs), 'the policies dataset does not ask CLUSTER_SETTINGS_PATH');
  assert.doesNotMatch(CLUSTER_SETTINGS_PATH, /flat_settings/, 'filter_path cannot match flat keys');
  const st = fs.readFileSync(path.join(ROOT, 'ui/js/core/state.js'), 'utf8');
  assert.match(st, /cl\.json\('GET', CLUSTER_SETTINGS_PATH\)/, 'state.js asks its own copy of the path');
  // Nowhere in the UI is the broken form asked again.
  for (const f of ['ui/js/core/state.js', 'ui/js/core/disk-balance.js', 'ui/js/pages/console.js', 'ui/js/pages/shards.js']) {
    assert.doesNotMatch(fs.readFileSync(path.join(ROOT, f), 'utf8'), /flat_settings=true&filter_path=\*\*/, `${f} asks flat_settings with a ** filter`);
  }
});

test('the real Elasticsearch 9.1.8 answer (defaults only): flood stage 95 %, reported default; not the max_headroom', () => {
  const real = fixture('es91-cluster-settings-defaults.json');
  const f = floodStage(real);
  assert.deepEqual([f.state, f.raw, f.percent, f.scope, f.free], ['set', '95%', 95, 'defaults', false]);
  const w = W(disk(87), real);
  assert.deepEqual([w.known, w.low, w.high, w.flood, w.source, w.level], [true, 85, 90, 95, 'reported-default', 'low']);
  const a = allocationSettings(real);
  assert.deepEqual([a.allocation, a.allocationSource, a.rebalance, a.rebalanceSource, a.known], ['all', 'defaults', 'all', 'defaults', true]);
});

test('the real answer with flood_stage set persistent: "persistent", and the defaults\' object of children is no value', () => {
  // With flood_stage persistent, 9.1.8 sends defaults…watermark.flood_stage as {"frozen": …}: never "[object Object]".
  const real = fixture('es91-cluster-settings-persistent-flood.json');
  assert.equal(typeof real.defaults.cluster.routing.allocation.disk.watermark.flood_stage, 'object', 'the fixture is the shape that matters');
  const f = floodStage(real);
  assert.deepEqual([f.state, f.raw, f.percent, f.scope, f.scopeText], ['set', '93%', 93, 'persistent', 'persistent']);
  // Only the object in any scope: the scope does not mention it, and nothing is made up.
  const only = { defaults: { cluster: { routing: { allocation: { disk: { watermark: { flood_stage: { frozen: '95%' } } } } } } } };
  assert.equal(floodStage(only).state, 'unset');
  assert.equal(W(disk(50), only).flood, 95, 'falls back to the documented default, as before');
});

test('the mock answers as a real cluster: the old request is {}, the new one nested', () => {
  const none = { persistent: {}, transient: {} };
  assert.deepEqual(MS.clusterSettingsAnswer(OLD_PATH, none), {}, 'the old flat filter matches nothing on Elasticsearch');
  const now = MS.clusterSettingsAnswer(CLUSTER_SETTINGS_PATH, none);
  assert.deepEqual(now, fixture('es91-cluster-settings-defaults.json'), 'the mock\'s answer is the real 9.1.8 one');
  // Set persistent, as the PUT stores it: the same shape as the real answer, defaults without the key.
  const set = { persistent: MS.flattenSettings({ 'cluster.routing.allocation.disk.watermark.flood_stage': '93%', 'cluster.routing.allocation.disk.watermark.flood_stage.max_headroom': '100GB' }), transient: {} };
  const ans = MS.clusterSettingsAnswer(CLUSTER_SETTINGS_PATH, set);
  assert.deepEqual(ans, fixture('es91-cluster-settings-persistent-flood.json'));
  assert.equal(floodStage(ans).scope, 'persistent');
  // flat_settings=true without a filter: flat keys, as before.
  const flat = MS.clusterSettingsAnswer('/_cluster/settings?include_defaults=true&flat_settings=true', none);
  assert.equal(flat.defaults['cluster.routing.allocation.disk.watermark.flood_stage'], '95%');
  // The allocation switch's own read (es.js allocationEnable): nested, transient and persistent kept apart.
  const sw = MS.clusterSettingsAnswer('/_cluster/settings?include_defaults=true&filter_path=*.cluster.routing.allocation.enable',
    { persistent: MS.flattenSettings({ cluster: { routing: { allocation: { enable: 'none' } } } }), transient: {} });
  assert.deepEqual(sw, { persistent: { cluster: { routing: { allocation: { enable: 'none' } } } } });
});

test('nestSettings is Elasticsearch\'s: a value with children keeps them as dotted siblings', () => {
  assert.deepEqual(MS.nestSettings({ 'a.b': '1', 'a.b.c': '2', 'a.d.e': '3', 'a.d.e.f': '4' }),
    { a: { b: '1', 'b.c': '2', d: { e: '3', 'e.f': '4' } } });
  assert.deepEqual(MS.applyFilterPath({ x: { 'a.b': 1, a: { b: 2 } } }, '*.a.b'), { x: { a: { b: 2 } } }, 'a dotted key is one key');
  assert.deepEqual(MS.applyFilterPath({ x: { y: { z: 1 } }, q: 2 }, '**.z'), { x: { y: { z: 1 } } });
});

/* ---- 0.3.114: the Disk watermark card shows low, high and flood stage, numbers only ---- */

test('the card\'s three watermarks: "85 %" each, the setting and its scope in the tooltip, never a default made up', async () => {
  const { clusterWatermarks, watermarkFigure, watermarkSetting, floodStage } = await imp('ui/js/core/disk-balance.js');
  const s = settings({ persistent: { [K('high')]: '0.875' }, transient: { [K('flood_stage')]: '10gb' } });
  const figs = clusterWatermarks(s).map(watermarkFigure);
  assert.deepEqual(figs.map((f) => f.label), ['Low', 'High', 'Flood stage']);
  assert.deepEqual(figs.map((f) => f.text), ['85 %', '87.5 %', '10gb'], 'a byte value is shown raw, as Elasticsearch has it');
  assert.equal(figs[0].title, `${K('low')} = 85% (Elasticsearch default)`);
  assert.equal(figs[1].title, `${K('high')} = 0.875 (persistent)`);
  assert.match(figs[2].title, /= 10gb \(transient\) · set as free disk space left on each node, not as a percentage/);
  // Not read: a dash, "not reported" and why — for all three, not 85/90/95.
  for (const f of clusterWatermarks({}).map(watermarkFigure)) {
    assert.equal(f.text, '–');
    assert.match(f.title, /not reported · The cluster’s settings \(_cluster\/settings\) have not been read yet/);
  }
  // Read, but one not named anywhere: that one is a dash, the others are numbers.
  const noLow = { defaults: { [K('high')]: '90%', [K('flood_stage')]: '95%' } };
  const f2 = clusterWatermarks(noLow).map(watermarkFigure);
  assert.deepEqual(f2.map((f) => f.text), ['–', '90 %', '95 %']);
  assert.match(f2[0].title, /not reported · The answer names no low watermark in any scope/);
  // floodStage is the same reading (one definition).
  assert.deepEqual(floodStage(s), watermarkSetting(s, 'flood_stage'));
});
