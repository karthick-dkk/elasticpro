/**
 * What the Nodes & shards page decides before it draws anything — pure, so the rules are
 * tested on their own (tools/unit/nodes-shards.test.mjs) and defined once for every caller
 * (pages/shards.js draws them; nothing else computes these figures).
 *
 *   - how a shard population splits (assigned / moving / unassigned);
 *   - which indices are hidden (a name starting with ".") and when they are shown anyway;
 *   - the one set of thresholds a node's usage bars are coloured by, and how a load
 *     average becomes a bar: load over the node's processors, or no bar at all.
 */

import { parseRetention } from './volume.js';
import { HEAP_HIGH_PERCENT, heapOverHigh } from './alert-rules.js';

/* --------------------------------- shards --------------------------------- */

// The shard split (assigned / moving / unassigned) is core/cluster-detail.js shardAllocation, from
// cluster health: one definition for every card. The listing below gives only the detail.

/**
 * The unassigned shards by the reason Elasticsearch recorded (`unassigned.reason`), most
 * frequent first; a shard with no reason is counted under "not recorded".
 */
export function unassignedByReason(rows) {
  const out = new Map();
  for (const x of rows || []) {
    if (String((x && x.state) || '').toUpperCase() !== 'UNASSIGNED') continue;
    const r = (x.reason || '').trim() || 'not recorded';
    out.set(r, (out.get(r) || 0) + 1);
  }
  return [...out.entries()].sort((a, b) => b[1] - a[1]).map(([reason, count]) => ({ reason, count }));
}

/** The values `cluster.routing.allocation.enable` takes, in the order the menu offers them. */
export const ALLOCATION_VALUES = Object.freeze(['all', 'primaries', 'new_primaries', 'none']);

/** What each value means, in the words the confirm dialog uses — the consequence, not the name. */
export const ALLOCATION_MEANING = Object.freeze({
  all: 'every shard may be placed and moved — the normal state',
  primaries: 'only primary shards are placed; replicas stay where they are or unassigned',
  new_primaries: 'only the primaries of newly created indices are placed; nothing else moves',
  none: 'no shard will be placed or moved until it is switched back',
});

/**
 * `cluster.routing.allocation.enable` out of `GET _cluster/settings?include_defaults=true`:
 * a transient setting over a persistent one over the default. `{value, source}` with source
 * 'transient' | 'persistent' | 'default', or null when the answer carries none of the three —
 * "not known", never a guess.
 */
export function allocationSetting(answer) {
  if (!answer || typeof answer !== 'object') return null;
  const KEY = 'cluster.routing.allocation.enable';
  const pick = (block) => {
    if (!block || typeof block !== 'object') return undefined;
    if (typeof block[KEY] === 'string') return block[KEY];                     // flat_settings
    const v = block.cluster && block.cluster.routing && block.cluster.routing.allocation && block.cluster.routing.allocation.enable;
    return typeof v === 'string' ? v : undefined;
  };
  for (const source of ['transient', 'persistent', 'defaults']) {
    const v = pick(answer[source]);
    if (v !== undefined) return { value: v.toLowerCase(), source: source === 'defaults' ? 'default' : source };
  }
  return null;
}

/**
 * The search and write pools' queue sizes out of `GET _nodes/_all/os,thread_pool` (the same call
 * that brings the processor counts): `{search: {size, nodes}, write: {size, nodes}}` where `size`
 * is the one size every node reported, or null when they differ or none did, and `nodes` how
 * many reported one. -1 (unbounded) is kept as -1.
 */
export function queueSizes(answer) {
  const out = {};
  const nodes = answer && answer.nodes && typeof answer.nodes === 'object' ? Object.values(answer.nodes) : [];
  for (const pool of ['search', 'write']) {
    const seen = new Set(); let n = 0;
    for (const node of nodes) {
      const v = node && node.thread_pool && node.thread_pool[pool] ? node.thread_pool[pool].queue_size : undefined;
      const num = typeof v === 'string' ? Number(v.replace(/k$/i, '000')) : Number(v);
      if (v !== undefined && v !== null && Number.isFinite(num)) { seen.add(num); n++; }
    }
    out[pool] = { size: seen.size === 1 ? [...seen][0] : null, nodes: n };
  }
  return out;
}

