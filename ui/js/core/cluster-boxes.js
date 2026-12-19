/**
 * What the expanded Clusters row (overview.js `detail`) is drawn from, as plain data — pure,
 * so the page and tools/unit/cluster-boxes.test.mjs read ONE definition of each figure:
 *
 * - (disk levels are NOT defined here: the Size cell, the Disk usage cell, the Cluster disk pill and
 *   the nodes table all take theirs from core/alert-tuning.js diskState, the disk alert's lines;
 *   the cluster's own watermarks, core/disk-balance.js diskAgainstWatermarks, are said in words);
 * - a node's free size and whether it is a data node;
 * - which indices the Cluster health button lists (red cluster: red ones; yellow: yellow),
 *   their unassigned shards and the reason ElasticPro can honestly give for each;
 * - the donut segments of the Shard allocation and ILM cards and their pills;
 * - the Backups (SLM) card: which policy, its last run, or why there is nothing to show.
 *
 * Unknown is not zero: every function answers null / `known: false` when the cluster did not
 * say, and the page writes what would fix it.
 */

import { offText } from './collection.js';
import { pct } from '../lib/fmt.js';
import { shardAllocation, shardSummary, nodeTier, TIERS } from './cluster-detail.js';
import { ilmPolicyState, ilmErrorsOf, slmCoverage, slmLastRun, slmTakesText, logsOf, NOT_KNOWN } from './lifecycle-errors.js';

/* ----------------------------------- disks ----------------------------------- */

const fin = (v) => (v === null || v === undefined || v === '' ? NaN : Number(v));

/**
 * What is left on a node's disk, in bytes: `disk.total − disk.used` from `_cat/nodes`, else
 * its `disk.avail`; null when the node reported neither (unknown, not 0 B).
 */
export function nodeFreeBytes(n) {
  const total = fin(n && n['disk.total']), used = fin(n && n['disk.used']);
  if (isFinite(total) && isFinite(used) && total > 0) return Math.max(0, total - used);
  const avail = fin(n && n['disk.avail']);
  return isFinite(avail) ? Math.max(0, avail) : null;
}

/** A node that holds shards: the plain `data` role or any `data_*` tier / content role. */
export const isDataNode = (roles) => (roles || []).some((r) => r === 'data' || String(r).startsWith('data_'));

/**
 * The Nodes header's summary line from each node's role list: "6 · 3 master-eligible · 3 data
 * (2 hot, 1 warm) · ★ elected master". The tier breakdown is left out when no data node has a
 * tier role; the star clause only when a master was elected.
 */
export function nodesSummary(roleLists, hasElected) {
  const n = roleLists.length;
  const data = roleLists.filter(isDataNode);
  const tiers = TIERS.map((t) => [t, data.filter((r) => nodeTier(r) === t).length]).filter(([, k]) => k > 0);
  return [String(n), `${roleLists.filter((r) => r.includes('master')).length} master-eligible`,
    `${data.length} data${tiers.length ? ` (${tiers.map(([t, k]) => `${k} ${t}`).join(', ')})` : ''}`,
    hasElected ? '★ elected master' : null].filter(Boolean).join(' · ');
}

/* ---------------------------------- role chips ---------------------------------- */

/**
 * The chips a node's roles take in one table line. Every data role (`data`, `data_hot`,
 * `data_content`, …) is ONE plain `data` chip — no tier chip, no "data: hot·warm·…" label
 * (owner, 2026-11-07); which tiers it holds is in that chip's `title`. At most `max` chips are
 * drawn and the rest are counted ("+3"), their names in `more`. Coordinating-only (no roles)
 * is its own chip.
 * → { chips: [{ label, kind, roles, title }], more: [role names] }
 */
export function roleChips(roles, max = 3) {
  const list = roles || [];
  if (!list.length) return { chips: [{ label: 'coordinating', kind: 'other', roles: [], title: null }], more: [] };
  const dataRoles = list.filter((r) => r === 'data' || String(r).startsWith('data_'));
  const tiers = dataRoles.filter((r) => r !== 'data').map((r) => r.slice(5));
  const chips = [];
  let placed = false;
  for (const r of list) {
    if (dataRoles.includes(r)) {
      if (placed) continue;
      placed = true;
      chips.push({ label: 'data', kind: 'other', roles: dataRoles,
        title: tiers.length ? `Data tiers: ${tiers.join(', ')}${dataRoles.includes('data') ? ' (and the generic data role)' : ''}` : 'data (every tier)' });
    } else chips.push({ label: r, kind: null, roles: [r], title: null });
  }
  const shown = chips.slice(0, max), rest = chips.slice(max);
  return { chips: shown, more: rest.flatMap((c) => c.roles) };
}

/* ------------------------------- cluster health -------------------------------- */

