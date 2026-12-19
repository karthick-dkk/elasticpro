/**
 * Snapshots › Repositories' "Backup disk" (design "Snapshot backup disk", approved 2026-12-02):
 * every repository of one cluster together — how big it is, how big it may get (backupCapacity),
 * what is free, what was added in the last 7 days and how long the free space lasts at that rate.
 *
 * Worked out here, once, from:
 *   - the size the core worked out at the end of the last Measure (`store`, REPO_SIZE_GET,
 *     core/repo-size.js; core/volume.js repoSizeOf reads it — the space used by the kept snapshots,
 *     the one definition the Clusters page, Reports and Play show too), and each snapshot's
 *     measured incremental bytes for the last 7 days;
 *   - the listing the page holds (`data`, core/state.js), for which snapshots are in those days;
 *   - `capacity`, core/volume.js parseSize(cluster.backupCapacity), or null when it is not set;
 *   - `lines`, the node disk levels (core/alert-tuning.js diskLines: Warning 80 / High 85 / Critical 90).
 *
 * Unknown is not zero: a size that is only "at least" is never the size; then the free space is
 * "at most" and "lasts" too, and there is no used % and no bar; with the capacity unknown there is
 * no free and no "lasts"; "lasts" is an estimate and blank when the last 7 days' rate is not known
 * or is 0.
 */

import { repoSizeOf, repoMeasuredText, parseSize, keptSnapshots, sameLocation } from './volume.js';
import { sizesFrom } from './repo-size.js';
import { repoListing } from './snapshot-restorable.js';
import { diskLevel, diskTone } from './alert-tuning.js';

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
 * `{bytes, perDay, snapshots, measured, why, note}`: `bytes` null when one of them is not
 * measured or a repository is not listed.
 *
 * Per repository: when its OLDEST kept snapshot started inside the days (a new repository, or
 * retention that keeps RATE_DAYS days or fewer), that snapshot's incremental is what came before
 * it — everything, for a first snapshot — not growth; it is left out of `bytes`, and the
 * repository's rate is what the snapshots after it added over the time from it to the newest of
 * them. `note` says so. `perDay` (summed over the repositories) is null when such a repository
 * has no snapshot after its oldest; `why` then says why. A repository registered twice at one
 * place counts once.
 */
export function addedLastDays(data, sizes, now = Date.now()) {
  const from = now - RATE_DAYS * DAY_MS;
  let bytes = 0, perDay = 0, snapshots = 0, measured = 0, unlisted = 0;
  const leftOut = [], noRate = [];
  const repos = (data && data.repos) || [];
  const twice = sameLocation(repos);
  for (const repo of repos) {
    if (twice.has(repo.name)) continue;
    const l = repoListing(data, repo);
    if (!l.rows) { unlisted++; continue; }
    const kept = keptSnapshots(l.rows);
    const oldest = kept.length ? kept[0] : null;
    const oldestAt = oldest ? Number(oldest.start) : NaN;
    // A cut listing's oldest row is not the repository's oldest snapshot.
    const young = !l.cut && isFinite(oldestAt) && oldestAt > from;
    let rb = 0, newest = -Infinity;
    for (const s of kept) {
      const start = Number(s.start);
      if (String(s.status || '').toUpperCase() !== 'SUCCESS' || !(start >= from && start <= now)) continue;
      if (young && s === oldest) continue;
      snapshots++;
      newest = Math.max(newest, start);
      const v = sizes && sizes.has(`${repo.name}/${s.id}`) ? Number(sizes.get(`${repo.name}/${s.id}`)) : NaN;
      if (isFinite(v)) { rb += v; measured++; }
    }
    bytes += rb;
    if (!young) { perDay += rb / RATE_DAYS; continue; }
    const spanDays = (newest - oldestAt) / DAY_MS;
    leftOut.push({ repo: repo.name, at: oldestAt, spanDays: spanDays > 0 ? spanDays : null });
    if (spanDays > 0) perDay += rb / spanDays; else noRate.push(repo.name);
  }
  const note = leftOut.map((x) => `${x.repo}: its oldest kept snapshot (${dayText(x.at, now)}) holds what came before it, so it is left out`
    + (x.spanDays ? `; its rate is over the ${daysText(x.spanDays)} after it` : '')).join(' · ');
  if (unlisted) return { bytes: null, perDay: null, snapshots, measured, note, why: `${unlisted} repositor${unlisted === 1 ? 'y' : 'ies'} not listed` };
  if (measured < snapshots) return { bytes: null, perDay: null, snapshots, measured, note, why: `${measured} of ${snapshots} snapshots of the last ${RATE_DAYS} days measured` };
  if (noRate.length) {
    return { bytes, perDay: null, snapshots, measured, note,
      why: `no daily rate yet: ${noRate.join(', ')} keep${noRate.length === 1 ? 's' : ''} no snapshot after its oldest (which holds what came before it)` };
  }
  return { bytes, perDay, snapshots, measured, note, why: '' };
}

function dayText(t, now) {
  const d = Math.floor(Math.max(0, now - t) / DAY_MS);
  return d === 0 ? 'today' : d === 1 ? '1 day ago' : `${d} days ago`;
}
function daysText(days) {
  if (days < 1) return `${Math.max(1, Math.round(days * 24))} h`;
  const r = Math.round(days * 10) / 10;
  return `${r} day${r === 1 ? '' : 's'}`;
}