/** A node id as the table shows it: the first eight characters; the whole id is the tooltip. */
export function shortNodeId(id) {
  const s = String(id || '');
  return s.length > 8 ? s.slice(0, 8) : s;
}

/** Elasticsearch's own convention: an index whose name starts with "." is hidden/system. */
export function isHiddenIndex(name) {
  return String(name || '').startsWith('.');
}

/**
 * Whether hidden indices belong in the table: the box is ticked, or the name filter itself
 * starts with "." — typing ".kibana" is asking for them, whatever the box says.
 */
export function wantsHidden(showHidden, indexFilter) {
  return !!showHidden || String(indexFilter || '').trim().startsWith('.');
}

/**
 * The shard rows the table works from, and how many were kept out of it because their
 * index is hidden — the head says so, so nothing disappears silently.
 */
export function visibleShards(rows, showHidden, indexFilter) {
  const all = rows || [];
  if (wantsHidden(showHidden, indexFilter)) return { rows: all, hidden: 0 };
  const kept = all.filter((s) => !isHiddenIndex(s.index));
  return { rows: kept, hidden: all.length - kept.length };
}

/* ---------------------------------- nodes ---------------------------------- */

/**
 * Where a node's heap, RAM, CPU or load turns amber, then red, in per cent. `heap` is where the
 * JVM starts collecting hard and turns red at the High alert's line (alert-rules.js
 * HEAP_HIGH_PERCENT), so a cell and the alert it raises agree; `load` is what RAM, CPU and the
 * load average are read against, there being no Elasticsearch-defined line for those. Every node
 * table reads these through common.js usageBar (0.3.106: the hover view had a second set).
 * Disk is NOT here: a disk percentage takes its level and colour from core/alert-tuning.js
 * diskState, the one definition the disk alert reads too (0.3.114: 80/90 here disagreed with it).
 */
export const USAGE_THRESHOLDS = Object.freeze({
  heap: Object.freeze({ warn: 75, crit: HEAP_HIGH_PERCENT }),
  load: Object.freeze({ warn: 80, crit: 90 }),
});

/** A figure _cat left blank, or nothing at all: not a number, and never 0 (Number('') is). */
const blank = (v) => v === '' || v === null || v === undefined || (typeof v === 'string' && !v.trim());

/** 'ok' | 'warn' | 'crit' for a heap or load percentage, or null when it is not a number (unknown is not zero). */
export function usageLevel(p, kind = 'load') {
  // A disk is coloured by alert-tuning.js diskState; asked here, it would get a second set of lines.
  if (kind === 'disk') throw new TypeError('usageLevel: a disk percentage takes its level from alert-tuning.js diskState');
  const n = blank(p) ? NaN : Number(p);
  if (!Number.isFinite(n)) return null;
  const t = USAGE_THRESHOLDS[kind] || USAGE_THRESHOLDS.load;
  // Heap: red exactly where the High alert counts a reading (alert-rules.js heapOverHigh: over 85 %, not at it).
  const crit = kind === 'heap' ? heapOverHigh(n) : n >= t.crit;
  return crit ? 'crit' : n >= t.warn ? 'warn' : 'ok';
}

/**
 * A load average as a percentage of the node's processors, capped at 100 — a load of 2.0
 * on 4 cores is half busy. null when either figure is not known: a bar drawn against a
 * guessed core count would be a measurement nobody took.
 */
export function loadPercent(load, cores) {
  const l = blank(load) ? NaN : Number(load), c = blank(cores) ? NaN : Number(cores);
  if (!Number.isFinite(l) || l < 0 || !Number.isFinite(c) || c <= 0) return null;
  return Math.min(100, (l / c) * 100);
}

/**
 * Each node's processor count by node name, from `GET _nodes/_all/os` (`os.allocated_processors`,
 * what Elasticsearch sizes its thread pools by). A node that did not report one is absent.
 */
export function coresByNode(answer) {
  const out = new Map();
  const nodes = answer && answer.nodes && typeof answer.nodes === 'object' ? answer.nodes : {};
  for (const n of Object.values(nodes)) {
    const cores = n && n.os ? Number(n.os.allocated_processors) : NaN;
    if (n && n.name && Number.isFinite(cores) && cores > 0) out.set(n.name, cores);
  }
  return out;
}

