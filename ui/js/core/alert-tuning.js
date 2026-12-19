/**
 * Alert tuning: what `alerts()` found, made fit to be read on a fleet of a hundred clusters.
 *
 * `alerts()` stays one description of what is true — every rule raises what it sees. This
 * stage decides what is shown and counted, and only ever by removing a row that repeats
 * another or by saying more about one; it never hides the only signal of a problem.
 * Measured on a live 32-cluster fleet: 88 open alerts, most of them the same faults seen
 * by two or three rules at once.
 *
 *  1. One disk problem, one row. A node at the flood stage was raised by the node-level
 *     balance rule (critical) and by the cluster-average disk rule; the average is folded
 *     into the node-level row, which is the more precise of the two.
 *  2. Unassigned shards once. The balance rule also fired on "N shards unassigned", which
 *     the health rule already says; dropped when that is all the balance rule had to say.
 *  3. A failing backup once. A repository that is failing or stale was raised again per
 *     SLM policy writing to it (last run failed / no recent success); and SLM switched off
 *     raised "no recent success" for every policy, which is its consequence, not news.
 *  4. Many field-volume spikes on one cluster are one row with the count.
 *  5. A value read long ago says so. A row built from data older than its dataset's
 *     staleness limit keeps its level — a disk at 95% three hours ago is not fine now —
 *     and its detail says how old the reading is.
 *
 * Plus `diskLevel`, the disk rule's hysteresis: raised at the threshold, cleared only two
 * points below it, so a disk sitting at 84.9–85.0% stops opening and closing an alert on
 * every refresh. And `openAlerts` / `alertCounts`, the one definition of "open" (neither
 * acknowledged nor silenced) and of how many are at each level — the Clusters page, the nav
 * badge and the top bar all said "open" while counting acknowledged ones.
 */

import { LEVELS, countLevels, worstLevel, levelRank } from './alert-levels.js';
import { heapOverHigh, HEAP_CLEAR_PERCENT, HEAP_RAISE_READINGS } from './alert-rules.js';

/** Points below a threshold before a raised disk alert clears. */
export const DISK_HYSTERESIS = 2;

/** The lowest disk line there is (Warning, else High, else Critical); NaN when none is set. */
export const firstDiskLine = (lines) => [lines.warning, lines.high, lines.critical].find(Number.isFinite) ?? NaN;

/**
 * The three disk lines, percent of a node's disk: Warning, High and Critical from (80 / 85 / 90
 * unless the settings say otherwise: core/config.js DEFAULTS, UI_DISK_*_PERCENT). The one
 * definition: the Alerts page, the mail, Play and every disk bar read it. Lines out of order (a
 * Warning kept at 92 from before there was a High line of 90) leave no room for High: it is not
 * used, rather than raised below Warning.
 */
export function diskLines(defaults = {}) {
  const line = (v) => (v === null || v === undefined || v === '' ? NaN : Number(v));
  const warning = line(defaults.diskWarnPercent), critical = line(defaults.diskCritPercent), high = line(defaults.diskHighPercent);
  return { warning, high: high < warning || high > critical ? NaN : high, critical };
}

/**
 * The disk level of a node at `pct` against `lines` (diskLines), given the level it was raised
 * at last time (`prev`, or null): a level is held until the disk falls `band` points below its
 * line. Null below them all, or when the disk is not known. Pure, so the flapping case is testable.
 */
export function diskLevel(pct, prev, lines, band = DISK_HYSTERESIS) {
  if (!Number.isFinite(pct)) return null;
  for (const level of LEVELS) {
    const line = lines[level];
    if (!Number.isFinite(line)) continue;
    if (pct >= line || (prev && levelRank(prev) >= levelRank(level) && pct >= line - band)) return level;
  }
  return null;
}