/**
 * The words for `lastsDays`: "not known", "no free space" only when nothing is free, "less than a
 * day" when some is free but less than a day's rate (lastsDays floors it to 0), else "about N days".
 */
export function lastsText(lasts, free) {
  if (lasts === null || lasts === undefined) return 'not known';
  if (free !== null && free !== undefined && free <= 0) return 'no free space';
  if (lasts === 0) return 'less than a day';
  return `about ${lasts} day${lasts === 1 ? '' : 's'}`;
}

/**
 * The repositories the measured figure covers, against those registered now: `inFigure` (in both),
 * `notIn` (registered now, not in the last Measure — added since), `gone` (in the last Measure, no
 * longer registered). The figure is what the core kept at the end of the last Measure
 * (store.size.repos); nothing measured: every registered repository is `notIn`, none `gone`.
 */
export function coveredRepos(store, repos) {
  const names = ((repos || []).map((r) => (typeof r === 'string' ? r : r && r.name))).filter(Boolean);
  if (!repoSizeOf(store).measured) return { inFigure: [], notIn: names, gone: [] };
  const kept = Object.keys((store.size && store.size.repos) || {});
  return {
    inFigure: names.filter((n) => kept.includes(n)),
    notIn: names.filter((n) => !kept.includes(n)),
    gone: kept.filter((n) => !names.includes(n)),
  };
}

/** "Not in the figure: new-repo (registered after the last Measure) · old-repo measured, no longer registered", or ''. */
export function coveredText(cov) {
  if (!cov) return '';
  return [cov.notIn.length && cov.inFigure.length + cov.gone.length ? `Not in the figure: ${cov.notIn.join(', ')} (registered after the last Measure; Measure again to count ${cov.notIn.length === 1 ? 'it' : 'them'})` : '',
    cov.gone.length ? `In the figure but no longer registered: ${cov.gone.join(', ')}` : ''].filter(Boolean).join(' · ');
}

/**
 * The level of a backup used % (of backupCapacity), by the node disk's levels (`lines`, core/alert-tuning.js
 * diskLines): one definition for Snapshots › Backup disk and Reports › Capacity. Null when the % is not known.
 */
export function backupLevel(usedPct, lines = {}) {
  return usedPct === null || usedPct === undefined || !Number.isFinite(usedPct) ? null : diskLevel(usedPct, null, lines);
}

/** Whole days the free space lasts at `perDay`: null when either is not known or nothing is added; 0 when nothing is free. */
export function lastsDays(free, perDay) {
  if (free === null || free === undefined || !isFinite(free)) return null;
  if (free <= 0) return 0;
  if (perDay === null || perDay === undefined || !isFinite(perDay) || perDay <= 0) return null;
  return Math.floor(free / perDay);
}

/**
 * The card's figures. `store` is the core's REPO_SIZE_GET answer (null: not read). Returns `{m, size,
 * atLeast, capacity, free, usedPct, level, added, lasts, freeAtMost, lastsAtRate, state, objectOnly,
 * repos}` (the "at most" two while the size is only "at least") where `state` is the design's:
 * 'unread' (repositories not read), 'none' (no repository), 'notMeasured' (A), 'part' (B, "at
 * least"), 'noCapacity' (C), 'object' (D, object storage with no capacity) or 'full' (every figure).
 */
export function backupDisk({ data, store = null, capacity = null, lines = {}, now = Date.now() }) {
  const repos = (data && data.repos) || [];
  const m = repoSizeOf(store);
  const size = m.total;
  const free = size !== null && capacity !== null ? capacity - size : null;
  const usedPct = size !== null && capacity !== null && capacity > 0 ? (size / capacity) * 100 : null;
  const level = backupLevel(usedPct, lines);
  const added = addedLastDays(data, sizesFrom(store).inc, now);
  const lasts = lastsDays(free, added.perDay);
  // The size only "at least": the free space is then at most capacity − that (owner 2026-12-04),
  // and that free space fills in `lastsAtRate` days at the last days' upload rate, before
  // retention frees anything — not a most: retention frees space. Never a used % or a bar from a
  // lower bound.
  const freeAtMost = size === null && m.atLeast !== null && capacity !== null ? capacity - m.atLeast : null;
  const lastsAtRate = lastsDays(freeAtMost, added.perDay);
  const objectOnly = repos.length > 0 && repos.every(objectStorage);
  const read = !!(data && (data.reposRead === true || (data.reposRead === undefined && Array.isArray(data.repos))));
  const state = !read ? 'unread' : !repos.length ? 'none'
    : size === null ? (m.atLeast !== null ? 'part' : 'notMeasured')
    : capacity === null ? (objectOnly ? 'object' : 'noCapacity') : 'full';
  return { m, size, atLeast: m.atLeast, capacity, free, usedPct, level, added, lasts, freeAtMost, lastsAtRate, state, objectOnly, repos: repos.length };
}

/**
 * The bar's colour class (ui/css .disk-fill): the tone the node disk's level takes (core/alert-tuning.js
 * DISK_TONE through diskState): critical dark red, high red, warning yellow, below them green.
 */
export const levelClass = diskTone;

/** "measured 3 days ago by ann · measuring now": when the figure is from, by whom, and whether a Measure is going. */
export function whenText(store, now = Date.now()) {
  const parts = [repoMeasuredText(repoSizeOf(store), now)];
  if (store && store.running) parts.push('measuring now');
  else if (store && store.queued) parts.push('queued: measured when the cluster before it is done');
  return parts.join(' · ');
}