/**
 * The indices the Cluster health button lists: the red ones when the cluster is red, the
 * yellow ones when yellow; null when green (or unknown) — there is nothing to open then.
 * `rows` is a `_cat/indices` answer ({ index, health, pri, rep }). → { health, rows } | null
 */
export function problemIndices(status, rows) {
  const s = String(status || '').toLowerCase();
  if (s !== 'red' && s !== 'yellow') return null;
  const list = (Array.isArray(rows) ? rows : []).filter((r) => String(r.health || '').toLowerCase() === s)
    .map((r) => ({ index: r.index, health: s, pri: fin(r.pri), rep: fin(r.rep) }))
    .sort((a, b) => (a.index < b.index ? -1 : a.index > b.index ? 1 : 0));
  return { health: s, rows: list };
}

/** "2 yellow indices", "1 red index". */
export const problemButtonText = (health, n) => `${n} ${health} ${n === 1 ? 'index' : 'indices'}`;

/**
 * Unassigned shards per index from a `_cat/shards` answer
 * ({ index, shard, prirep, state, 'unassigned.reason' }), for the indices in `only` (an iterable of
 * names; all when omitted). → Map(index → { primaries, replicas, codes })
 */
export function unassignedByIndex(shards, only) {
  const out = new Map();
  const keep = only ? new Set(only) : null;
  for (const s of Array.isArray(shards) ? shards : []) {
    if (String(s.state || '').toUpperCase() !== 'UNASSIGNED') continue;
    if (keep && !keep.has(s.index)) continue;
    const e = out.get(s.index) || { primaries: 0, replicas: 0, codes: [] };
    if (s.prirep === 'p') e.primaries += 1; else e.replicas += 1;
    const code = String(s['unassigned.reason'] || '').toUpperCase();
    if (code && !e.codes.includes(code)) e.codes.push(code);
    out.set(s.index, e);
  }
  return out;
}

/** "1 replica", "2 replicas", "1 primary, 1 replica"; null when none are unassigned. */
export function unassignedText(u) {
  if (!u) return null;
  const part = (n, one, many) => (n ? `${n} ${n === 1 ? one : many}` : null);
  return [part(u.primaries, 'primary', 'primaries'), part(u.replicas, 'replica', 'replicas')].filter(Boolean).join(', ') || null;
}

/** Elasticsearch's `unassigned.reason` codes in words. */
const REASON_WORDS = {
  INDEX_CREATED: 'index just created', CLUSTER_RECOVERED: 'cluster recovered', INDEX_REOPENED: 'index reopened',
  DANGLING_INDEX_IMPORTED: 'dangling index imported', NEW_INDEX_RESTORED: 'restoring a snapshot', EXISTING_INDEX_RESTORED: 'restoring a snapshot',
  REPLICA_ADDED: 'replica added', ALLOCATION_FAILED: 'allocation failed', NODE_LEFT: 'a node left the cluster',
  REROUTE_CANCELLED: 'reroute cancelled', REINITIALIZED: 'shard re-initialised', REALLOCATED_REPLICA: 'replica being moved',
  PRIMARY_FAILED: 'primary failed', FORCED_EMPTY_PRIMARY: 'primary forced empty', MANUAL_ALLOCATION: 'manual allocation',
};
export const reasonWords = (code) => REASON_WORDS[String(code || '').toUpperCase()] || String(code || '').toLowerCase().replace(/_/g, ' ');

/**
 * One line from an allocation-explain answer: the first node that said NO and the decider's own
 * sentence, else the answer's overall explanation. → { index, text } | null (nothing to say).
 * `GET _cluster/allocation/explain` with no body explains ONE unassigned shard (the first the
 * cluster finds); the core refuses the POST that would pick the shard (guard.rs is_read), so
 * a per-index explanation is not available to a read-only session.
 */
export function explainLine(res) {
  if (!res || typeof res !== 'object' || !res.index) return null;
  let text = '';
  for (const nd of res.node_allocation_decisions || []) {
    const no = (nd.deciders || []).find((x) => String(x.decision).toUpperCase() === 'NO');
    if (no && no.explanation) { text = `${nd.node_name ? `${nd.node_name}: ` : ''}${no.explanation}`; break; }
  }
  if (!text) text = String(res.allocate_explanation || res.can_allocate || (res.unassigned_info && res.unassigned_info.details) || '');
  text = text.replace(/\s+/g, ' ').trim();
  if (!text) return null;
  return { index: res.index, text: text.length > 160 ? `${text.slice(0, 157)}…` : text };
}

/**
 * The Reason cell of one listed index: the allocation-explain sentence when that explained
 * this index, else the `unassigned.reason` code in words, else null (unknown: the page says so).
 * → { text, source: 'allocation explain' | 'unassigned.reason' } | null
 */
