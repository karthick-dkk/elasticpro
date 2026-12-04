/**
 * The scraper keeps a Measure's size values as sent (`--memory` clusters.<id>.repoSentAt) only
 * when Zabbix took every value of the batch: a host without the client plan template yet
 * rejects them, and once it is linked they must go again (review of d443d52, item 2).
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { sizesDelivered } = await import(pathToFileURL(path.join(ROOT, 'tools/lib/scrape-size.mjs')).href);

test('a Measure is kept as sent only when Zabbix rejected nothing', () => {
  const sent = [['prod', 1764800000000], ['dr', 1764700000000]];
  assert.deepEqual(sizesDelivered({ processed: 10, failed: 0, total: 10 }, sent), sent);
  assert.deepEqual(sizesDelivered({ processed: 9, failed: 1, total: 10 }, sent), [], 'one rejected: sent again next run');
  assert.deepEqual(sizesDelivered({ processed: 10, total: 10 }, sent), [], 'not said: not known to be taken');
  assert.deepEqual(sizesDelivered(null, sent), []);
  assert.deepEqual(sizesDelivered({ failed: 0 }, []), []);
});
