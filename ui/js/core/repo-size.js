/**
 * Each snapshot's size as the core measured it (REPO_SIZE_GET / REPO_SIZE_RUN, 0.3.104): every
 * few days in the background and when somebody presses Measure, kept on the server per cluster,
 * so every viewer sees the same figure.
 *
 * The server keeps per snapshot what it added to the repository (`incremental`) and everything it
 * needs to restore (`total`). It keeps no sum: the pages work the size out against the listing
 * they hold (core/volume.js repoBytesOf — the one definition of a repository's size: the oldest
 * kept successful snapshot's total plus what each later one added). The browser's own per-snapshot cache
 * (lib/idb.js repoSizeCache, which the Clusters page and Reports read and fill) is seeded from
 * what the server holds, both figures, so all of them say the same.
 */

import { bridge } from './transport.js';
import { repoSizeCache } from '../lib/idb.js';

/** How often the background measurement runs, per cluster (the core's `everyDays` wins). */
export const EVERY_DAYS = 5;

/** What a failed answer means, in words. */
export function repoSizeError(res) {
  if (!res) return 'no answer from the server';
  if (res.kind === 'bad_message') return 'this ElasticPro server does not measure snapshot sizes yet (its core is older than this page)';
  if (res.kind === 'forbidden') return 'your account may not read this cluster';
  if (res.kind === 'not_configured') return 'snapshot sizes are kept only on a hosted ElasticPro server';
  return res.message || res.kind || 'no answer from the server';
}

/**
 * `{ok: true, store}` (the core's answer) or `{ok: false, why}` for one cluster. `statusOnly`:
 * the light form a Measure in progress polls — running, queued, measuredAt, lastRun; no sizes.
 */
export async function getRepoSizes(clusterId, { statusOnly = false } = {}) {
  let res;
  try { res = await bridge(statusOnly ? { type: 'REPO_SIZE_GET', clusterId, statusOnly: true } : { type: 'REPO_SIZE_GET', clusterId }); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (res && res.ok) return { ok: true, store: res };
  return { ok: false, why: repoSizeError(res) };
}

/** Measure one cluster now. `{ok, runId}`, or `{ok: false, why, kind, retryAfterMs}`. */
export async function measureNow(clusterId) {
  let res;
  try { res = await bridge({ type: 'REPO_SIZE_RUN', clusterId }); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (res && res.ok) return { ok: true, runId: res.runId || null };
  return { ok: false, kind: res && res.kind, why: repoSizeError(res), retryAfterMs: res && res.retryAfterMs };
}

/**
 * The store's measurements as maps keyed `repo/snapshot`, the way the browser cache keys them:
 * `inc` (added), `total` (holds in all), `failed` (asked, no size), `measuredAt`, `shards` (the
 * per-shard figures, {index: [inc0, tot0, inc1, tot1, …]}, of the snapshots measured since 0.3.104;
 * null for one whose answer had none).
 */
export function sizesFrom(store) {
  const inc = new Map(), total = new Map(), failed = new Map(), measuredAt = new Map(), shards = new Map();
  const repos = (store && store.repos) || {};
  for (const [repo, r] of Object.entries(repos)) {
    for (const [snap, s] of Object.entries((r && r.snapshots) || {})) {
      const k = `${repo}/${snap}`;
      const i = Number(s && s.incremental), t = Number(s && s.total);
      if (s && s.incremental !== null && s.incremental !== undefined && isFinite(i)) inc.set(k, i);
      if (s && s.total !== null && s.total !== undefined && isFinite(t)) total.set(k, t);
      if (s && s.error && !inc.has(k)) failed.set(k, String(s.error));
      if (s && s.measuredAt) measuredAt.set(k, Number(s.measuredAt));
      if (s && s.shards && typeof s.shards === 'object') shards.set(k, s.shards);
      else if (s && s.noShards === true) shards.set(k, null);   // asked: the answer had none
    }
  }
  return { inc, total, failed, measuredAt, shards };
}

/**
 * Put the server's measurements into a browser cache: `map` (`repo/snapshot` → incremental bytes)
 * and, when given, `totals` (→ total bytes). The server's figure wins over one the browser
 * measured itself (they are the same _status numbers; the server's is the one everybody sees).
 * `shards`, when given, takes the per-shard figures (kept in memory only).
 * Returns how many incremental entries it put.
 */
export function seedSizes(map, store, totals = null, shards = null) {
  const { inc, total, shards: per } = sizesFrom(store);
  let n = 0;
  for (const [k, v] of inc) { if (map.get(k) !== v) { map.set(k, v); n++; } }
  if (totals) for (const [k, v] of total) totals.set(k, v);
  if (shards) for (const [k, v] of per) shards.set(k, v);
  return n;
}

/**
 * The browser cache of one cluster (lib/idb.js repoSizeCache), seeded from the server once both
 * are read: its `ready` resolves when they are. `server` is the core's answer, or null when it
 * could not be read (the browser's own entries still stand — never a wrong figure, only fewer).
 */
export function seededSizeCache(clusterId) {
  const cache = repoSizeCache(clusterId);
  cache.server = null;
  cache.serverWhy = '';
  // The per-shard figures: the server's, and those this browser measures (core/volume.js
  // measureRepoBytes); in memory only.
  cache.shards = cache.shards || new Map();
  const own = cache.ready;
  cache.ready = Promise.all([own, getRepoSizes(clusterId)]).then(([, s]) => {
    if (s.ok) { cache.server = s.store; seedSizes(cache.map, s.store, cache.totals, cache.shards); } else cache.serverWhy = s.why;
  }).catch(() => {});
  return cache;
}
