/**
 * "Final" means complete (docs/VOLUME.md "Final means complete", 0.3.105): the Day by day status
 * and the Reports CSV's `status` never call a day final whose figures leave indices out, never
 * call one "incomplete" for documents that carry no event_logsize (what the data holds; the sum
 * over the others is exact), and say what keeps a day from being final and how to fix it.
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
const V = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/volume-daily.js')).href);

const TODAY = '2026-12-03';
const READ = Date.parse('2026-11-21T06:00:00Z');
const OLDER = 'final (read by an older version; whether every index was read is not recorded)';
const status = (d) => V.dayStatus({ day: '2026-11-20', eventBytes: 100, docs: 10, indices: 2, readAt: READ, ...d }, { today: TODAY });

test('documents without event_logsize: final, said plainly, never "incomplete"', () => {
  const s = status({ final: true, eventMissingDocs: 3, notes: ['3 of 10 documents have no event_logsize: the sum is over the ones that carry it'] });
  assert.deepEqual([s.text, s.kind], ['final · 3 documents have no event_logsize', 'ok']);
  assert.match(s.title, /3 of 10 documents have no event_logsize/);
  assert.equal(status({ final: true, eventMissingDocs: 1 }).text, 'final · 1 document has no event_logsize');
  assert.equal(status({ final: true, subMissingDocs: 4 }).text, 'final · 4 documents have no sub size');
  assert.equal(status({ final: true, eventMissingDocs: 0 }).text, 'final');
  for (const d of [{ eventMissingDocs: 3 }, { subMissingDocs: 3 }, { unreadableIndices: 1 }, { closedIndices: 1 }]) {
    assert.doesNotMatch(status({ final: true, ...d }).text, /incomplete/, JSON.stringify(d));
  }
});

test('indices deleted before the final read: not final, with when it was last read', () => {
  const gone = status({ final: false, live: false, error: 'not final: indices deleted before the final read: the figures are the last ones measured' });
  assert.equal(gone.kind, 'warn');
  assert.match(gone.text, /^not final · indices deleted before the final read \(last read \d\d \w{3} \d\d:\d\d\)$/);
  assert.equal(V.readAtText(READ, 'UTC'), '21 Nov 06:00');
  const some = status({ final: false, live: true, goneBeforeFinal: 1, error: 'not final: indices deleted before the final read: 1 of its 2 indices; …' });
  assert.match(some.text, /^not final · indices deleted before the final read/);
  // A record of before 0.3.105 says it in its own words.
  const old = status({ final: false, live: false, error: 'its indices went before the day was aggregated as final: the figures are the last ones measured' });
  assert.match(old.text, /^not final · indices deleted before the final read/);
});

test('closed and unreadable indices: not final, how many, and how to fix it', () => {
  const closed = status({ final: false, closedIndices: 1, unreadableIndices: 1, error: '1 of its 2 indices closed: their documents are in no figure; open the index to have the day measured (asked again when it is open)' });
  assert.deepEqual([closed.text, closed.kind], ['not final · 1 of 2 indices closed — open it to measure', 'warn']);
  assert.equal(status({ final: false, closedIndices: 2, error: 'not aggregated: 2 of its 2 indices closed: …' }).text, 'not final · 2 of 2 indices closed — open them to measure');
  const red = status({ final: false, unreadableIndices: 1, error: '1 of its 2 indices red (a primary shard with no copy): their documents may be in no figure; asked again on the next run' });
  assert.deepEqual([red.text, red.kind], ['not final · 1 of 2 indices unreadable · asked again', 'warn']);
  assert.equal(status({ final: false, unreadableIndices: 1, error: '2 of 4 shards failed (x): figures may be short; asked again on the next run' }).text,
    'not final · 2 of 4 shards failed · asked again');
  assert.equal(status({ final: false, error: '1 index dated on the day appeared after its final read: read again' }).text,
    'not final · 1 index dated on the day appeared after its final read · asked again');
});

test('the Reports daily CSV says the same as the table', () => {
  const record = { days: [
    { day: '2026-11-20', final: true, docs: 10, eventBytes: 700, eventMissingDocs: 3, notes: ['3 of 10 documents have no event_logsize: the sum is over the ones that carry it'] },
    { day: '2026-11-19', final: false, live: false, docs: 9, eventBytes: 90, readAt: READ, notes: ['not final: indices deleted before the final read: the figures are the last ones measured'] },
    { day: '2026-11-18', final: false, docs: 5, eventBytes: 50, indices: 2, closedIndices: 1, notes: ['1 of its 2 indices closed: …'] },
  ] };
  const rows = V.reportDailyCsvRows('prod', record, 7, { today: TODAY });
  const by = Object.fromEntries(rows.map((r) => [r.day, r]));
  assert.equal(by['2026-11-20'].status, 'final · 3 documents have no event_logsize');
  assert.equal(by['2026-11-20'].note, '3 of 10 documents have no event_logsize: the sum is over the ones that carry it');
  assert.match(by['2026-11-19'].status, /^not final · indices deleted before the final read/);
  assert.equal(by['2026-11-18'].status, 'not final · 1 of 2 indices closed — open it to measure');
  for (const r of rows) {
    assert.equal(r.status, V.dayStatus(record.days.find((d) => d.day === r.day), { today: TODAY }).text, 'one definition');
    assert.doesNotMatch(String(r.status), /incomplete/);
  }
});

test('a final day an older version read: final, and says whether every index was read is not recorded', () => {
  // The words are the core's (`finalNote`): the page keeps no copy of them.
  const s = status({ final: true, readByOlder: true, finalNote: OLDER, notes: ['read by an older version; whether every index was read is not recorded'] });
  assert.deepEqual([s.text, s.kind], [OLDER, 'ok']);
  assert.equal(V.READ_BY_OLDER_TEXT, undefined, 'no copy in the page');
  assert.equal(status({ final: true }).text, 'final', 'a day this version read whole');
  // Documents without event_logsize are said beside it, as on any final day.
  assert.equal(status({ final: true, readByOlder: true, finalNote: OLDER, docs: 10, eventMissingDocs: 3 }).text, `${OLDER} · 3 documents have no event_logsize`);
});

test('indices deleted before the day is over by 24 hours: said on any day, today too, in the core\'s one wording, never "deleted before the final read"', () => {
  const at = Date.parse('2026-12-03T09:05:00Z');
  const one = '1 index of this day was deleted (03 Dec 14:35 server time)';
  const today = V.dayStatus({ day: TODAY, docs: 3, totalsAt: at, deletedIndices: 1, deletedAt: at, deletedNote: one, final: false }, { today: TODAY });
  assert.match(today.text, /^today so far.* · 1 index of this day was deleted \(03 Dec 14:35 server time\)$/);
  const yday = status({ final: false, deletedIndices: 1, deletedAt: at, deletedNote: one });
  assert.equal(yday.text, `not final · ${one}`);
  assert.doesNotMatch(yday.text, /before the final read/);
  assert.equal(status({ final: true, deletedIndices: 1, deletedAt: at, deletedNote: one }).text, `final · ${one}`);
  assert.equal(V.deletedText({ deletedIndices: 0, deletedNote: one }), '');
  assert.equal(V.deletedText({ deletedIndices: 1 }), '', 'an older core sends no wording: not made up here');
});

test('Capacity\'s per-day rate says when days of its window are not final, as the Overview does', async () => {
  const CAP = await import(pathToFileURL(path.join(ROOT, 'ui/js/reports/capacity.js')).href);
  const def = CAP.capacityDefs().find((d) => d.key === 'perDay');
  const row = (perDayNotFinal) => ({ record: {}, perDayNotFinal, plan: { perDay: 1024 ** 3 } });
  const shown = def.cell(row(2));
  const text = typeof shown === 'string' ? shown : shown.textContent;
  assert.match(text, /not final/);
  assert.match(shown.title || '', /2 days not final in the last 7 days/);
  const whole = def.cell(row(0));
  assert.doesNotMatch(typeof whole === 'string' ? whole : whole.textContent, /not final/);
});

test('Capacity\'s CSV carries the same "not final" marker as its cell', async () => {
  const CAP = await import(pathToFileURL(path.join(ROOT, 'ui/js/reports/capacity.js')).href);
  const def = CAP.capacityDefs().find((d) => d.key === 'perDay');
  const row = (perDayNotFinal) => ({ record: {}, perDayNotFinal, plan: { perDay: 1024 ** 3 } });
  assert.match(String(def.csv(row(2))), /not final/);
  assert.doesNotMatch(String(def.csv(row(0))), /not final/);
});

test('a final day an older version read with indices it could not read stays a warning', () => {
  const s = status({ final: true, readByOlder: true, finalNote: OLDER, indices: 3, unreadableIndices: 1 });
  assert.equal(s.kind, 'warn');
  assert.equal(s.text, `${OLDER} · 1 of 3 indices unreadable when read`);
  assert.equal(status({ final: true, readByOlder: true, finalNote: OLDER, indices: 3 }).kind, 'ok');
});