/**
 * The colour of each disk level (owner, 2026-12-19: "80 % above Yellow. 85 % Red. 90 % Dark Red"):
 * Warning yellow, High red, Critical dark red; below every line green. Disk only — the alert
 * levels' own colours (alert-levels.js LEVEL_TONE: High is orange there) stay as they are for
 * every other rule, and Play keeps its wall palette (owner, 2026-11-25).
 */
export const DISK_TONE = Object.freeze({ critical: 'darkred', high: 'red', warning: 'yellow' });

/** The tone of a disk level that is already known (diskLevel's word, or null for below every line). */
export const diskTone = (level) => (level ? DISK_TONE[level] || 'yellow' : 'green');

/**
 * THE one mapping of a disk percentage to its level and colour: `{pct, level, tone}`. `level` is
 * diskLevel's (null below every line), `tone` DISK_TONE's word, or 'green' below every line. A
 * percentage not known (null, '', NaN) is `{pct: null, level: null, tone: null}`: no number, no
 * colour — unknown is not zero. `prev` is the level held by the hysteresis, as diskLevel takes it.
 * Every disk bar, disk percentage, disk sort and the disk alert read their level through this.
 */
export function diskState(pct, lines, prev = null) {
  const p = pct === null || pct === undefined || pct === '' ? NaN : Number(pct);
  if (!Number.isFinite(p)) return { pct: null, level: null, tone: null };
  const level = diskLevel(p, prev, lines || {});
  return { pct: p, level, tone: diskTone(level) };
}

/** A whole-number disk percentage that never reads as a higher level than it is: 89.6 is "89", not "90". */
export const diskPctText = (p) => `${Math.floor(p)} %`;

/**
 * One node's heap rule after one more node reading: `{streak, raised}`, from what it was
 * (`prev`, or null). Raised once the heap has been over the High line (heapOverHigh) on
 * HEAP_RAISE_READINGS readings in a row; once raised, held until it falls below
 * HEAP_CLEAR_PERCENT. A reading with no heap figure changes nothing — unknown is not 0.
 * Pure, so the flapping case is testable (alert-levels.test.mjs).
 */
export function heapStep(prev, pct, { clear = HEAP_CLEAR_PERCENT, readings = HEAP_RAISE_READINGS } = {}) {
  const was = prev || { streak: 0, raised: false };
  if (!Number.isFinite(pct)) return was;
  if (was.raised) return pct < clear ? { streak: 0, raised: false } : { streak: was.streak + 1, raised: true };
  const streak = heapOverHigh(pct) ? was.streak + 1 : 0;
  return { streak, raised: streak >= readings };
}

const familyOf = (a) => String(a.key || '').split(':')[1] || '';
const clusterOf = (a) => (a.cluster && a.cluster.id) || String(a.key || '').split(':')[0];

/**
 * Every dataset each rule reads, the one that carries its finding first. A held alert
 * (alert-held.js) is dated by the OLDEST of them — a reading is as old as its oldest part:
 *   disk-balance   nodes, and the watermarks from policies (clusterSettings)
 *   disk-unaccounted  nodes, and the index list (`indices`, on demand — can be days old)
 *   master-changed nodes, and health (its level: critical while the cluster is not green)
 *   ilm            ilm_errors, and ILM's operation mode from policies (only while ILM runs)
 *   repo           snapshots, and the repository list from policies
 * The dangling-index note on disk-unaccounted only words its detail; it decides nothing.
 */
export const RULE_READS = {
  health: ['health'], disk: ['nodes'], 'disk-balance': ['nodes', 'policies'], 'disk-unaccounted': ['nodes', 'indices'],
  capacity: ['nodes'], 'no-master': ['nodes'], 'master-changed': ['nodes', 'health'],
  ilm: ['ilm_errors', 'policies'], 'slm-mode': ['policies'], 'slm-fail': ['policies'], 'slm-stale': ['policies'],
  repo: ['snapshots', 'policies'], heap: ['nodes'],
};

