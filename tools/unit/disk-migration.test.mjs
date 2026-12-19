/**
 * The old shipped disk lines (0.3.96–0.3.113: High 80, Critical 90, no Warning) read as today's
 * 80 / 85 / 90 — through the real load path (setConfig: file, Alert triggers, config.txt) and
 * through a Config › Defaults save, not only the helper (config.js resolveDiskDefaults).
 *
 * - The decision is made once over every layer: an Alert-triggers value lands on the lines as
 *   the file states them, never on lines the file's migration already moved.
 * - Saving the Defaults form without touching the disk lines leaves them as stored, so the old
 *   shape keeps reading as 80 / 85 / 90 (writing the shown Warning 80 beside a config.txt
 *   High 80 / Critical 90 would turn it into "red from 80").
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { JSDOM } = await import('jsdom');
const dom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'https://ep.test/' });
for (const k of ['window', 'document', 'Node', 'Element', 'HTMLElement', 'KeyboardEvent', 'Event', 'CustomEvent', 'localStorage', 'sessionStorage', 'navigator']) {
  try { globalThis[k] = k === 'window' ? dom.window : dom.window[k]; } catch (_) { /* read-only in this Node */ }
}

/** config.txt's managed defaults as the core reports them, and the file as last written. */
let managedNow = {};
let fileText = '';
globalThis.fetch = async (_url, init) => {
  const msg = JSON.parse(init.body);
  const reply = msg.type === 'PING' ? { ok: true, managedDefaults: managedNow }
    : msg.type === 'CONFIG_WRITE' ? ((fileText = msg.text), { ok: true })
    : msg.type === 'CONFIG_READ' ? { ok: true, text: fileText, path: msg.path }
    : { ok: true };
  return { ok: true, status: 200, headers: { get: () => null }, json: async () => reply, text: async () => JSON.stringify(reply) };
};

const imp = (p) => import(pathToFileURL(path.join(ROOT, p)).href);
const M = await imp('ui/js/core/managed.js');
const C = await imp('ui/js/core/config.js');
const S = await imp('ui/js/core/state.js');
const E = await imp('ui/js/ui/config-editor.js');

const lines = () => [S.state.defaults.diskWarnPercent ?? null, S.state.defaults.diskHighPercent, S.state.defaults.diskCritPercent].map((v) => (v == null ? null : Number(v)));

/** Load a config the way the app does: file text → normalize → setConfig, with config.txt's managed set. */
async function load(file, managed = {}) {
  // A save's refresh is not awaited: let its PING replies (with the previous managed set) land first.
  await new Promise((r) => setTimeout(r, 60));
  managedNow = { ...managed };
  M.setManaged({ ok: true, managedDefaults: managedNow });
  fileText = JSON.stringify({ clusters: [], ...file });
  const config = C.parseConfigText(fileText, 'config_cluster.json');
  config.fileMeta = { name: 'config_cluster.json', path: '/srv/config_cluster.json', size: 1, lastModified: 0 };
  await S.setConfig(config, '/srv/config_cluster.json');
  assert.deepEqual(M.managedDefaults(), managedNow, 'config.txt\'s set is the one in force');
}

const OLD = { diskHighPercent: 80, diskCritPercent: 90 };

test('load: the old shape alone reads as 80 / 85 / 90', async () => {
  await load({ defaults: OLD });
  assert.deepEqual(lines(), [80, 85, 90]);
  await load({ defaults: {} }, OLD);
  assert.deepEqual(lines(), [80, 85, 90], 'config.txt UI_DISK_HIGH_PERCENT=80, UI_DISK_CRIT_PERCENT=90, no UI_DISK_WARN_PERCENT');
});

test('load: an Alert-triggers value lands on the lines as the file states them', async () => {
  await load({ defaults: OLD, alertRules: { disk: { thresholds: { diskWarnPercent: 75 } } } });
  assert.deepEqual(lines(), [75, 80, 90], 'Warning 75 is a choice: the file\'s High 80 stays, not the migrated 85');
  await load({ defaults: OLD, alertRules: { disk: { thresholds: { diskHighPercent: 81 } } } });
  assert.deepEqual(lines(), [80, 81, 90], 'High 81 is a choice; Warning from the built-in default');
  await load({ defaults: { diskWarnPercent: null, ...OLD }, alertRules: { disk: { thresholds: { diskHighPercent: 81 } } } });
  assert.deepEqual(lines(), [null, 81, 90], 'an emptied Warning stays empty beside a chosen High');
  await load({ defaults: {}, alertRules: { disk: { thresholds: { ...OLD, diskWarnPercent: null } } } });
  assert.deepEqual(lines(), [80, 85, 90], 'the old shape stated in Alert triggers reads the same');
});

/** Open the Defaults fields, optionally change some, save; the stored defaults and the lines after. */
async function saveForm(change = {}) {
  document.body.replaceChildren(...E.defaultsFields());
  for (const [id, v] of Object.entries(change)) document.getElementById(id).value = v;
  const res = await E.saveDefaultsForm();
  assert.equal(res.ok, true, res.message);
  return JSON.parse(fileText).defaults || {};
}

test('Defaults form: an untouched save keeps the old shape stored and read as 80 / 85 / 90', async () => {
  await load({ defaults: OLD });
  const stored = await saveForm();
  assert.equal('diskWarnPercent' in stored, false, 'the shown Warning 80 is not written');
  assert.deepEqual([stored.diskHighPercent, stored.diskCritPercent], [80, 90]);
  assert.deepEqual(lines(), [80, 85, 90]);

  await load({ defaults: {} }, OLD);
  const stored2 = await saveForm();
  assert.equal('diskWarnPercent' in stored2, false, 'beside config.txt High 80 / Critical 90, no Warning 80 is written');
  assert.deepEqual(lines(), [80, 85, 90], 'not "red from 80"');
});

test('Defaults form: a line changed is written as typed', async () => {
  await load({ defaults: OLD });
  const stored = await saveForm({ 'ce-dh': '82' });
  assert.deepEqual([stored.diskWarnPercent, stored.diskHighPercent, stored.diskCritPercent], [80, 82, 90]);
  assert.deepEqual(lines(), [80, 82, 90]);

  await load({ defaults: OLD });
  await saveForm({ 'ce-dw': '', 'ce-dh': '81' });
  assert.deepEqual(lines(), [null, 81, 90], 'Warning emptied and High 81: red from 81, no yellow');

  await load({ defaults: { diskWarnPercent: 70, diskHighPercent: 85, diskCritPercent: 95 } });
  await saveForm();
  assert.deepEqual(lines(), [70, 85, 95], 'chosen lines saved untouched stay chosen');
  S.state.config = null;
});