export function reasonFor(index, unassigned, explained) {
  if (explained && explained.index === index) return { text: explained.text, source: 'allocation explain' };
  const u = unassigned && unassigned.get && unassigned.get(index);
  if (u && u.codes.length) return { text: u.codes.map(reasonWords).join(', '), source: 'unassigned.reason' };
  return null;
}

/* ---------------------------------- the donuts ---------------------------------- */

/**
 * Stroke segments for a donut drawn as circles of circumference 100 (r = 15.915):
 * [{ key, len, dash: 'len rest', offset }]. Zero parts are skipped; an empty total gives none
 * (the ring is drawn empty, not full).
 */
export function donutSegments(parts) {
  const total = (parts || []).reduce((s, p) => s + Math.max(0, p.n), 0);
  if (!total) return [];
  let cum = 0;
  const out = [];
  for (const p of parts) {
    if (!(p.n > 0)) continue;
    const len = (p.n / total) * 100;
    out.push({ key: p.key, len, dash: `${len.toFixed(2)} ${(100 - len).toFixed(2)}`, offset: -cum });
    cum += len;
  }
  return out;
}

const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/**
 * The Shard allocation card from `_cluster/health`. → null when health was not read;
 * else { pill: { tone, text }, figure: '99.4%' | null, parts: [{ key, label, n }], total }.
 * The split is cluster-detail.js shardAllocation's — Assigned / Moving / Unassigned, one wording
 * with Nodes & shards (moving is relocating + initializing, blue); the figure is the assigned share.
 */
export function shardCard(health) {
  const a = shardAllocation(health);
  if (!a) return null;
  let pill;
  if (a.unassigned > 0) pill = { tone: String(health.status) === 'red' ? 'red' : 'yellow', text: `${a.unassigned} unassigned` };
  else if (a.moving > 0) pill = { tone: 'blue', text: `${a.moving} moving` };
  else { const w = shardSummary(a); pill = { tone: 'green', text: w.charAt(0).toUpperCase() + w.slice(1) }; }
  const parts = [{ key: 'assigned', label: 'Assigned', n: a.assigned }, { key: 'moving', label: 'Moving', n: a.moving }, { key: 'unassigned', label: 'Unassigned', n: a.unassigned }];
  // No whole (a health without active_shards): no share and no ring; the counts it has, and why.
  return { pill, figure: a.assignedPct === null ? null : pct(a.assignedPct), parts, total: a.total, noTotal: a.noTotal };
}

/**
 * The ILM card for the cluster's log indices (`pattern`). "Not known" and "No policy" come from
 * ONE definition, lifecycle-errors.js ilmPolicyState, which the summary's ILM cell reads too:
 * an answer that could not be read is never shown as "No policy" (unknown is not zero).
 * → { known: false, state: 'unknown', pill, headline: 'Not known', why } when ILM's mode or which
 *     policy each log index has could not be read, the latest ask failed, or no log index was
 *     listed (possibly a missing privilege) — `why` goes in a tooltip, not on the card;
 *   { known: true, state: 'none', pill: No policy (red), headline: 'No policy for <logs>', logs, … }
 *     when Elasticsearch confirms no open log index has a policy;
 *   { known: true, state, pill, managed, total, parts, noPolicy: [names], errors: n, link: bool } else.
 * `managed` counts every log index under a policy (as the board's "42/42 managed" does); the
 * donut splits those into without-error and in-error. The Indices link is only offered when
 * some log index has no policy and none is in error (the owner's call, 2026-11-05).
 */
export function ilmCard(d, pattern) {
  const notKnown = (why) => ({ tone: 'grey', text: NOT_KNOWN, title: why });
  // Switched off for the cluster (Edit cluster › Collection): never asked; the card says so and where.
  if (d && d.switchedOff && d.switchedOff.ilm) {
    const why = `${offText('ilm')}.`;
    return { known: false, state: 'off', pill: { tone: 'grey', text: 'Off', title: why }, headline: 'Switched off', why };
  }
  const mode = d && d.ilm && d.ilm.operation_mode;
  if (!mode) return { known: false, state: 'unknown', pill: notKnown('ILM status has not been read.'), headline: NOT_KNOWN, why: 'ILM status has not been read.' };
  const running = String(mode).toUpperCase() === 'RUNNING';
  const st = ilmPolicyState(d, pattern);
  const cov = st.cov;
  const errs = ilmErrorsOf(d, pattern);
  if (st.state === 'unknown') {
    const why = `${st.unread.charAt(0).toUpperCase()}${st.unread.slice(1)}.`;
    return { known: false, state: 'unknown', pill: running ? notKnown(why) : { tone: 'red', text: 'Stopped' }, headline: NOT_KNOWN, why };
  }
  const withoutError = Math.max(0, cov.managed - errs.count);
  const parts = [{ key: 'ok', label: 'Managed', n: withoutError }, { key: 'err', label: 'ILM error', n: errs.count },
    { key: 'none', label: 'No policy', n: cov.unmanaged.length }];
  let pill;
  if (!running) pill = { tone: 'red', text: 'Stopped' };
  else if (errs.count) pill = { tone: 'yellow', text: plural(errs.count, 'error', 'errors') };
  else if (st.state === 'none') pill = { tone: 'red', text: 'No policy' };
  else if (st.state === 'some') pill = { tone: 'red', text: 'Logs not covered' };
  else pill = { tone: 'green', text: 'Healthy' };
  const out = { known: true, state: st.state, pill, managed: cov.managed, total: cov.total, parts, noPolicy: cov.unmanaged, errors: errs.count,
    link: cov.unmanaged.length > 0 && errs.count === 0 };
  if (st.state === 'none') { out.logs = logsOf(pattern); out.headline = `No policy for ${out.logs}`; }
  return out;
}

