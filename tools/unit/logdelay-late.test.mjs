/**
 * Log Delay › Reports (0.3.106): ui/js/core/logdelay-late.js — IST days and weeks, the calendar,
 * the export message, the graph's geometry, and the route. Unknown is not zero throughout.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const L = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/logdelay-late.js')).href);
const R = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/logdelay-report.js')).href);

test('days are IST: 23:59 IST and 00:01 IST the next day are two days, whatever the browser zone', () => {
  assert.equal(L.istDay(Date.parse('2026-12-03T18:29:00Z')), '2026-12-03'); // 23:59 IST
  assert.equal(L.istDay(Date.parse('2026-12-03T18:31:00Z')), '2026-12-04'); // 00:01 IST
  assert.equal(L.dmy('2026-12-03'), '03-12-2026');
  assert.equal(L.addDays('2026-12-31', 1), '2027-01-01');
});

test('a week starts on Thursday; Wednesday belongs to the week before', () => {
  assert.equal(L.weekOf('2026-12-03'), '2026-12-03'); // Thu
  assert.equal(L.weekOf('2026-12-02'), '2026-11-26'); // Wed
  assert.equal(L.weekOf('2026-12-04'), '2026-12-03'); // Fri
  assert.equal(L.weekText('2026-11-26'), '26 Nov – 2 Dec');
});

test('the calendar: Monday first, the last 90 days pickable, a dot on built days', () => {
  const weeks = L.calendarGrid('2026-12', '2026-12-04', new Set(['2026-12-03']));
  assert.equal(weeks[0][0].key, '2026-11-30', 'December 2026 starts on a Tuesday: Monday 30 Nov leads');
  assert.ok(weeks.every((w) => w.length === 7));
  const cell = (k) => weeks.flat().find((c) => c.key === k);
  assert.equal(cell('2026-12-03').built, true);
  assert.equal(cell('2026-12-02').built, false);
  assert.equal(cell('2026-12-05').pick, false, 'a day after today cannot be picked');
  assert.equal(cell('2026-12-04').today, true);
  assert.equal(L.canPick('2026-09-06', '2026-12-04'), true);
  assert.equal(L.canPick('2026-09-05', '2026-12-04'), false, 'the 91st day back is gone from the store');
  assert.equal(L.monthStep('2026-12', 1), '2027-01');
  assert.equal(L.monthTitle('2027-01'), 'January 2027');
});

test('a percentage nothing was measured for is "no data", never 0 %', () => {
  assert.equal(L.pctText({ late: 0, measured: 0, pct: null }), 'no data');
  assert.equal(L.pctText(null), 'still being read', 'a count not read yet is not "no data"');
  assert.equal(L.pctText(undefined), 'still being read');
  assert.equal(L.pctText({ late: 0, measured: 12, pct: 0 }), '0.0 %');
  assert.equal(L.ofText({ late: 3, measured: 40, pct: 7.5 }), '3 of 40');
  assert.equal(L.minutesText(330.0594), '330.059', 'raw minutes, three places');
  assert.equal(L.cellText({ company: null }, 'company'), '—', 'a field not in the logs');
});

test('Find matches every word in any column', () => {
  const rows = [{ clusterName: 'Cluster-1', srcHostname: 'fw-edge-01', logType: 'firewall', delayMin: 142.6 }, { clusterName: 'Cluster-2', srcHostname: 'pci-app', logType: 'syslog', delayMin: 330.059 }];
  assert.deepEqual(L.findRows(rows, 'cluster-2 syslog').map((r) => r.srcHostname), ['pci-app']);
  assert.equal(L.findRows(rows, '').length, 2);
  // 0.3.108: a week's day with nothing measured has a line of its own, in its place among the days.
  const late = [{ day: '2026-11-26', date: '26-11-2026' }, { day: '2026-12-02', date: '02-12-2026' }];
  const days = [{ day: '2026-11-26', nothingMeasured: false }, { day: '2026-12-01', date: '01-12-2026', nothingMeasured: true, notMeasured: ['Beta'] },
    { day: '2026-12-02', nothingMeasured: false }];
  const all = L.withDaysNotMeasured(late, days);
  assert.deepEqual(all.map((r) => r.day), ['2026-11-26', '2026-12-01', '2026-12-02']);
  assert.deepEqual(all[1], { notMeasuredDay: true, day: '2026-12-01', date: '01-12-2026', clusters: ['Beta'] });
  assert.deepEqual(L.findRows(all, '01-12-2026').map((r) => r.day), ['2026-12-01'], 'Find by the date finds the day');
  assert.equal(L.findRows(all, 'not measured').length, 1);
  assert.equal(L.withDaysNotMeasured([], [{ day: '2026-12-01', nothingMeasured: true }]).length, 1, 'no late row at all: the day still says so');
  assert.equal(L.withDaysNotMeasured(late, null).length, 2);
  assert.deepEqual(L.findClusters([{ id: 'a', name: 'acme-prod' }, { id: 'b', name: 'retail' }], 'ACME').map((c) => c.id), ['a']);
});

test('the export: the whole report, or the clusters ticked; the trend carries its step and days', () => {
  assert.deepEqual(L.exportMessage({ report: 'datewise', period: '2026-12-03' }), { type: 'LOGDELAY_REPORT_XLSX', report: 'datewise', day: '2026-12-03' });
  assert.deepEqual(L.exportMessage({ report: 'weekly', period: '2026-11-26', chosen: ['a', 'b'], scope: ['x'] }),
    { type: 'LOGDELAY_REPORT_XLSX', report: 'weekly', week: '2026-11-26', clusterIds: ['a', 'b'] });
  assert.deepEqual(L.exportMessage({ report: 'datewise', period: '2026-12-03', chosen: null, scope: ['x'] }).clusterIds, ['x'], 'the top bar’s cluster');
  assert.deepEqual(L.exportMessage({ report: 'trend', step: '6h', days: 30, series: ['a'] }),
    { type: 'LOGDELAY_REPORT_XLSX', report: 'trend', step: '6h', days: 30, series: ['a'] });
});

test('a gap breaks the line rather than drawing it at zero', () => {
  const runs = L.lineRuns([1, 2, null, 4], 300, 100, 4);
  assert.equal(runs.length, 2);
  assert.equal(runs[0], '0.0,75.0 100.0,50.0');
  assert.equal(runs[1], '300.0,0.0');
  assert.equal(L.niceMax(6.9), 10);
  assert.equal(L.niceMax(0), 1);
  assert.deepEqual(L.tickIndexes(3), [0, 1, 2]);
  assert.equal(L.tickIndexes(90, 8).at(-1), 89);
  // 0.3.108: the edge points sit `pad` in, so a lone dot on the last day is whole.
  assert.equal(L.lineRuns([1, 2], 300, 100, 4, 10)[0], '10.0,75.0 290.0,50.0');
  assert.equal(L.xAt(6, 7, 640, 16), 624);
  assert.equal(L.xAt(0, 1, 640, 16), 320);
  // Labels that would run into each other give way; the last is always shown.
  assert.deepEqual([...L.labelsThatFit([[0, 60], [50, 110], [100, 160], [150, 210]])], [0, 3], 'the one before the last gives way');
  assert.deepEqual([...L.labelsThatFit([[0, 60], [50, 110], [100, 160], [170, 230]])], [0, 2, 3]);
  assert.deepEqual([...L.labelsThatFit([[0, 60], [80, 140], [160, 220]])], [0, 1, 2], 'room for all: all shown');
  assert.deepEqual([...L.labelsThatFit([[0, 60], [50, 110], [120, 180], [170, 230]])], [0, 3]);
  assert.deepEqual([...L.labelsThatFit([])], []);
  assert.deepEqual(L.lineStyle(4), { colour: '#1f7a3a', dashed: true }, 'lines 5–8 dashed');
  assert.equal(L.DELAY_COLOUR, '#3fae5a');
  assert.equal(L.CRITICAL_COLOUR, '#2f7fd6');
});

test('the Reports tab has its own route, its segment kept', () => {
  assert.equal(R.ldHash('reports', null, null, { seg: 'trend' }), '#/log-delay/reports/trend');
  assert.equal(R.ldHash('reports', null, null, {}), '#/log-delay/reports');
  assert.equal(R.ldRoute('#/log-delay/reports/weekly').seg, 'weekly');
  assert.equal(R.ldRoute('#/log-delay/reports/nonsense').seg, 'datewise');
  assert.equal(R.ldTab('reports'), 'reports');
});

test('+ Generate is an operator’s or admin’s who sees every cluster; never a play screen', () => {
  assert.equal(L.mayGenerate(null), true, 'no accounts (portable)');
  assert.equal(L.mayGenerate({ role: 'user' }), false);
  assert.equal(L.mayGenerate({ role: 'operator' }), true);
  assert.equal(L.mayGenerate({ role: 'admin', scoped: true }), false, 'limited to some clusters: the core refuses it too');
  assert.equal(L.mayGenerate({ role: 'admin', playOnly: true }), false);
  assert.equal(L.mayReindex({ role: 'operator' }), false);
  assert.equal(L.mayReindex({ role: 'admin' }), true);
});

test('a mail is said as it stands; no cluster measured is not known, never 0', () => {
  assert.equal(L.mailText({ status: 'sent', to: 3 }), 'mailed to 3');
  assert.match(L.mailText({ status: 'failed', attempts: 1, error: 'refused', nextAt: Date.parse('2026-12-04T19:35:00Z') }), /try 1\): refused — tried again at 01:05 IST/);
  assert.equal(L.mailText({ status: 'failed', attempts: 4, error: 'refused', nextAt: null }), 'mail failed: refused');
  assert.equal(L.mailText({ status: 'pending' }), 'mail pending');
  assert.match(L.mailText({ status: 'pending', error: 'the send-once marker could not be written (disk full): nothing was sent', nextAt: Date.parse('2026-12-04T19:35:00Z') }),
    /^mail not tried: the send-once marker .* — tried again at 01:05 IST$/, 'a try given back says why and when again');
  assert.match(L.mailText({ status: 'pending', notTried: 3, error: 'the send-once marker could not be written (disk full): nothing was sent', nextAt: Date.parse('2026-12-04T19:35:00Z') }),
    /^mail not tried \(3 times in a row\): the send-once marker .* — tried again at 01:05 IST$/, 'tries given back in a row are counted');
  assert.match(L.mailText({ status: 'off', error: 'no recipients' }), /^not mailed: no recipients/);
  assert.equal(L.notListedText(['zbx-a']), '1 cluster not in the cluster list now: zbx-a');
  assert.equal(L.notListedText(['a', 'b']), '2 clusters not in the cluster list now: a, b');
  assert.equal(L.notListedText([]), '');
  assert.equal(L.noneMeasured({ clustersMeasured: 0, clustersPartly: 0, clusters: 2, nothingMeasured: true }), true);
  assert.equal(L.noneMeasured({ clustersMeasured: 0, clustersPartly: 1, clusters: 2, nothingMeasured: false }), false, 'partly measured: its late devices are known');
  assert.equal(L.noneMeasured({ clustersMeasured: 2, clustersPartly: 0, clusters: 2, devicesMeasured: 0, nothingMeasured: true }), true, 'clusters read, no device measured: not known');
  assert.equal(L.noneMeasured({ clustersMeasured: 2, clusters: 2 }), true, 'the core’s flag missing: not taken as measured');
  assert.equal(L.noneMeasured(null), true);
  assert.equal(L.clustersText({ clustersMeasured: 3, clustersPartly: 1, clusters: 5 }), '3 of 5 clusters measured, 1 partly');
  assert.equal(L.soFarText('14:05'), 'so far, until 14:05 IST — not final');
});

test('a graph of devices steps in whole devices; a lone day with data is a dot, not invisible', () => {
  assert.equal(L.countMax(0), 4);
  assert.equal(L.countMax(5), 8, 'four whole steps of 2');
  assert.equal(L.countMax(13), 16);
  for (const m of [3, 5, 9, 13, 22]) assert.ok(Number.isInteger(L.countMax(m) / 4), `${m}: every tick a whole number`);
  assert.deepEqual(L.loneIndexes([null, 3, null, 1, 2, null, 5]), [1, 6], 'no known neighbour on either side');
  assert.deepEqual(L.loneIndexes([4]), [0]);
  assert.deepEqual(L.loneIndexes([1, 2]), []);
});
