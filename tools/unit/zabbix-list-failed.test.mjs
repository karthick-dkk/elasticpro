/**
 * 0.3.109: a Zabbix cluster list that could not be read is said, never a list that just got
 * shorter. ZABBIX_CLUSTERS carries `listFailed` and `neverRead` to everyone, and `error` (what Zabbix
 * said) to an administrator only; core/config.js turns that into the one notice the Clusters page and
 * Config › Zabbix show.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { JSDOM } = await import('jsdom');
const dom = new JSDOM('<!doctype html><html><body></body></html>', { url: 'https://ep.test/' });
for (const k of ['window', 'document', 'Node', 'Element', 'HTMLElement', 'Event', 'CustomEvent', 'localStorage', 'sessionStorage', 'navigator']) {
  try { globalThis[k] = k === 'window' ? dom.window : dom.window[k]; } catch (_) { /* read-only in this Node */ }
}
const C = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/config.js')).href);

test('a list that was read, or no Zabbix at all, says nothing', () => {
  assert.equal(C.zabbixListProblem({ ok: true, configured: true, clusters: [], listFailed: false, neverRead: false, lastSync: 5 }), null);
  assert.equal(C.zabbixListProblem({ ok: true, configured: false, clusters: [], listFailed: false }), null);
  assert.equal(C.zabbixListProblem({ ok: false, clusters: [] }), null);
  assert.equal(C.zabbixListText(null), null);
});

test('no sync since the start: the clusters from Zabbix are missing, and an administrator is told why and where to fix it', () => {
  const admin = C.zabbixListProblem({ ok: true, configured: true, clusters: [], listFailed: true, neverRead: true, error: 'Zabbix template.get: Not authorized.', lastSync: null });
  assert.deepEqual(admin, { neverRead: true, detail: 'Zabbix template.get: Not authorized.' });
  const t = C.zabbixListText(admin);
  assert.equal(t.title, 'The Zabbix cluster list could not be read');
  assert.match(t.body, /^No Zabbix sync has worked since the server started, so no cluster that comes from Zabbix is listed/);
  assert.match(t.body, /Zabbix said: Zabbix template\.get: Not authorized\./);
  assert.match(t.body, /Config\u00a0›\u00a0Zabbix/, 'the page named is kept on one line (no-break spaces)');
  assert.match(t.body, /ELASTICPRO_ZABBIX_API_TOKEN_FILE/);
  // 0.3.110: Zabbix's words end in a full stop already: not a second one.
  assert.ok(!/\.\./.test(t.body), t.body);
});

test('what Zabbix said gets one full stop, never two', () => {
  const body = (detail) => C.zabbixListText({ neverRead: false, detail }).body;
  assert.match(body('Not authorized.'), /Zabbix said: Not authorized\. Check/);
  assert.match(body('Session terminated'), /Zabbix said: Session terminated\. Check/);
  assert.match(body('Not authorized. '), /Zabbix said: Not authorized\. Check/);
  for (const d of ['Not authorized.', 'Session terminated', 'Not authorized. ']) assert.ok(!/\.\./.test(body(d)), body(d));
});

test('anyone else is told the list could not be read, without the detail', () => {
  const user = C.zabbixListProblem({ ok: true, configured: true, clusters: [], listFailed: true, neverRead: true, error: null, lastSync: null });
  assert.deepEqual(user, { neverRead: true, detail: null });
  const t = C.zabbixListText(user);
  assert.ok(!/Zabbix said|ELASTICPRO_/.test(t.body), t.body);
  assert.match(t.body, /An administrator can see why in Config\u00a0›\u00a0Zabbix\.$/);
});

test('a sync that failed after one worked: the last list is shown, and says so', () => {
  const p = C.zabbixListProblem({ ok: true, configured: true, clusters: [{ _id: 'a' }], listFailed: true, neverRead: false, error: 'x', lastSync: 1700000000 });
  assert.equal(p.neverRead, false);
  assert.match(C.zabbixListText(p).body, /^The clusters from Zabbix are the list from the last sync that worked/);
  // An older core (no listFailed): its admin-only error still says it.
  assert.deepEqual(C.zabbixListProblem({ ok: true, configured: true, clusters: [], error: 'x', lastSync: null }), { neverRead: true, detail: 'x' });
});