/* --------------------------------- retention --------------------------------- */

/**
 * Indices whose data is older than the retention the cluster promises (`liveRetention`,
 * "30d" / "6M" — core/volume.js parseRetention): still on disk, still costing, past the point
 * the policy said they would be kept. Read from the date in each index's name (`day`), so a
 * cluster whose indices are not dated reports none rather than guessing; no retention set
 * reports none with an empty `policy`. The one definition for the Nodes & shards glance and
 * the Clusters › Overview ILM card.
 * → { list: [indices, oldest first], bytes, policy: 'N days' | '' }
 */
export function staleIndices(liveRetention, indices, now = Date.now()) {
  const ret = parseRetention(liveRetention);
  if (!ret || !Array.isArray(indices)) return { list: [], bytes: 0, policy: '' };
  const cutoff = new Date(now - ret.days * 86400000).toISOString().slice(0, 10);
  const list = indices.filter((i) => i.day && i.day < cutoff)
    .sort((a, b) => String(a.day).localeCompare(String(b.day)));
  return { list, bytes: list.reduce((n, i) => n + (i.size || 0), 0), policy: ret.label };
}

/* ----------------------------- disk and dangling ----------------------------- */

/** A byte count as a number, or null when Elasticsearch did not report one (unknown is not zero). */
const byteCount = (v) => (v === null || v === undefined || v === '' || !isFinite(Number(v)) ? null : Number(v));

/**
 * What the cluster's disk is used by, over its nodes (`_cat/allocation` rows): the index data
 * Elasticsearch has open (`disk.indices`), what else is in use (used - indices: translogs, blocks
 * the file system reserves, logs, the operating system, dangling shard data), and what is free.
 * A figure one node did not report is null for the whole cluster, and so is a negative remainder.
 */
export function diskUse(rows) {
  const sum = (k) => {
    const v = (rows || []).map((r) => byteCount(r && r[k]));
    return v.length && v.every((x) => x !== null) ? v.reduce((n, x) => n + x, 0) : null;
  };
  const total = sum('disk.total'), used = sum('disk.used'), free = sum('disk.avail'), indices = sum('disk.indices');
  return { total, used, free, indices, notIndices: used !== null && indices !== null && used >= indices ? used - indices : null };
}

/**
 * The node whose disk is fullest, over `_cat/allocation` rows: its used ÷ total when both are
 * reported, else its `disk.percent`. `{name, percent}`, or null when no node reported one. The one
 * definition the Clusters expanded row, Nodes & shards and the disk cell's tooltip read.
 */
export function fullestNode(rows) {
  let best = null;
  for (const r of rows || []) {
    if (!r) continue;
    const total = byteCount(r['disk.total']), used = byteCount(r['disk.used']);
    const raw = r['disk.percent'];
    const p = total > 0 && used !== null ? (used / total) * 100
      : raw !== '' && raw !== null && raw !== undefined ? Number(raw) : NaN;
    if (Number.isFinite(p) && (!best || p > best.percent)) best = { name: r.node, percent: p };
  }
  return best;
}

/**
 * THE disk percentage a cluster is coloured, sorted and alerted by (0.3.114): its fullest data
 * node's (fullestNode over the `_cat/allocation` rows in `disk.nodes`) — Elasticsearch acts on a
 * node, not on the average, so a cluster at 78 % with one node at 91 % is a node about to stop
 * taking shards. The cluster's own used ÷ total only when no node reported a figure.
 * `{pct, node, of}`: `of` is 'node' or 'cluster' — say which on screen — and `pct` null when
 * neither is known. The Clusters list's Size % and Disk usage colour, its Disk sort, the disk
 * alert (state.js) and the hover view's Cluster disk pill read it.
 */
export function clusterDiskPercent(disk) {
  const best = fullestNode(disk && disk.nodes);
  if (best) return { pct: best.percent, node: best.name, of: 'node' };
  const p = disk && disk.percent !== null && disk.percent !== undefined ? Number(disk.percent) : NaN;
  return Number.isFinite(p) ? { pct: p, node: null, of: 'cluster' } : { pct: null, node: null, of: null };
}