/** Which fleet dataset each rule's finding comes from, for the staleness note: the first it reads. */
export const RULE_DATASET = Object.fromEntries(Object.entries(RULE_READS).map(([k, v]) => [k, v[0]]));

/**
 * @param {Array} list  what alerts() raised
 * @param {object} ctx
 *   ageOf(clusterId, dataset) → { ageMs, staleAfterMs } | null   (fleet mode; null = unknown/direct)
 *   ago(ms) → "3 h"                                              (wording for the staleness note)
 */
export function tuneAlerts(list, ctx = {}) {
  const byCluster = new Map();
  for (const a of list) {
    const id = clusterOf(a);
    if (!byCluster.has(id)) byCluster.set(id, []);
    byCluster.get(id).push(a);
  }
  const out = [];
  for (const [, rows] of byCluster) {
    const fam = (f) => rows.filter((a) => familyOf(a) === f);
    const drop = new Set();
    // 1. the node-level flood/high-watermark row carries the cluster average
    const bal = fam('disk-balance')[0];
    const disk = fam('disk')[0];
    if (bal && disk && (bal.balanceCauses || []).some((c) => c === 'flood' || c === 'high')) {
      drop.add(disk);
      bal.level = worstLevel(bal.level, disk.level);
      if (Number.isFinite(disk.diskAverage)) bal.detail = `${bal.detail}  Cluster average ${disk.diskAverage.toFixed(1)}%.`;
    }
    // 2. unassigned shards: the health row says it
    if (bal && fam('health').length && (bal.balanceCauses || []).length && bal.balanceCauses.every((c) => c === 'unassigned')) drop.add(bal);
    // 3. a failing or stale repository, once; SLM stopped, once
    const repoBad = new Set(fam('repo').filter((a) => /:(failing|stale)$/.test(a.key)).map((a) => a.repo));
    const slmStopped = fam('slm-mode').length > 0;
    for (const a of [...fam('slm-fail'), ...fam('slm-stale')]) {
      if (a.repo && repoBad.has(a.repo)) drop.add(a);
      else if (slmStopped && familyOf(a) === 'slm-stale') drop.add(a);
    }
    // 4. field-volume spikes: one row per cluster
    const spikes = fam('volume');
    if (spikes.length > 1) {
      for (const s of spikes) drop.add(s);
      const c = spikes[0].cluster;
      out.push({ key: `${clusterOf(spikes[0])}:volume`, level: 'warning', cluster: c,
        title: `${c ? c.name : clusterOf(spikes[0])}: ${spikes.length} field-volume spikes`,
        detail: spikes.slice(0, 3).map((s) => s.title.replace(/^[^:]*:\s*/, '')).join('; ') + (spikes.length > 3 ? `; +${spikes.length - 3} more` : ''),
        grouped: spikes.length, members: spikes });
    }
    for (const a of rows) if (!drop.has(a)) out.push(a);
  }
  // 5. say how old a reading is when it is older than its dataset allows
  if (ctx.ageOf) {
    for (const a of out) {
      const ds = RULE_DATASET[familyOf(a)];
      const f = ds ? ctx.ageOf(clusterOf(a), ds) : null;
      if (f && Number.isFinite(f.ageMs) && f.staleAfterMs && f.ageMs > f.staleAfterMs) {
        a.stale = true;
        a.detail = `${a.detail || ''} (Read ${ctx.ago ? ctx.ago(f.ageMs) : `${Math.round(f.ageMs / 60000)} min`} ago — the cluster has not been read since.)`.trim();
      }
    }
  }
  return out;
}

/** Neither acknowledged nor silenced: what "open" means everywhere a count is shown. */
export function openAlerts(list, { isAcked = () => false, isSilenced = () => false } = {}) {
  return (list || []).filter((a) => !isAcked(a.key) && !isSilenced(a));
}

/** The one count of alerts by level: `{total, critical, high, warning}` (core/alert-levels.js). */
export function alertCounts(list) {
  return countLevels(list);
}