/* --------------------------------- Backups (SLM) --------------------------------- */

/**
 * The last runs of the given SLM policies as one answer (slmLastRun, one per policy):
 * { policy, status: 'Success'|'Failed'|null, at, headline, failed: [ids], never: [ids] }.
 * 'Failed' when any policy's last run failed, 'Success' only when every one succeeded, null when
 * one has never run. `policy` and `at` are the newest of the runs that decide it.
 */
export function lastSlmRun(slm, ids) {
  const runs = (slm || []).filter((p) => p && ids.includes(p.id)).map((p) => ({ policy: p.id, ...slmLastRun(p) }));
  const pick = (status) => runs.filter((r) => r.status === status).sort((a, b) => (b.at || 0) - (a.at || 0));
  const failed = pick('Failed'), never = pick(null), ok = pick('Success');
  const from = failed.length ? failed : never.length ? never : ok;
  const status = failed.length ? 'Failed' : never.length || !ok.length ? null : 'Success';
  const n = runs.length;
  const headline = failed.length ? (n > 1 ? `${failed.length} of ${n} failed` : 'Failed')
    : status === 'Success' ? 'Success' : n > 1 && ok.length ? `${never.length} of ${n} never ran` : 'Not run yet';
  return { policy: (from[0] || {}).policy || ids[0] || null, status, at: (from[0] || {}).at || null, headline,
    failed: failed.map((r) => r.policy), never: never.map((r) => r.policy) };
}

/**
 * The Backups (SLM) card. `view` is `lifecycleView('SLM', …)` — the one definition the
 * summary's SLM cell reads, so the card and the cell cannot disagree about "Not used".
 * → { kind, pill: { tone, text }, ... }:
 *   unused  — ULM archives the logs: grey, { note: bucket text }
 *   unknown — SLM status not read / not supported: { why }
 *   stopped — SLM is not RUNNING
 *   none    — running, but no scheduled policy takes the log pattern: { logs }
 *   ok      — lastSlmRun over every policy that takes log indices, and { takes: "logstash-*" or "part of logstash-*" }
 *   unread  — running, policies could not be read
 */
export function slmCard(d, view, pattern, ulm) {
  const logs = logsOf(pattern);
  if (view && view.word === 'Not used') {
    return { kind: 'unused', pill: { tone: 'grey', text: 'Not used' },
      note: ulm && ulm.bucket ? `Logs archived by ULM to ${ulm.bucket}` : 'Logs archived by ULM', bucket: (ulm && ulm.bucket) || '' };
  }
  if (!d || !d.slmStatus) {
    return { kind: 'unknown', pill: { tone: 'grey', text: d && d.slmSupported === false ? 'n/a' : NOT_KNOWN },
      why: d && d.slmSupported === false ? 'This cluster does not support SLM.' : 'SLM status has not been read.' };
  }
  const mode = d.slmStatus.operation_mode;
  const word = String(mode || '').charAt(0).toUpperCase() + String(mode || '').slice(1).toLowerCase();
  if (String(mode || '').toUpperCase() !== 'RUNNING') return { kind: 'stopped', pill: { tone: 'red', text: `SLM ${word}` } };
  const pill = { tone: 'green', text: 'SLM Running' };
  const cov = slmCoverage(d, pattern);
  if (!cov.known) return { kind: 'unread', pill: { tone: 'grey', text: 'SLM Running ?' } };
  if (!cov.ok) return { kind: 'none', pill, logs };
  return { kind: 'ok', pill, ...lastSlmRun(d.slm, cov.policies), others: cov.policies.length - 1,
    takes: slmTakesText(cov, pattern), part: !cov.whole.length };
}
