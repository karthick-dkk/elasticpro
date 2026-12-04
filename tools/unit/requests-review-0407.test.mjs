/**
 * The 0.3.107 review (feat/requests-ui-0407): each finding has a test here that failed before its
 * fix. Nodes & shards' address, the Daily volume ring and Top 10 with a record that could not be
 * read, the one shard split, the hover view's keys, rebuilds and placement, and the heap line.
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

/* ---- 1. an address that names a cluster is obeyed on arrival, and an unknown one is said ---- */

test("Nodes & shards: arriving at #/shards/A moves the chooser to A, even when A was this page's last address", () => {
  // On A, then away (Indices), B chosen there, then a bookmark / Back to #/shards/A.
  assert.deepEqual(NS.addressChoice('#/shards/A', { lastAddr: '#/shards/A', arriving: true, selected: 'B', known: ['A', 'B'] }), { select: 'A' });
  // Within one visit, the page's own address put back by the shell is not a choice.
  assert.equal(NS.addressChoice('#/shards/A', { lastAddr: '#/shards/A', arriving: false, selected: 'B', known: ['A', 'B'] }), null);
  assert.equal(NS.addressChoice('#/shards/A', { arriving: true, selected: 'A', known: ['A', 'B'] }), null);
  assert.equal(NS.addressChoice('#/shards', { arriving: true, selected: 'A', known: ['A'] }), null);
});

test('Nodes & shards: an address naming a cluster that is not known is said, not replaced by the chosen one', () => {
  assert.deepEqual(NS.addressChoice('#/shards/gone', { arriving: true, selected: 'A', known: ['A', 'B'] }), { unknown: 'gone' });
  assert.deepEqual(NS.addressChoice('#/shards/gone', { lastAddr: '#/shards/A', arriving: false, selected: 'A', known: ['A'] }), { unknown: 'gone' });
});
