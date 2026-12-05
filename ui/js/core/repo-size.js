/**
 * The repository size as the core measured it (REPO_SIZE_GET / REPO_SIZE_RUN, 0.3.104): only
 * when somebody presses Measure (owner, 2026-12-04), kept on the server per cluster, so every
 * viewer sees the same figure.
 *
 * The core works the figure out at the end of each Measure (crates/elasticpro-core/src/repo_size.rs
 * size_of — the one definition, the space used by the kept snapshots) and keeps it with when and
 * by whom; core/volume.js repoSizeOf reads it for every page. Beside it the core keeps each
 * snapshot's incremental and total bytes (the Snapshots list's Size column, Backup disk's "added
 * in the last 7 days"); the per-shard sizes the figure is made from stay on the server.
 */

import { bridge } from './transport.js';

/** What a failed answer means, in words. */
export function repoSizeError(res) {
  if (!res) return 'no answer from the server';
  if (res.kind === 'bad_message') return 'this ElasticPro server does not measure snapshot sizes yet (its core is older than this page)';
  if (res.kind === 'forbidden') return 'your account may not read this cluster';
  if (res.kind === 'not_configured') return 'snapshot sizes are kept only on a hosted ElasticPro server';
  return res.message || res.kind || 'no answer from the server';
}

/**
 * `{ok: true, store}` (the core's answer) or `{ok: false, why}` for one cluster. `statusOnly`: the
 * light form a Measure in progress polls — running and queued only, the file not read. `sizeOnly`:
 * the figure without each snapshot's sizes.
 */
export async function getRepoSizes(clusterId, { statusOnly = false, sizeOnly = false } = {}) {
  const msg = { type: 'REPO_SIZE_GET', clusterId };
  if (statusOnly) msg.statusOnly = true;
  else if (sizeOnly) msg.sizeOnly = true;
  let res;
  try { res = await bridge(msg); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (res && res.ok) return { ok: true, store: res };
  return { ok: false, kind: (res && res.kind) || null, why: repoSizeError(res) };
}

/**
 * The failures that are no answer rather than an answer: the server not reached, nginx with no
 * core behind it or out of time, a queue full or a rate limit. A poll that got one of these is
 * asked again; any other (forbidden, an older core, not hosted, the session ended, a bad request)
 * is the answer, and asking again every 3 s would only repeat it.
 */
export const NO_ANSWER_KINDS = new Set(['worker_error', 'core_unavailable', 'core_timeout', 'proxy_rate_limited', 'overloaded']);
export const noAnswer = (g) => !g || !g.kind || NO_ANSWER_KINDS.has(g.kind);

/** Measure one cluster now. `{ok, runId}`, or `{ok: false, why, kind, retryAfterMs}`. */
export async function measureNow(clusterId) {
  let res;
  try { res = await bridge({ type: 'REPO_SIZE_RUN', clusterId }); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (res && res.ok) return { ok: true, runId: res.runId || null };
  return { ok: false, kind: res && res.kind, why: repoSizeError(res), retryAfterMs: res && res.retryAfterMs };
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
/** How often a Measure in progress is looked at (the light status form), and for how long at most. */
export const MEASURE_POLL_MS = 3000;
export const MEASURE_WAIT_MS = 25 * 60000;

/**
 * Wait for a cluster's Measure to end: the light status form every MEASURE_POLL_MS, at most
 * MEASURE_WAIT_MS, or until `going()` says to stop (the page closed). `onQueued(queued)` hears
 * when it moves between queued and measuring. A poll that gets no answer (`noAnswer`) is not the
 * end of the Measure: it is asked again at the next poll (until the deadline), so the card does not
 * read the figure while the Measure is still going and stay on "Measuring…". A refusal (forbidden,
 * an older core, not hosted, the session ended) is the end of the wait: the caller reads again and
 * says why. Resolves `{ended: true}`, or `{stopped: why}` on a refusal.
 */
export async function waitMeasured(clusterId, { going = () => true, onQueued = () => {}, sleepFn = sleep, poll = getRepoSizes, now = Date.now } = {}) {
  const until = now() + MEASURE_WAIT_MS;
  let queued = null;
  while (now() < until && going()) {
    await sleepFn(MEASURE_POLL_MS);
    const g = await poll(clusterId, { statusOnly: true });
    if (!g.ok) {
      if (noAnswer(g)) continue;
      return { stopped: g.why || g.kind };
    }
    if (!(g.store.running || g.store.queued)) return { ended: true };
    if (queued !== !!g.store.queued) { queued = !!g.store.queued; onQueued(queued); }
  }
  return { ended: false };
}

/**
 * Each snapshot's measurement as maps keyed `repo/snapshot`: `inc` (added), `total` (holds in
 * all), `failed` (asked, no size), `measuredAt`.
 */
export function sizesFrom(store) {
  const inc = new Map(), total = new Map(), failed = new Map(), measuredAt = new Map();
  const repos = (store && store.repos) || {};
  for (const [repo, r] of Object.entries(repos)) {
    for (const [snap, s] of Object.entries((r && r.snapshots) || {})) {
      const k = `${repo}/${snap}`;
      const i = Number(s && s.incremental), t = Number(s && s.total);
      if (s && s.incremental !== null && s.incremental !== undefined && isFinite(i)) inc.set(k, i);
      if (s && s.total !== null && s.total !== undefined && isFinite(t)) total.set(k, t);
      if (s && s.error && !inc.has(k)) failed.set(k, String(s.error));
      if (s && s.measuredAt) measuredAt.set(k, Number(s.measuredAt));
    }
  }
  return { inc, total, failed, measuredAt };
}
