/**
 * People's comments on log availability periods (owner, 2026-11-29): matched to a period by
 * cluster + pattern + from + to; when the period's days moved, shown on the period that shares
 * the most days with it and marked changed; one that shares none is kept apart, never dropped.
 * A list that could not be read is said so, never "no comments".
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
const N = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/logmap-notes.js')).href);
const T = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/transport.js')).href);

const periods = [
  { from: '2026-08-01', to: '2026-08-20' },
  { from: '2026-08-21', to: '2026-08-24' },
  { from: '2026-08-25', to: '2026-09-30' },
];
const note = (id, from, to, more = {}) => ({ id, cluster: 'c1', family: 'logstash-*', from, to, text: `n${id}`, by: 'asha', at: 1000 + id, history: [], ...more });

test('exact days: on that period, not changed', () => {
  const m = N.matchNotes([note(1, '2026-08-21', '2026-08-24')], periods, { cluster: 'c1', family: 'logstash-*' });
  assert.deepEqual([...m.byPeriod.keys()], [1]);
  assert.equal(m.byPeriod.get(1)[0].changed, false);
  assert.deepEqual(m.orphans, []);
});

test('the period changed: on the one sharing the most days, marked changed', () => {
  const m = N.matchNotes([note(2, '2026-08-19', '2026-08-26')], periods, { cluster: 'c1', family: 'logstash-*' });
  assert.deepEqual([...m.byPeriod.keys()], [1], '4 days shared with the 2nd, 2 with each of the others');
  assert.equal(m.byPeriod.get(1)[0].changed, true);
  assert.match(N.noteLine(m.byPeriod.get(1)[0]), /\[written for 2026-08-19 → 2026-08-26; the period has changed since\]$/);
  // A tie goes to the earlier period.
  const tie = N.matchNotes([note(3, '2026-08-19', '2026-08-22')], periods, { cluster: 'c1', family: 'logstash-*' });
  assert.deepEqual([...tie.byPeriod.keys()], [0]);
});

test('no overlap: kept apart; another cluster or pattern: not here at all', () => {
  const m = N.matchNotes([note(4, '2026-01-01', '2026-01-03'), note(5, '2026-08-21', '2026-08-24', { cluster: 'c2' }), note(6, '2026-08-21', '2026-08-24', { family: 'filebeat-*' })],
    periods, { cluster: 'c1', family: 'logstash-*' });
  assert.equal(m.byPeriod.size, 0);
  assert.deepEqual(m.orphans.map((n) => n.id), [4]);
  assert.deepEqual(N.matchNotes(null, periods, { cluster: 'c1', family: 'logstash-*' }).orphans, []);
});

test('overlapDays counts shared days inclusively', () => {
  assert.equal(N.overlapDays({ from: '2026-08-01', to: '2026-08-10' }, { from: '2026-08-10', to: '2026-08-12' }), 1);
  assert.equal(N.overlapDays({ from: '2026-08-01', to: '2026-08-10' }, { from: '2026-08-11', to: '2026-08-12' }), 0);
  assert.equal(N.overlapDays({ from: '2026-08-01', to: '2026-08-31' }, { from: '2026-08-05', to: '2026-08-06' }), 2);
});

test('who is offered Add / Edit: operator and admin, not a reader or a display link', () => {
  assert.equal(N.mayWriteNotes(null), true, 'the portable build is its own administrator');
  assert.equal(N.mayWriteNotes({ role: 'admin' }), true);
  assert.equal(N.mayWriteNotes({ role: 'operator' }), true);
  assert.equal(N.mayWriteNotes({ role: 'user' }), false);
  assert.equal(N.mayWriteNotes({ role: 'guest' }), false);
  assert.equal(N.mayWriteNotes({ role: 'operator', playOnly: true }), false);
});

test('a comment as a CSV line: text, name, time', () => {
  const line = N.noteLine({ note: note(7, '2026-08-21', '2026-08-24', { text: 'shipper down', at: Date.parse('2026-08-26T10:14:00Z') }), changed: false });
  assert.equal(line, 'shipper down — asha, 2026-08-26 10:14 UTC');
});

test('the write messages are writes to the transport; the list is a read', () => {
  assert.equal(T.readsOnly({ type: 'LOGMAP_NOTE_LIST' }), true);
  assert.equal(T.readsOnly({ type: 'LOGMAP_NOTE_SET' }), false);
  assert.equal(T.readsOnly({ type: 'LOGMAP_NOTE_CLEAR' }), false);
});

test('a list that failed says why, and an older core is named as such', () => {
  assert.match(N.notesError({ ok: false, kind: 'bad_message', message: 'Unknown message type "LOGMAP_NOTE_LIST"' }), /does not keep comments yet/);
  assert.match(N.notesError({ ok: false, kind: 'forbidden' }), /may not/);
  assert.match(N.notesError({ ok: false, kind: 'bad_request', message: 'text longer than 1000 characters' }), /1000/);
  assert.equal(N.notesError(null), 'no answer from the server');
  assert.equal(N.NOTE_MAX, 1000);
});