/**
 * The cluster disk ring (Clusters › Cluster disk, Nodes & shards › Disk & dangling indices), one
 * definition: `u` (diskUse), `known` (total, used and free all reported), `drawn` (known, and the
 * index data too: the ring's three parts), `inUse` (used ÷ total, %, or null) and `fullest`.
 * Not known is not drawn — a free space not reported is never a zero slice.
 */
export function diskRing(rows) {
  const u = diskUse(rows);
  const known = !!u.total && u.used !== null && u.free !== null;
  return { u, known, drawn: known && u.notIndices !== null, inUse: known ? (u.used / u.total) * 100 : null, fullest: fullestNode(rows) };
}

/**
 * The answer of `GET /_dangling`: the indices, and how many nodes answered and did not. Null when
 * it is not one; "none" is only ever said of a list Elasticsearch sent.
 */
export function danglingAnswer(ans) {
  if (!ans || !Array.isArray(ans.dangling_indices)) return null;
  const n = ans._nodes || {};
  return {
    indices: ans.dangling_indices,
    answered: byteCount(n.successful),
    failed: byteCount(n.failed) || 0,
  };
}

/** Why the dangling list could not be read, and what would make it readable. */
export function danglingProblem(status, message) {
  if (status === 403) return { why: message, fix: 'Give the cluster account the Elasticsearch cluster privilege "manage": listing dangling indices needs it.' };
  if (status === 400 || status === 404 || status === 405) return { why: `Elasticsearch did not accept GET /_dangling (${message})`, fix: 'The list exists from Elasticsearch 7.9 on. On an older cluster, look in the data path on each node.' };
  return { why: message, fix: 'Try again; if it stays, run GET /_dangling in the REST console to see the whole answer.' };
}

/** How far past the gap a tick lands: the core's clock and this page's are a little apart. */
export const TICK_MARGIN_MS = 1500;

/**
 * When the next refresh is due, as a time (null with no reading): the interval after the reading
 * on screen (`readAt`), and not before the core's minimum gap (`gapMs`, Config › Requests
 * "Duplicate requests", 60 s unless changed, 30–600 s) has passed since the reading AND since the
 * newest of the page's other readings (`lastAt`: the nodes, the shard listing, the index list,
 * which land after the health). A read asked inside the gap is handed the same reading back.
 */
export function tickDue(everyMs, readAt, gapMs = 0, lastAt = readAt) {
  if (!readAt && !lastAt) return null;
  const gap = Math.max(0, gapMs || 0);
  return Math.max(readAt ? readAt + Math.max(everyMs, gap) : 0, lastAt ? lastAt + gap : 0) + TICK_MARGIN_MS;
}

/**
 * When the next refresh goes, from now (`tickDue`). A tick that landed inside the gap was handed
 * the same reading back: with a 30 s interval under the default 60 s gap, every tick but one in
 * two read nothing new ("read 67–77 s ago"). So the page refreshes at the interval or at the gap,
 * whichever is longer. Never sooner than `everyMs`; at most 3 s past the longer of the two.
 */
export function tickDelay(everyMs, readAt, now = Date.now(), gapMs = 0, lastAt = readAt) {
  const due = tickDue(everyMs, readAt, gapMs, lastAt);
  if (due === null) return everyMs;
  const wait = Math.max(everyMs, gapMs || 0);
  return Math.min(wait + 3000, Math.max(everyMs, due - now));
}

/**
 * Where a tick already set moves to when a reading lands after it was set (the nodes after the
 * health; a newer health a background poll read): past that reading's gap (`lastAt` + `gapMs`, and
 * a little) — sooner, the tick would be handed that reading back. Never to "the interval after the
 * newest health": a poller that read the health more often than that pushed the tick on for ever
 * and the page's own reads were never renewed (0.3.108). Only ever later, and at most one interval
 * (the longer of `everyMs` and the gap) past `firstDue`, the time the tick was first set for.
 * Returns the new time, or null when the tick stays.
 */
export function tickMovedTo(firstDue, tickAt, everyMs, gapMs, lastAt) {
  if (!firstDue || !lastAt) return null;
  const gap = Math.max(0, gapMs || 0);
  const to = Math.min(lastAt + gap + TICK_MARGIN_MS, firstDue + Math.max(everyMs, gap));
  return to > tickAt + 500 ? to : null;
}
