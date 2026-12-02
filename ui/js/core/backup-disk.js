/**
 * Snapshots › Repositories' "Backup disk" (design "Snapshot backup disk", approved 2026-12-02):
 * every repository of one cluster together — how big it is, how big it may get (backupCapacity),
 * what is free, what was added in the last 7 days and how long the free space lasts at that rate.
 *
 * Every figure is worked out here, once, from:
 *   - the listing the page holds (`data`, core/state.js) and the measured snapshot sizes (`sizes`,
 *     `repo/snapshot` → incremental bytes; the server's, core/repo-size.js) — the size itself is
 *     core/volume.js repoBytesOf, the one definition the Clusters page and Reports use too;
 *   - `capacity`, core/volume.js parseSize(cluster.backupCapacity), or null when it is not set;
 *   - `lines`, the node disk levels (core/alert-tuning.js diskLines: High 80 / Critical 90).
 *
 * Unknown is not zero: a part sum is "at least" and never the size; with the size or the capacity
 * unknown there is no free, no used % and no "lasts"; "lasts" is an estimate and blank when the
 * last 7 days' rate is not known or is 0.
 */

import { repoBytesOf, parseSize } from './volume.js';
import { repoListing } from './snapshot-restorable.js';
import { diskLevel } from './alert-tuning.js';

const GIB = 1024 ** 3;
const DAY_MS = 86400000;
/** The days the rate is taken over. */
export const RATE_DAYS = 7;
/** Repository types with no disk of their own to fill (object storage). */
export const OBJECT_STORAGE = ['s3', 'gcs', 'azure'];

/** Whether a repository keeps its data in object storage (a bucket), not on a disk. */
export const objectStorage = (repo) => OBJECT_STORAGE.includes(String((repo && repo.type) || '').toLowerCase());

/** backupCapacity in bytes, or null when it is not set (or cannot be read). */
export function capacityBytes(cluster) {
  const p = parseSize(cluster && cluster.backupCapacity);
  return p ? p.gb * GIB : null;
}

/**
 * What the successful snapshots started in the last RATE_DAYS days added, and the rate per day.
 * `{bytes, perDay, snapshots, measured, why}`: `bytes` null when one of them is not measured or a
 * repository is not listed; `perDay` null as well when the repositories hold less than RATE_DAYS
 * days of snapshots (the first snapshot holds everything, and would read as one day's growth).
 */
export function addedLastDays(data, sizes, now = Date.now()) {
  const from = now - RATE_DAYS * DAY_MS;
  let bytes = 0, snapshots = 0, measured = 0, oldest = Infinity, unlisted = 0, cut = false;
  for (const repo of (data && data.repos) || []) {
    const l = repoListing(data, repo);
    if (!l.rows) { unlisted++; continue; }
    if (l.cut) cut = true;
    for (const s of l.rows) {
      const st = String(s.status || '').toUpperCase();
      if (st === 'IN_PROGRESS') continue;
      const start = Number(s.start);
      if (isFinite(start) && start > 0) oldest = Math.min(oldest, start);
      if (st !== 'SUCCESS' || !(start >= from && start <= now)) continue;
      snapshots++;
      const v = sizes && sizes.has(`${repo.name}/${s.id}`) ? Number(sizes.get(`${repo.name}/${s.id}`)) : NaN;
      if (isFinite(v)) { bytes += v; measured++; }
    }
  }
  if (unlisted) return { bytes: null, perDay: null, snapshots, measured, why: `${unlisted} repositor${unlisted === 1 ? 'y' : 'ies'} not listed` };
  if (measured < snapshots) return { bytes: null, perDay: null, snapshots, measured, why: `${measured} of ${snapshots} snapshots of the last ${RATE_DAYS} days measured` };
  const young = !cut && !(oldest <= from);
  return { bytes, perDay: young ? null : bytes / RATE_DAYS, snapshots, measured,
    why: young ? `less than ${RATE_DAYS} days of snapshots: no daily rate yet` : '' };
}

/** Whole days the free space lasts at `perDay`: null when either is not known or nothing is added; 0 when nothing is free. */
export function lastsDays(free, perDay) {
  if (free === null || free === undefined || !isFinite(free)) return null;
  if (free <= 0) return 0;
  if (perDay === null || perDay === undefined || !isFinite(perDay) || perDay <= 0) return null;
  return Math.floor(free / perDay);
}

/**
 * The card's figures. `sizes` Map `repo/snapshot` → incremental bytes; `failed` the keys asked
 * and not measured. Returns `{m, size, atLeast, capacity, free, usedPct, level, added, lasts,
 * state, objectOnly, repos}` where `state` is the design's: 'unread' (repositories not read),
 * 'none' (no repository), 'notMeasured' (A), 'part' (B), 'noCapacity' (C), 'object' (D, object
 * storage with no capacity) or 'full' (every figure).
 */
export function backupDisk({ data, sizes, failed = new Set(), capacity = null, lines = {}, now = Date.now() }) {
  const repos = (data && data.repos) || [];
  const m = repoBytesOf(data, sizes || new Map(), failed);
  const size = m.total;
  const free = size !== null && capacity !== null ? capacity - size : null;
  const usedPct = size !== null && capacity !== null && capacity > 0 ? (size / capacity) * 100 : null;
  const level = usedPct === null ? null : diskLevel(usedPct, null, lines);
  const added = addedLastDays(data, sizes, now);
  const lasts = lastsDays(free, added.perDay);
  const objectOnly = repos.length > 0 && repos.every(objectStorage);
  const read = !!(data && (data.reposRead === true || (data.reposRead === undefined && Array.isArray(data.repos))));
  const state = !read ? 'unread' : !repos.length ? 'none'
    : size === null ? (m.counted ? 'part' : 'notMeasured')
    : capacity === null ? (objectOnly ? 'object' : 'noCapacity') : 'full';
  return { m, size, atLeast: m.atLeast, capacity, free, usedPct, level, added, lasts, state, objectOnly, repos: repos.length };
}

/** The bar's colour class (the node disk's, ui/css .disk-fill): critical red, high (and warning) amber. */
export const levelClass = (level) => (level === 'critical' ? 'high' : level === 'high' || level === 'warning' ? 'low' : 'ok');

/** "measured 3 days ago · next in 2 days" — when the figure is from and when the background one is due. */
export function whenText(store, now = Date.now()) {
  const parts = [];
  const at = store && Number(store.measuredAt);
  if (at > 0) parts.push(`measured ${agoDays(at, now)}`);
  else parts.push('not measured yet');
  const next = store && Number(store.nextDueAt);
  if (store && store.running) parts.push('measuring now');
  else if (next > 0) parts.push(next <= now + 60000 ? 'next due now' : `next in ${inDays(next, now)}`);
  return parts.join(' · ');
}

function agoDays(t, now) {
  const ms = Math.max(0, now - t);
  if (ms < 3600000) return `${Math.max(1, Math.round(ms / 60000))} min ago`;
  if (ms < DAY_MS) return `${Math.round(ms / 3600000)} h ago`;
  const d = Math.floor(ms / DAY_MS);
  return `${d} day${d === 1 ? '' : 's'} ago`;
}

function inDays(t, now) {
  const ms = t - now;
  if (ms < 3600000) return `${Math.max(1, Math.round(ms / 60000))} min`;
  if (ms < DAY_MS) return `${Math.round(ms / 3600000)} h`;
  const d = Math.round(ms / DAY_MS);
  return `${d} day${d === 1 ? '' : 's'}`;
}
