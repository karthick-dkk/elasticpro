import { plural, gbDigits } from '../lib/fmt.js';
import { nodeRoles } from './cluster-detail.js';
import { restorableIndices, spanText, repoListing, reposRead } from './snapshot-restorable.js';
import { shardChain, slmComplete, shardFigures } from './repo-proof.js';
/**
 * Capacity arithmetic: how much a cluster ingests per day, and what that means for the
 * disk it has and the retention it promises.
 *
 * The daily figure is the mean of the N heaviest of the last W complete days, where W
 * and N come from config (volumeWindowDays / volumeTopDays, default 7 and 3). A plain
 * mean under-provisions whenever the window catches a quiet weekend or a collector
 * outage; taking the busiest few sizes against days that actually happen. Today is never
 * counted — its index is still being written to.
 *
 * Those two knobs cover the usual preferences without a separate mode setting:
 * topDays 1 sizes against the peak day, topDays = windowDays is a plain mean.
 */

const GB = 1024 ** 3;
export const bytesToGB = (b) => (Number(b) || 0) / GB;

/**
 * Today is still being written to, so its index is short and would drag a mean down.
 *
 * UTC, to match the dates in the index names themselves — deriving it from local parts
 * would exclude the wrong day for anyone not on UTC.
 */
const today = () => new Date().toISOString().slice(0, 10);

/**
 * "30d", "90 days", "3M", "6 months", "1y", or a bare number of days.
 * @returns {{days:number, label:string}|null}
 */
export function parseRetention(v) {
  if (v === null || v === undefined || v === '') return null;
  if (typeof v === 'number' && isFinite(v)) return { days: v, label: plural(v, 'day') };
  const s = String(v).trim();
  const m = /^(\d+(?:\.\d+)?)\s*([a-zA-Z]*)$/.exec(s);
  if (!m) return null;
  const n = Number(m[1]);
  if (!isFinite(n) || n < 0) return null;
  const unit = m[2].toLowerCase();
  // A capital M means months; lower-case m alone is ambiguous, and months is the only
  // sense that makes sense for a retention policy.
  const isMonth = m[2] === 'M' || unit.startsWith('mo') || unit === 'm' || unit === 'month' || unit === 'months';
  if (!unit || unit.startsWith('d')) return { days: n, label: plural(n, 'day') };
  if (isMonth) return { days: Math.round(n * 30), label: `${n} month${n === 1 ? '' : 's'}` };
  if (unit.startsWith('w')) return { days: Math.round(n * 7), label: `${n} week${n === 1 ? '' : 's'}` };
  if (unit.startsWith('y')) return { days: Math.round(n * 365), label: `${n} year${n === 1 ? '' : 's'}` };
  if (unit.startsWith('h')) return { days: Math.max(0, n / 24), label: plural(n, 'hour') };
  return null;
}

/**
 * A storage size: "2TB", "500 GB", "1.5TiB", or a bare number meaning GB.
 *
 * Sizes here are binary throughout — 1 TB is 1024 GB — because that is what
 * Elasticsearch reports and what every other figure on the report is measured in.
 * @returns {{gb:number, label:string}|null}
 */
export function parseSize(v) {
  if (v === null || v === undefined || v === '') return null;
  const n0 = typeof v === 'number' ? v : null;
  if (n0 !== null) return isFinite(n0) && n0 > 0 ? { gb: n0, label: sizeLabel(n0) } : null;
  const m = /^(\d+(?:\.\d+)?)\s*([a-zA-Z]*)$/.exec(String(v).trim());
  if (!m) return null;
  const n = Number(m[1]);
  if (!isFinite(n) || n <= 0) return null;
  // TiB and TB mean the same thing here, so the "i" is simply dropped.
  const unit = m[2].toLowerCase().replace('i', '');
  const mult = { '': 1, g: 1, gb: 1, t: 1024, tb: 1024, p: 1024 * 1024, pb: 1024 * 1024,
                 m: 1 / 1024, mb: 1 / 1024 }[unit];
  if (!mult) return null;
  const gbv = n * mult;
  return { gb: gbv, label: sizeLabel(gbv) };
}

function sizeLabel(gbv) {
  if (gbv >= 1024) { const t = gbv / 1024; return `${t % 1 ? t.toFixed(1) : t} TB`; }
  return `${gbv % 1 ? gbv.toFixed(1) : gbv} GB`;
}

/** Defaults mirrored from config DEFAULTS, so calling dailyVolume() bare still works. */
export const VOLUME_DEFAULTS = { windowDays: 7, topDays: 3, headroomPercent: 30 };

/**
 * Resolve the volume settings for a cluster, clamping them to values the arithmetic
 * can actually use.
 *
 * Exported because the report renders the basis it used, and the settings page
 * previews it — three callers that must agree on what "3 of 7" means. A window of 0
 * or a topDays above the window are the two ways a hand-edited YAML makes this
 * meaningless, so both are corrected here rather than at each call site.
 */
export function volumeSettings(cluster = {}) {
  const int = (v, dflt) => {
    const n = Math.floor(Number(v));
    return isFinite(n) ? n : dflt;
  };
  const windowDays = Math.max(1, int(cluster.volumeWindowDays, VOLUME_DEFAULTS.windowDays));
  // topDays above the window would silently mean "the whole window" — which is a
  // legitimate choice, but it should be the one that was asked for, so it is clamped
  // rather than left to behave that way by accident.
  const topDays = Math.min(windowDays, Math.max(1, int(cluster.volumeTopDays, VOLUME_DEFAULTS.topDays)));
  const headroomPercent = Math.max(0, int(cluster.volumeHeadroomPercent, VOLUME_DEFAULTS.headroomPercent));
  return { windowDays, topDays, headroomPercent };
}

/**
 * Daily ingest, from the date-suffixed indices.
 * @param indices  rows from state.indices (each with `day` and `size`)
 * @param cluster  config entry carrying volumeWindowDays / volumeTopDays
 */
export function dailyVolume(indices, cluster = {}) {
  const cfg = volumeSettings(cluster);
  const t = today();
  // Only the run of days that reaches today counts (liveRun): an island of old indices
  // before a long gap is not what the cluster keeps, and is reported apart as leftOut.
  const run = liveRun(indices, t);
  const keep = new Set(run.days);
  const byDay = new Map();
  for (const r of indices || []) {
    if (!r.day || r.day >= t || !keep.has(r.day)) continue;   // skip undated, today's partial index, left-out days
    const v = byDay.get(r.day) || { bytes: 0, missing: 0 };
    // A closed or red index reports no size: not counted, and said in the basis.
    if (typeof r.size === 'number') v.bytes += r.size; else v.missing++;
    byDay.set(r.day, v);
  }
  const days = [...byDay.entries()]
    .map(([day, v]) => ({ day, ...v }))
    .sort((a, b) => (a.day < b.day ? 1 : -1));      // newest first

  const mean = (xs) => (xs.length ? xs.reduce((s, x) => s + x, 0) / xs.length : 0);

  // The window: the most recent complete days that have an index.
  const window7 = days.slice(0, cfg.windowDays);
  // Within that window, the heaviest days are what the cluster must cope with.
  const top3 = [...window7].sort((a, b) => b.bytes - a.bytes).slice(0, cfg.topDays);

  const unsized = window7.reduce((n, d) => n + d.missing, 0);

  const perDay = mean(top3.map((d) => d.bytes));
  const avg7 = mean(window7.map((d) => d.bytes));   // kept for context, not for sizing

  return {
    days,
    daysCovered: days.length,
    oldestDay: days.length ? days[days.length - 1].day : null,
    newestDay: days.length ? days[0].day : null,
    leftOut: run.left,
    perDay,
    avg7,
    windowDays: window7.length,
    top3Days: top3.map((d) => d.day),
    sampleDays: window7.length,
    settings: cfg,
    basis: !days.length
      ? 'no dated indices'
      : `mean of the ${top3.length} heaviest of the last ${window7.length} day${window7.length === 1 ? '' : 's'}` +
        (top3.length ? ` (${top3.map((d) => d.day).join(', ')})` : '')
        + (unsized ? `; ${plural(unsized, 'index', 'indices')} of those days without a size not counted` : ''),
  };
}

const div = (a, b) => (b > 0 ? a / b : null);

/**
 * The headroom a report row was actually built with — see volumeSettings().
 *
 * Exported because the capacity page needs the same figure for its own labels, and the
 * alternative has already failed twice. First, three headings on that page said "+30%"
 * outright, so a cluster provisioning for 50% was shown a correct buffered figure under a
 * heading that contradicted it. The fix for that then grew a second copy of this accessor
 * in ui/js/pages/volume.js, which is exactly the drift this codebase has suffered three
 * times before: one definition per quantity, so the grid note, the CSV note and the page
 * heading cannot come to disagree about what "the headroom in force" means.
 *
 * Read back off the report rather than recomputed from the cluster config, because
 * volumeSettings() clamps what the YAML says — re-reading volumeHeadroomPercent here would
 * recompute the quantity and could legitimately differ from the number bufferedGB was
 * actually multiplied by. The VOLUME_DEFAULTS fallback is deliberate: the page's deleted
 * copy read r.vol.settings unguarded and threw a TypeError on anything short of a full
 * volumeReport() result, which takes the whole render down rather than labelling one cell
 * with the default it would have been sized against anyway.
 */
export const headroomPct = (r) => (r && r.vol && r.vol.settings ? r.vol.settings.headroomPercent : VOLUME_DEFAULTS.headroomPercent);

/**
 * Everything the volume report shows for one cluster.
 *
 * @param cluster  the config entry (carries liveRetention / snapshotRetention)
 * @param data     state.data entry (disk, repos, snapshots, slm)
 * @param indices  state.indices entry
 * @param repoBytes  measured repository size, when the operator has asked for it
 * @param opts     the Reports page's figures (docs/REPORTS.md): `perDayBytes`, the record's
 *                 event_logsize per day (core/volume-daily.js perDayEventBytes; null = not
 *                 measured), and `disk`, dataNodeDisk(data). Without them the report is the
 *                 index-list figure it always was (the Zabbix plan feed, Play, the alert rules).
 */
export function volumeReport(cluster, data = {}, indices = [], repoBytes = null, opts = {}) {
  let vol = dailyVolume(indices, cluster);
  const eventRate = Object.prototype.hasOwnProperty.call(opts || {}, 'perDayBytes');
  if (eventRate) {
    vol = { ...vol, perDay: opts.perDayBytes,
      basis: opts.perDayBytes === null || opts.perDayBytes === undefined ? 'event_logsize not measured'
        : 'event_logsize per day, mean of the last 7 finished days (the daily record)' };
  }
  // Unknown is not zero: an event rate the record could not give is NaN here, so every
  // figure built on it prints "–" rather than a plan for a cluster that ingests nothing.
  const perDayGB = eventRate && (opts.perDayBytes === null || opts.perDayBytes === undefined) ? NaN : bytesToGB(vol.perDay);
  // Planning headroom from config (volumeHeadroomPercent, default 30). Every "will it
  // fit" figure below is built on this one, so a cluster that provisions differently
  // changes one setting rather than being read against someone else's assumption.
  const headroomPercent = vol.settings.headroomPercent;
  const bufferedGB = perDayGB * (1 + headroomPercent / 100);

  // Data nodes only on Reports (dataNodeDisk); not measured is NaN, never 0 GB.
  const dn = opts && opts.disk ? opts.disk : null;
  const disk = dn ? (dn.measured ? dn : { total: NaN, used: NaN, avail: NaN, percent: NaN }) : (data.disk || {});
  const liveTotalGB = dn && !dn.measured ? NaN : bytesToGB(disk.total);
  const liveUsedGB = dn && !dn.measured ? NaN : bytesToGB(disk.used);
  const liveFreeGB = dn && !dn.measured ? NaN : bytesToGB(disk.avail);
  const livePct = isFinite(disk.percent) ? disk.percent : null;

  // What the cluster actually enforces, read from ILM and SLM.
  const ilm = data.appliedIlm || null;
  const slmApplied = data.appliedSlm || null;
  const ilmRetention = ilm ? parseRetention(ilm.deleteAfter) : null;
  const slmAppliedRetention = slmApplied ? parseRetention(slmApplied.expireAfter) : null;

  // The config states the intent; ILM/SLM state the reality. Prefer the stated policy
  // for sizing, fall back to what the cluster does, and report both so drift is visible.
  const live = parseRetention(cluster.liveRetention) || ilmRetention;
  const snap = parseRetention(cluster.snapshotRetention) || slmAppliedRetention || slmRetention(data);

  // What retention actually costs, at the planning rate.
  const requiredLiveGB = live ? bufferedGB * live.days : null;
  const required30GB = bufferedGB * 30;
  const required90GB = bufferedGB * 90;
  const required365GB = bufferedGB * 365;

  // Snapshot window actually present in the repositories.
  const snapWindow = snapshotWindow(data);

  const repoGB = repoBytes === null || repoBytes === undefined ? null : bytesToGB(repoBytes);
  // Not proven exact: the lower bound and why, for the notes only (never in a figure column).
  const repoAtLeastGB = repoGB === null && typeof opts.repoAtLeast === 'number' && isFinite(opts.repoAtLeast) ? bytesToGB(opts.repoAtLeast) : null;
  const repos = data.repos || [];

  // The repository's total size is a fact only the operator has; the used figure is
  // measured. Keeping them apart means "is there room" can be answered honestly, or
  // not answered at all, rather than answered against a guess.
  const backupCap = parseSize(cluster.backupCapacity);
  const backupCapacityGB = backupCap ? backupCap.gb : null;
  const backupFreeGB = backupCapacityGB === null || repoGB === null ? null : backupCapacityGB - repoGB;
  const requiredSnapshotGB = snap ? bufferedGB * snap.days : null;
  // Sized against the policy when there is one, else against a year.
  const backupNeedGB = requiredSnapshotGB === null ? required365GB : requiredSnapshotGB;

  return {
    cluster, vol,
    perDayGB, bufferedGB,
    liveTotalGB, liveUsedGB, liveFreeGB, livePct,

    // How long the free space lasts at the current rate — a projection of today's
    // behaviour, so it uses the unbuffered figure.
    liveSufficientDays: div(liveFreeGB, perDayGB),

    liveRetention: live,
    liveRetentionSource: parseRetention(cluster.liveRetention) ? 'config' : ilmRetention ? 'ILM' : null,

    // Applied policies — the metric names the operator asked for.
    appliedIlm: ilm,
    appliedIlmLabel: ilm
      ? `${ilm.name}${ilm.deleteAfter ? ` — delete after ${ilm.deleteAfter}` : ' — no delete phase'}`
      : 'none applied',
    appliedIlmRetention: ilmRetention,
    appliedSlm: slmApplied,
    appliedSlmLabel: slmApplied
      ? `${slmApplied.name}${slmApplied.expireAfter ? ` — expire after ${slmApplied.expireAfter}` : ' — no expiry'}` +
        (slmApplied.maxCount != null ? `, max ${slmApplied.maxCount}` : '')
      : 'none configured',
    appliedSlmRetention: slmAppliedRetention,

    // Does the cluster actually do what the config says it should?
    livePolicyMatchesIlm: parseRetention(cluster.liveRetention) && ilmRetention
      ? parseRetention(cluster.liveRetention).days === ilmRetention.days : null,
    snapshotPolicyMatchesSlm: parseRetention(cluster.snapshotRetention) && slmAppliedRetention
      ? parseRetention(cluster.snapshotRetention).days === slmAppliedRetention.days : null,

    requiredLiveGB,
    liveRetentionMet: live && liveTotalGB > 0 && isFinite(requiredLiveGB) ? liveTotalGB >= requiredLiveGB : null,
    required30GB, required90GB, required365GB,

    liveLogsFrom: vol.oldestDay,
    liveLogsTo: vol.newestDay,
    liveLogsDays: vol.daysCovered,
    liveLogsLeftOut: vol.leftOut,

    repoGB, repoAtLeastGB, repoWhy: repoAtLeastGB !== null ? String(opts.repoWhy || '') : '',
    repoSummary: repos.length
      ? repos.map((r) => `${r.name} (${r.type}${r.location ? ` @ ${r.location}` : ''})`).join('; ')
      : 'none registered',
    snapshotRetention: snap,
    backupCapacityGB, backupCapacityLabel: backupCap ? backupCap.label : null,
    backupFreeGB, requiredSnapshotGB, backupNeedGB,
    // Room for what the policy requires. Unknown — not "no" — until the capacity is stated.
    backupSpaceMet: backupCapacityGB === null || !isFinite(backupNeedGB) ? null : backupCapacityGB >= backupNeedGB,
    snapshotRetentionMet: snap && repoGB !== null && isFinite(bufferedGB) ? repoGB >= bufferedGB * snap.days : null,
    // How many days of data the repository currently holds, at the same daily rate.
    backupSufficientDays: repoGB === null ? null : div(repoGB, perDayGB),
    // When the snapshots ran.
    snapshotsFrom: snapWindow.from,
    snapshotsTo: snapWindow.to,
    snapshotsDays: snapWindow.days,
    snapshotCount: snapWindow.count,
    // Which days of logs they hold. Null when the repository listing did not name the
    // indices, which is not the same as holding nothing.
    snapshotDataFrom: snapWindow.dataFrom,
    snapshotDataTo: snapWindow.dataTo,
    snapshotDataDays: snapWindow.dataDays,
    snapshotDataHeld: snapWindow.dataHeld,
    snapshotDataLeftOut: snapWindow.dataLeftOut,
    snapshotsUnread: snapWindow.unread,
  };
}

/* ---------------------------- Reports: data nodes, storage plan ---------------------------- */

/** The roles that hold data (docs/REPORTS.md, "Disk means data nodes"). */
export const DATA_ROLES = ['data', 'data_content', 'data_hot', 'data_warm', 'data_cold', 'data_frozen'];

/** A node's roles: `roles` (a list, from _nodes) or `node.role` (the letters _cat/nodes answers). null = not reported. */
function rolesOfNode(n) {
  if (!n) return null;
  if (Array.isArray(n.roles)) return n.roles.map(String);
  const code = n['node.role'] !== undefined ? n['node.role'] : n.role;
  if (typeof code !== 'string' || !code.trim()) return null;
  return nodeRoles(code);
}

/**
 * Disk on data nodes only: the `_cat/allocation` rows (data.disk.nodes) joined by node name
 * to the node list's roles (data.nodes), kept when the roles include a data role. The one
 * definition for every disk total, used and free on Reports.
 *
 * `{measured, total, used, avail, percent, nodes, reason}`. Not measured — never a guess —
 * when there is no allocation answer, no node list, or a node whose roles are not reported:
 * counting it might put a master's disk in, leaving it out might drop a data node's.
 */
export function dataNodeDisk(data) {
  const d = data || {};
  const alloc = d.disk && Array.isArray(d.disk.nodes) ? d.disk.nodes : null;
  const none = (reason) => ({ measured: false, total: null, used: null, avail: null, percent: null, nodes: 0, reason });
  if (!alloc) return none('_cat/allocation has not answered yet');
  const list = Array.isArray(d.nodes) ? d.nodes : [];
  if (!list.length) return none('the node list (roles) has not answered yet');
  const byName = new Map(list.map((n) => [String(n.name), n]));
  let total = 0, used = 0, avail = 0, count = 0;
  const unknown = [];
  for (const r of alloc) {
    if (!r || !r.node || r.node === 'UNASSIGNED') continue;
    const roles = rolesOfNode(byName.get(String(r.node)));
    if (roles === null) { unknown.push(String(r.node)); continue; }
    if (!roles.some((x) => DATA_ROLES.includes(x))) continue;
    total += Number(r['disk.total']) || 0;
    used += Number(r['disk.used']) || 0;
    avail += Number(r['disk.avail']) || 0;
    count++;
  }
  if (unknown.length) return none(`roles not reported for ${plural(unknown.length, 'node')} (${unknown.slice(0, 3).join(', ')})`);
  if (!count || !(total > 0)) return none('no data node is listed');
  return { measured: true, total, used, avail, percent: (used / total) * 100, nodes: count, reason: null };
}

/** What "Disk lasts" is worked out from; said wherever the figure is shown. */
export const DISK_LASTS_BASIS = 'free data-node disk ÷ event_logsize per day (7-day average), replicas not counted';

/** How many days the data-node disk's free space lasts at `perDayBytes` (DISK_LASTS_BASIS). null when either is unknown. */
export function diskLastsDays(disk, perDayBytes) {
  if (!disk || !disk.measured || !(perDayBytes > 0)) return null;
  return Math.max(0, disk.avail) / perDayBytes;
}

/** Today's UTC date, as the index names count days. */
const utcToday = () => new Date().toISOString().slice(0, 10);

/**
 * Days of live indices the cluster holds now: from the first day of the current run of
 * dated live indices (liveRun) to today, both counted, or the ILM delete age when no index
 * name carries a date. `{days, from, source: 'indices'|'ILM', left}` or null; `left` is the
 * older days not counted (currentRun), null when there are none.
 */
export function liveHeldDays(indices, data = {}, today = utcToday()) {
  const run = liveRun(indices, today);
  if (run.from) return { days: spanDaysIso(run.from, today), from: run.from, source: 'indices', left: run.left };
  const ilm = data && data.appliedIlm ? parseRetention(data.appliedIlm.deleteAfter) : null;
  return ilm ? { days: ilm.days, from: null, source: 'ILM' } : null;
}

/**
 * One row of the Storage plan (docs/REPORTS.md, Capacity & retention), in bytes. Pure.
 *
 * @param o {
 *   perDay        event_logsize per day (perDayEventBytes), null = not measured
 *   headroomPercent  volumeHeadroomPercent (30 by default)
 *   livePolicy    parseRetention(cluster.liveRetention): what a person set, null = not set
 *   disk          dataNodeDisk(data)
 *   ulm           true when backups go to S3 through ULM (CI/DI, core/cluster-kind.js)
 *   backupPolicy  parseRetention(cluster.snapshotRetention), null = not set
 *   backupCapacity  parseSize(cluster.backupCapacity), null = not set
 *   repoBytes     measured repository size, null = not measured
 * }
 * Shortfalls: a number > 0 is the amount short, 0 is "none", null is unknown (`…Why` says why).
 */
export function storagePlanRow(o) {
  const GBB = 1024 ** 3;
  const perDay = typeof o.perDay === 'number' && isFinite(o.perDay) ? o.perDay : null;
  const pct = isFinite(Number(o.headroomPercent)) ? Math.max(0, Number(o.headroomPercent)) : VOLUME_DEFAULTS.headroomPercent;
  const buffered = perDay === null ? null : perDay * (1 + pct / 100);
  const disk = o.disk || { measured: false };

  const liveRequired = buffered !== null && o.livePolicy ? buffered * o.livePolicy.days : null;
  let liveShortfall = null, liveWhy = null;
  if (!o.livePolicy) liveWhy = 'not set';
  else if (buffered === null) liveWhy = 'not measured';
  else if (!disk.measured) liveWhy = 'disk not measured';
  else liveShortfall = Math.max(0, liveRequired - disk.total);

  const capacity = o.backupCapacity ? o.backupCapacity.gb * GBB : null;
  const repo = typeof o.repoBytes === 'number' && isFinite(o.repoBytes) ? o.repoBytes : null;
  let backupRequired = null, backupShortfall = null, backupWhy = null;
  if (o.ulm) backupWhy = 'ulm';
  else {
    backupRequired = buffered !== null && o.backupPolicy ? buffered * o.backupPolicy.days : null;
    if (!o.backupPolicy) backupWhy = 'not set';
    else if (buffered === null) backupWhy = 'not measured';
    else if (capacity === null) backupWhy = 'no capacity';
    else backupShortfall = Math.max(0, backupRequired - capacity);
  }
  return {
    perDay, buffered, headroomPercent: pct,
    livePolicy: o.livePolicy || null, liveRequired, liveShortfall, liveWhy,
    disk,
    ulm: !!o.ulm, backupPolicy: o.backupPolicy || null, backupCapacity: capacity, repoBytes: repo,
    backupRequired, backupShortfall, backupWhy,
  };
}

/** SLM's own `expire_after` is a retention policy too, when the config does not name one. */
function slmRetention(data) {
  for (const p of data.slm || []) {
    const exp = p.policy && p.policy.retention && p.policy.retention.expire_after;
    const parsed = parseRetention(exp);
    if (parsed) return { ...parsed, label: `${parsed.label} (from SLM)` };
  }
  return null;
}

function snapshotWindow(data) {
  let from = null, to = null, count = 0;
  const all = [];
  for (const list of Object.values(data.snapshots || {})) {
    for (const s of list || []) {
      if (!s.start) continue;
      count++;
      all.push(s);
      if (from === null || s.start < from) from = s.start;
      if (to === null || s.start > to) to = s.start;
    }
  }
  // Two different questions. `start` is when the snapshot ran; the data range is the days
  // of logs inside them, read from the dates in their index names (restorableRange).
  const r = restorableRange(all);
  const day = (ms) => (ms ? new Date(ms).toISOString().slice(0, 10) : null);
  return {
    from: day(from), to: day(to), count,
    days: spanDays(from, to),
    dataFrom: r.from, dataTo: r.to, dataDays: r.days, dataHeld: r.held, dataLeftOut: r.left,
    unread: r.unread,
  };
}

/**
 * How far back the snapshots can restore: the days of logs inside them, read from the dates
 * in the index names each one can give back (snapshot-restorable.js restorableIndices: a
 * failed, partial or running snapshot's lost indices are not counted). A snapshot taken this
 * morning can hold ninety days of data, so this, not when they ran, says how far back the
 * backup reaches. One definition for the Capacity sheet and the Snapshots page.
 *
 * Over every day some snapshot holds, only the run that reaches the newest counts
 * (currentRun); older days before a long gap are `left`. `{from, to, days, held, missing,
 * left, unread, unknown}`: `days` the span, both ends counted; `held` how many of those days
 * some snapshot holds, null when a row does not carry its days (the range is then the plain
 * oldest-to-newest of the rows and nothing can be left out); `unread` how many snapshots'
 * indices are not known.
 */
export function restorableRange(snaps) {
  let from = null, to = null, unread = 0, whole = true;
  const seen = [];
  for (const s of snaps || []) {
    if (restorableIndices(s) === null) { unread++; continue; }
    if (!s.coverFrom) continue;
    if (from === null || s.coverFrom < from) from = s.coverFrom;
    if (to === null || s.coverTo > to) to = s.coverTo;
    if (Array.isArray(s.days)) seen.push(...s.days); else whole = false;
  }
  let left = null, held = null;
  if (from && whole) {
    const run = currentRun(seen);
    ({ from, to, left } = run);
    held = run.days.length;
  }
  const days = spanDaysIso(from, to);
  return { from, to, days, held, missing: held === null ? null : days - held, left, unread, unknown: unread > 0 };
}

/* --------------------------------- presentation -------------------------------- */

/**
 * How many days a range covers, counting both ends.
 *
 * Snapshots taken on the 10th and the 11th cover two days, not one. Exported because
 * the Snapshots page asks the same question about the same snapshots, and a second
 * implementation of it drifted: the report said 2 days while that page said 1.
 */
export function spanDays(fromMs, toMs) {
  if (!fromMs || !toMs) return 0;
  return Math.max(1, Math.round((toMs - fromMs) / 86400000) + 1);
}

/**
 * The same count for two calendar days written `YYYY-MM-DD` — the days of data an index
 * name says a snapshot holds. One definition for the snapshot row, the Snapshots page, the
 * evidence view and this report, which each had their own copy of the arithmetic.
 */
export function spanDaysIso(fromDay, toDay) {
  if (!fromDay || !toDay) return 0;
  return spanDays(Date.parse(`${fromDay}T00:00:00Z`), Date.parse(`${toDay}T00:00:00Z`));
}

/**
 * Days with no index that end a run (owner, 2026-11-26). Retention is counted from when
 * the logs are really there: five stray indices from 2025-05-03 followed by nothing until
 * 2026-10-01 do not make the cluster or a backup hold logs "from 2025-05-03". A gap of
 * more than this many days separates the run that counts from older days, which are
 * reported apart (leftOutText) and never hidden. A missed day or a weekend stays one run.
 * crates/elasticpro-core/src/history_store.rs STALE_GAP_DAYS is the same number.
 */
export const STALE_GAP_DAYS = 7;

/**
 * The run of days that reaches the newest one: walk back from the newest day up to today and stop at
 * the first gap of more than `gap` days with no index. The one definition behind Live
 * retention, the oldest index day, each snapshot's "covers" and the backup range.
 *
 * `{from, to, days, left}`: `days` the kept days, ascending; `left` the older days not
 * counted, `{days, from, to, list, gapDays}` (gapDays = days with no index between the
 * newest left-out day and `from`), or null when nothing is left out.
 */
export function currentRun(days, gap = STALE_GAP_DAYS, today = utcToday()) {
  const list = [...new Set(days || [])].filter((d) => typeof d === 'string' && d).sort();
  if (!list.length) return { from: null, to: null, days: [], left: null };
  // The walk starts at the newest day up to today: an index dated ahead (a device with a
  // wrong clock) must not become the "current run" and push the real days out. Days after
  // today stay in the run, stretching it forward as they always have; when every day is
  // ahead, the newest is the anchor.
  let i = list.length - 1;
  while (i > 0 && list[i] > today) i--;
  if (list[i] > today) i = list.length - 1;
  while (i > 0 && spanDaysIso(list[i - 1], list[i]) - 2 <= gap) i--;
  const kept = list.slice(i);
  const left = i ? { days: i, from: list[0], to: list[i - 1], list: list.slice(0, i), gapDays: spanDaysIso(list[i - 1], list[i]) - 2 } : null;
  return { from: kept[0], to: kept[kept.length - 1], days: kept, left };
}

/**
 * currentRun over the dated live indices up to `today` (later days are not counted), with
 * how many indices sit on the left-out days. Shared by Live retention and the daily volume,
 * so the column and the sheet's "Oldest index day" cannot start on different days.
 */
export function liveRun(indices, today = utcToday()) {
  const dated = (indices || []).filter((r) => r && r.day && r.day <= today);
  const run = currentRun(dated.map((r) => r.day));
  if (run.left) {
    const old = new Set(run.left.list);
    run.left.indices = dated.filter((r) => old.has(r.day)).length;
  }
  return run;
}

/** The short visible marker beside a range that has days left out: "+1 older day left out". '' when none. */
export function leftOutShort(left) {
  return left ? `+${plural(left.days, 'older day')} left out` : '';
}

/** "5 indices on 1 older day (2025-05-03) left out: 515 days with no index before 2026-10-01". '' when none. */
export function leftOutText(left, from) {
  if (!left) return '';
  const days = plural(left.days, 'older day');
  const what = Number.isFinite(left.indices) ? `${plural(left.indices, 'index', 'indices')} on ${days}` : days;
  const when = left.days === 1 ? left.from : `${left.from} → ${left.to}`;
  return `${what} (${when}) left out: ${plural(left.gapDays, 'day')} with no index before ${from || 'the current run'}`;
}

export const gb = (v) => (gbDigits(v) === null ? '–' : `${gbDigits(v)} GB`);
export const days = (v) => (v === null || v === undefined || !isFinite(v) ? '–' : `${Math.floor(v)} days`);
export const yesNo = (v) => (v === null || v === undefined ? 'unknown' : v ? 'YES' : 'NO');

/** The report as ordered label/value pairs — the shape the table and the CSV share. */
/**
 * The same report as label / value / explanation, for the per-cluster card.
 *
 * Derived from SHEET_COLUMNS rather than written out again: the card and the export used
 * to be two lists that had drifted apart, so the screen and the file named the same
 * numbers differently.
 */
export function reportRows(r) {
  return SHEET_COLUMNS.map((c) => [
    c.unit ? `${c.label} (${c.unit})` : c.label,
    sheetCell(c, r),
    c.note ? c.note(r) : null,
  ]);
}

/**
 * The spreadsheet layout: one column per parameter, grouped by what it is about.
 *
 * `get` returns a plain value; `kind` tells the view how to align and colour it, and
 * the CSV uses the same definitions so the screen and the file cannot diverge.
 */
/**
 * The report, defined once.
 *
 * The grid, the CSV and the per-cluster card are all rendered from this list, so a column
 * cannot be renamed in one and not the others. `note` is the explanation shown beside the
 * value on the card and as hover text in the grid; it never travels in the CSV, where a
 * sentence per cell would drown the numbers.
 */
export const SHEET_COLUMNS = [
  { group: 'Cluster', label: 'Cluster name', kind: 'text', get: (r) => r.cluster.name,
    help: 'The cluster this row is about. One cluster is one Elasticsearch URL.' },
  { group: 'Cluster', label: 'Elasticsearch URL', kind: 'text', get: (r) => r.cluster.url,
    help: 'Where the app connects. For a cluster behind a jump host this is the address as the jump host resolves it.' },
  { group: 'Cluster', label: 'Tags', kind: 'text', get: (r) => (r.cluster.tags || []).join(', '),
    help: 'Labels from the config file, for grouping and filtering. Nothing is calculated from them.' },

  { group: 'How much comes in', label: 'Log volume per day', unit: 'GB', kind: 'num',
    get: (r) => gbDigits(r.perDayGB), note: (r) => r.vol.basis,
    help: 'How much comes in a day; what it was measured on is said beside it. On Reports: event_logsize, the mean of '
        + 'the last 7 finished days of the daily record. Sent to Zabbix: index sizes, the average of the heaviest days in '
        + 'the window, both set in the config (volumeTopDays of volumeWindowDays, 3 of 7 by default). Today is left out '
        + 'because it is still being written to.' },
  { group: 'How much comes in', label: 'Log volume measured as', kind: 'text', get: (r) => r.vol.basis || null,
    help: 'What the daily figure is: event_logsize of the daily record, or index sizes.' },
  { group: 'How much comes in', label: 'Per day + buffer', unit: 'GB', kind: 'num',
    get: (r) => gbDigits(r.bufferedGB),
    note: (r) => `the daily figure plus ${headroomPct(r)}% headroom — what sizing is done against`,
    help: 'The daily figure plus the configured headroom (volumeHeadroomPercent, 30% by default). Every "needed" '
        + 'and "required" number on this row is this figure multiplied by a number of days.' },

  { group: 'Disk on the cluster', label: 'Disk total', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.liveTotalGB),
    help: 'Total disk across the data nodes, as Elasticsearch reports it.' },
  { group: 'Disk on the cluster', label: 'Disk used', unit: '%', kind: 'num', get: (r) => (r.livePct === null ? null : round1(r.livePct)),
    help: 'How full that disk is now. The warning and critical thresholds come from the config.' },
  { group: 'Disk on the cluster', label: 'Disk free', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.liveFreeGB),
    help: 'Disk not yet used. Not all of it is usable: Elasticsearch stops allocating shards at the high '
        + 'watermark, 90% full by default, so the cluster is in trouble before this reaches zero.' },
  { group: 'Disk on the cluster', label: 'Current live storage store upto', unit: 'days', kind: 'num',
    get: (r) => floorOrNull(r.liveSufficientDays), note: (r) => `disk free ÷ log volume per day (${r.vol.basis || 'basis not known'}); replicas not counted`,
    help: 'Disk free ÷ log volume per day. How long until the cluster fills at that rate, assuming nothing is deleted. '
        + 'Uses the unbuffered daily figure, because it is a projection of what is happening rather than a plan. '
        + 'Replicas are not added: an index with one replica takes twice its size.' },

  { group: 'Indices kept on the cluster', label: 'Retention policy', kind: 'text',
    get: (r) => (r.liveRetention ? r.liveRetention.label : 'not set'),
    note: (r) => (r.liveRetentionSource ? `stated by ${r.liveRetentionSource}` : 'set liveRetention on the cluster'),
    help: 'How long indices are meant to stay on the cluster. Taken from liveRetention in the config, or from the '
        + 'ILM delete phase when the config does not say.' },
  { group: 'Indices kept on the cluster', label: 'ILM policy in force', kind: 'text', get: (r) => r.appliedIlmLabel,
    note: (r) => (r.appliedIlm && r.appliedIlm.indices ? `on ${r.appliedIlm.indices} matching index/indices` : null),
    help: 'The ILM policy Elasticsearch is actually applying, and when it deletes.' },
  { group: 'Indices kept on the cluster', label: 'Policy matches ILM?', kind: 'bool', get: (r) => r.livePolicyMatchesIlm,
    note: (r) => (r.livePolicyMatchesIlm === false
      ? `config says ${r.liveRetention ? r.liveRetention.label : '?'}, ILM deletes after ${r.appliedIlm.deleteAfter}` : null),
    help: 'NO means the config and ILM disagree about how long to keep indices — one of the two is wrong, and the '
        + 'cluster is doing whatever ILM says.' },
  { group: 'Indices kept on the cluster', label: 'Disk needed for the policy', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.requiredLiveGB),
    note: (r) => (r.liveRetention ? `(per day + ${headroomPct(r)}%) × ${r.liveRetention.days} days` : 'no retention policy set'),
    help: 'Log volume per day, plus the configured headroom, × the retention policy in days.' },
  { group: 'Indices kept on the cluster', label: 'Enough disk for the policy?', kind: 'bool', get: (r) => r.liveRetentionMet,
    note: (r) => (r.requiredLiveGB ? `needs ${gb(r.requiredLiveGB)}` : 'set liveRetention on the cluster'),
    help: 'Whether disk total covers what the retention policy needs. NO means the policy cannot be kept without more disk.' },
  { group: 'Indices kept on the cluster', label: 'Disk needed for 30 days', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.required30GB),
    note: (r) => `(per day + ${headroomPct(r)}%) × 30 days`, help: 'Log volume per day, plus the configured headroom, × 30.' },
  { group: 'Indices kept on the cluster', label: 'Disk needed for 90 days', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.required90GB),
    note: (r) => `(per day + ${headroomPct(r)}%) × 90 days`, help: 'Log volume per day, plus the configured headroom, × 90.' },
  { group: 'Indices kept on the cluster', label: 'Days of indices held now', unit: 'days', kind: 'num',
    get: (r) => r.vol.daysCovered || null,
    note: (r) => (r.liveLogsFrom ? `${r.liveLogsFrom} → ${r.liveLogsTo}`
      : r.liveLogsLeftOut ? 'the current run is only today, not a whole day yet' : 'no dated indices'),
    help: 'How many days of dated indices are on the cluster right now — what it actually holds, which is not always '
        + `what the policy says it should. Counted over the current run only (older days before a gap of more than ${STALE_GAP_DAYS} days are left out).` },
  { group: 'Indices kept on the cluster', label: 'Oldest index day', kind: 'text', get: (r) => r.liveLogsFrom,
    note: (r) => leftOutShort(r.liveLogsLeftOut),
    help: 'The first day of the current run of dated indices: going back from the newest day, the run ends at a gap of '
        + `more than ${STALE_GAP_DAYS} days with no index. Older days are not counted; the storage plan sheet names them (Older index days left out).` },
  { group: 'Indices kept on the cluster', label: 'Older index days left out', unit: 'days', kind: 'num',
    get: (r) => (r.liveLogsLeftOut ? r.liveLogsLeftOut.days : r.liveLogsFrom ? 0 : null),
    note: (r) => (r.liveLogsLeftOut ? leftOutText(r.liveLogsLeftOut, r.liveLogsFrom) : r.liveLogsFrom ? 'none' : 'no dated indices'),
    help: `Days of indices older than a gap of more than ${STALE_GAP_DAYS} days with no index: stray old indices, not `
        + 'what the cluster keeps. They are still on the cluster; they are not counted in the days held.' },
  { group: 'Indices kept on the cluster', label: 'Newest index day', kind: 'text', get: (r) => r.liveLogsTo,
    help: 'The latest day found in the index names on the cluster.' },

  // Space: what there is, what is in it, what is needed. In that order, because that is
  // the order the question is asked in.
  { group: 'Backups (snapshots)', label: 'Backup space available', unit: 'GB', kind: 'num',
    get: (r) => gbDigits(r.backupCapacityGB),
    note: (r) => (r.backupCapacityGB === null ? 'set backupCapacity on the cluster, e.g. "2TB"' : r.backupCapacityLabel),
    help: 'The total size of the snapshot repository. Elasticsearch has no API for this — a repository is a mount '
        + 'point or a bucket, and only you know how big it is — so it comes from backupCapacity in the cluster '
        + 'config, written as "2TB", "500 GB" or a bare number of GB.' },
  { group: 'Backups (snapshots)', label: 'Backup space used', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.repoGB),
    // Exact only when proven (repoBytesOf); a lower bound is said in the note, never as the figure.
    note: (r) => (r.repoGB !== null ? 'exact: every check of the repository size passed'
      : r.repoAtLeastGB !== null ? `at least ${gb(r.repoAtLeastGB)}${r.repoWhy ? ` — ${r.repoWhy}` : ''}` : 'press Measure on the cluster card'),
    help: 'What the repository holds now. Elasticsearch will not total this cheaply, so it is read on demand with '
        + 'the Measure button — one call per snapshot. Snapshots are incremental, so this is far less than the '
        + 'sum of the indices in them.' },
  { group: 'Backups (snapshots)', label: 'Backup space free', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.backupFreeGB),
    note: (r) => (r.backupFreeGB !== null ? 'available − used'
      : r.backupCapacityGB !== null && r.repoAtLeastGB !== null ? `at most ${gb(Math.max(0, r.backupCapacityGB - r.repoAtLeastGB))}: the size is only "at least"`
      : 'needs backupCapacity in the config and a measured size'),
    help: 'Backup space available − backup space used. Needs both the configured capacity and a measured size.' },
  { group: 'Backups (snapshots)', label: 'Backup space required for the policy', unit: 'GB', kind: 'num',
    get: (r) => gbDigits(r.requiredSnapshotGB),
    note: (r) => (r.snapshotRetention ? `(per day + ${headroomPct(r)}%) × ${r.snapshotRetention.days} days` : 'no backup retention policy set'),
    help: 'Log volume per day, plus the configured headroom, × the backup retention policy in days. An upper bound: snapshots are '
        + 'incremental, so the repository normally needs less.' },
  { group: 'Backups (snapshots)', label: 'Backup space required for 365 days', unit: 'GB', kind: 'num', get: (r) => gbDigits(r.required365GB),
    note: (r) => `(per day + ${headroomPct(r)}%) × 365 days`,
    help: 'Log volume per day, plus the configured headroom, × 365 — a year of backups. An upper bound, for the same reason.' },
  { group: 'Backups (snapshots)', label: 'Enough backup space?', kind: 'bool', get: (r) => r.backupSpaceMet,
    note: (r) => (r.backupCapacityGB === null ? 'set backupCapacity on the cluster'
                                              : `needs ${gb(r.backupNeedGB)} of ${gb(r.backupCapacityGB)}`),
    help: 'Whether the space available covers what is required — the policy figure when a policy is set, otherwise '
        + 'the 365-day figure. Unknown, rather than NO, until backupCapacity is in the config.' },

  { group: 'Backups (snapshots)', label: 'Where backups go', kind: 'text', get: (r) => r.repoSummary,
    help: 'The repository type and location — shared filesystem, S3, and so on.' },
  { group: 'Backups (snapshots)', label: 'Backup retention policy', kind: 'text',
    get: (r) => (r.snapshotRetention ? r.snapshotRetention.label : 'not set'),
    help: 'How long snapshots are meant to be kept. From snapshotRetention in the config, or from SLM\'s expire_after.' },
  { group: 'Backups (snapshots)', label: 'SLM policy in force', kind: 'text', get: (r) => r.appliedSlmLabel,
    note: (r) => (r.appliedSlm && r.appliedSlm.schedule ? `schedule ${r.appliedSlm.schedule}` : null),
    help: 'The SLM policy Elasticsearch is actually running: when it takes snapshots and when it expires them.' },
  { group: 'Backups (snapshots)', label: 'Policy matches SLM?', kind: 'bool', get: (r) => r.snapshotPolicyMatchesSlm,
    note: (r) => (r.snapshotPolicyMatchesSlm === false
      ? `config says ${r.snapshotRetention ? r.snapshotRetention.label : '?'}, SLM expires after ${r.appliedSlm.expireAfter}` : null),
    help: 'NO means the config and SLM disagree about how long to keep snapshots.' },
  { group: 'Backups (snapshots)', label: 'Days the backup size buys', unit: 'days', kind: 'num',
    get: (r) => floorOrNull(r.backupSufficientDays),
    note: (r) => (r.repoGB === null ? 'measure the repository first'
                                    : 'repository size ÷ daily volume — an estimate, not a reading'),
    help: 'Backup space used ÷ log volume per day. A rough sense of how much data the repository holds. It is '
        + 'an estimate from sizes; the two columns that follow are read from the actual dates.' },

  // What is actually inside the snapshots, which is the question "how far back can I
  // restore from" really asks. Read from the dates in the index names, not from when
  // the snapshot ran.
  { group: 'Backups (snapshots)', label: 'Oldest index day backed up', kind: 'text', get: (r) => r.snapshotDataFrom,
    note: (r) => (r.snapshotDataFrom ? ['first day of the current run of days that can be restored', leftOutShort(r.snapshotDataLeftOut)].filter(Boolean).join(' · ')
                                     : 'no snapshot with dated indices that can be restored was read'),
    help: 'The first day of data that can be restored, read from the dates in the index names the snapshots contain: '
        + `going back from the newest day, the run ends at a gap of more than ${STALE_GAP_DAYS} days that no snapshot holds. `
        + 'Failed and running snapshots, and indices with a failed shard, are not counted. This is not the date the snapshot ran.' },
  { group: 'Backups (snapshots)', label: 'Older backed-up days left out', unit: 'days', kind: 'num',
    get: (r) => (r.snapshotDataFrom && r.snapshotDataHeld !== null ? (r.snapshotDataLeftOut ? r.snapshotDataLeftOut.days : 0) : null),
    note: (r) => (r.snapshotDataLeftOut ? leftOutText(r.snapshotDataLeftOut, r.snapshotDataFrom)
      : !r.snapshotDataFrom ? 'unknown' : r.snapshotDataHeld === null ? 'not known' : 'none'),
    help: `Days that some snapshot holds, older than a gap of more than ${STALE_GAP_DAYS} days that no snapshot holds. `
        + 'They can still be restored; they are not counted in the backup range.' },
  { group: 'Backups (snapshots)', label: 'Newest index day backed up', kind: 'text', get: (r) => r.snapshotDataTo,
    help: 'The latest day of data that can be restored from any snapshot.' },
  { group: 'Backups (snapshots)', label: 'Days of indices backed up', unit: 'days', kind: 'num',
    get: (r) => r.snapshotDataDays || null,
    note: (r) => (r.snapshotDataFrom
      ? `${spanText(r.snapshotDataFrom, r.snapshotDataTo, r.snapshotDataDays, r.snapshotDataHeld === null ? 0 : r.snapshotDataDays - r.snapshotDataHeld)}`
        + `${r.snapshotDataHeld === null ? ' (gaps not known)' : ''}${r.snapshotsUnread ? ` · ${plural(r.snapshotsUnread, 'snapshot')} not read in full` : ''}`
      : 'unknown — the indices in these snapshots are not named, not dated or cannot be restored'),
    help: 'The span between those two days, both counted — days inside it with no backup are not taken off (the note '
        + 'says how many there are, and the next column counts the days held). Blank, not zero, when the repository listing does not name the indices.' },

  { group: 'Backups (snapshots)', label: 'Index days backed up', unit: 'days', kind: 'num',
    get: (r) => r.snapshotDataHeld,
    note: (r) => (r.snapshotDataHeld === null ? 'not known' : `${r.snapshotDataHeld} of the ${r.snapshotDataDays} days in the span`
      + (r.snapshotsUnread ? `; ${plural(r.snapshotsUnread, 'snapshot')} not read in full` : '')),
    help: 'How many calendar days some snapshot can give back. Fewer than the span before it means there are gaps. '
        + 'Blank when not known.' },

  // When the snapshots ran. A different thing entirely: a snapshot taken today can hold
  // a year of indices, so these two spans do not have to resemble each other.
  { group: 'Backups (snapshots)', label: 'Days of snapshots kept', unit: 'days', kind: 'num', get: (r) => r.snapshotsDays || null,
    note: (r) => (r.snapshotsFrom ? `${r.snapshotsFrom} → ${r.snapshotsTo} · ${r.snapshotCount} snapshots` : 'no snapshots'),
    help: 'How long the snapshots themselves span, from the first run to the last.' },
  { group: 'Backups (snapshots)', label: 'Oldest snapshot taken', kind: 'text', get: (r) => r.snapshotsFrom,
    note: () => 'when it ran — not what is in it',
    help: 'When the earliest snapshot still in the repository was taken. Not the age of the data inside it.' },
  { group: 'Backups (snapshots)', label: 'Newest snapshot taken', kind: 'text', get: (r) => r.snapshotsTo,
    help: 'When the most recent snapshot was taken. If this is not today, snapshots may have stopped running.' },
];

/**
 * The client storage plan — the same report as a customer-facing sizing sheet.
 *
 * Thirteen of the thirty-six columns above, under the words a storage plan is actually
 * discussed in: "live storage" rather than "disk", "client" rather than "cluster". Each
 * entry points at a SHEET_COLUMNS definition and overrides nothing but the heading, so a
 * figure here and the same figure on the full sheet are the one calculation — rename a
 * column and this view follows it rather than quietly disagreeing.
 *
 * A `from` that no longer resolves throws at load. A sizing sheet that silently ships
 * with a column missing is worse than one that refuses to render, and the render check
 * catches it before it leaves the branch.
 */
const CLIENT_VIEW = [
  // `key` is the column's name in Zabbix (elasticpro.plan[<cluster>,<key>]). It is what item
  // history is stored under, so it never changes when a heading is reworded — change the
  // label freely, never the key.
  { from: 'Cluster name',                       group: 'Client',         label: 'ClientName',                             key: 'name' },
  { from: 'Elasticsearch URL',                  group: 'Client',         label: 'ES Host',                                key: 'es.host' },
  { from: 'Log volume per day',                 group: 'Volume',         label: 'Current Per Day Volume',                 key: 'volume.day' },
  { from: 'Per day + buffer',                   group: 'Volume',         label: 'Daily Volume + buffer',                  key: 'volume.day.buffered' },
  { from: 'Disk total',                         group: 'Live storage',   label: 'Current Live Storage',                   key: 'live.total' },
  { from: 'Disk used',                          group: 'Live storage',   label: 'Live Used',                              key: 'live.used.pct' },
  { from: 'Current live storage store upto',    group: 'Live storage',   label: 'Current Live Storage Store Upto',        key: 'live.days' },
  { from: 'Disk needed for 30 days',            group: 'Live storage',   label: 'Required Live Storage for 30days',       key: 'live.required.30d' },
  { from: 'Disk needed for 90 days',            group: 'Live storage',   label: 'Required Live Storage for 90days',       key: 'live.required.90d' },
  { from: 'Oldest index day',                   group: 'Live storage',   label: 'Live Indices From',                      key: 'live.from' },
  { from: 'Newest index day',                   group: 'Live storage',   label: 'Live Indices To',                        key: 'live.to' },
  { from: 'Backup space available',             group: 'Backup storage', label: 'Current Backup Storage',                 key: 'backup.total' },
  { from: 'Where backups go',                   group: 'Backup storage', label: 'Backup Storage Type',                    key: 'backup.type' },
  { from: 'Backup space required for 365 days', group: 'Backup storage', label: 'Required Backup Storage for 365 days',   key: 'backup.required.365d' },
  { from: 'Days the backup size buys',          group: 'Backup storage', label: 'Current Backup storage Store upto',      key: 'backup.days' },
  // Read from the dates inside the index names, not from when the snapshot ran — the
  // question "how far back can I restore to" is about the data, not the schedule.
  { from: 'Oldest index day backed up',         group: 'Backup storage', label: 'Snapshot Indices From',                  key: 'backup.from' },
  { from: 'Newest index day backed up',         group: 'Backup storage', label: 'Snapshot Indices To',                    key: 'backup.to' },
];

export const CLIENT_COLUMNS = CLIENT_VIEW.map(({ from, group, label, key }) => {
  const src = SHEET_COLUMNS.find((c) => c.label === from);
  if (!src) throw new Error(`client storage plan: no report column named "${from}"`);
  return { ...src, group, label, key };
});

/**
 * One client's storage plan as values, in column order — what the Zabbix feed sends.
 *
 * Built from CLIENT_COLUMNS and nothing else, so a figure in Zabbix and the same figure in
 * the Client plan grid are one calculation. `null` stays null: a value Elasticsearch could
 * not give is not sent as zero, it is not sent at all.
 */
export function clientPlanValues(r) {
  return CLIENT_COLUMNS.map((c) => {
    const v = c.get(r);
    return { key: c.key, label: c.label, group: c.group, unit: c.unit || '', kind: c.kind,
             value: v === undefined || v === '' ? null : v };
  });
}

/**
 * What the snapshot repositories of one cluster hold, in bytes (repoBytesOf, the one definition).
 *
 * Elasticsearch does not report a repository's size. One _status call per snapshot gives its
 * INCREMENTAL bytes (what it added) and its TOTAL bytes (everything it needs); at most `cap`
 * calls per repository a run (a snapshot already in the cache costs none, so the next run goes
 * on where this one stopped). The base snapshot of a repository (its oldest successful one) needs
 * its total, so it is asked again when only its incremental is cached. Since 0.3.104 the core measures them too,
 * every few days and on a person's Measure (REPO_SIZE_*, core/repo-size.js), and the cache is
 * seeded from what it holds.
 *
 * `cache`, when given, is a Map of `repo/snapshot` → incremental bytes and `totals` one of
 * `repo/snapshot` → total bytes; `shards` one → the per-shard figures (a snapshot without them is
 * asked again). A finished snapshot never changes size, so a caller that runs often need only ask
 * about the new ones. Same answer as repoBytesOf.
 */
export async function measureRepoBytes(cl, data, { cap = 60, cache = null, totals = null, shards = null } = {}) {
  const map = cache || new Map();
  const tot = totals || new Map();
  const per = shards || new Map();
  const failed = new Set();
  for (const repo of (data && data.repos) || []) {
    const listing = repoListing(data, repo);
    if (!listing.rows) continue;
    const kept = keptSnapshots(listing.rows);
    const base = baseSnapshot(kept);
    let calls = 0;
    for (const s of kept) {
      const id = `${repo.name}/${s.id}`;
      const known = map.has(id) && (s !== base || tot.has(id)) && per.has(id);
      if (known || calls >= cap) continue;
      calls++;
      try {
        const st = await cl.snapshotStatus(repo.name, s.id);
        const one = (st.snapshots || [])[0];
        const stats = (one && one.stats) || {};
        const inc = stats.incremental ? stats.incremental.size_in_bytes : null;
        const all = stats.total ? stats.total.size_in_bytes : null;
        // No size in the answer is not a size of 0.
        if (typeof inc !== 'number' || !isFinite(inc)) { failed.add(id); continue; }
        map.set(id, inc);
        if (typeof all === 'number' && isFinite(all)) tot.set(id, all);
        // Null when the answer has no per-index sizes: known, not asked again for them.
        per.set(id, shardFigures(one));
      } catch (_) { failed.add(id); }
    }
  }
  return repoBytesOf(data, map, failed, { totals: tot, shards: per });
}

const snapshotRunning = (s) => String((s && s.status) || '').toUpperCase() === 'IN_PROGRESS';

/** A repository's finished snapshots, oldest first (by start; one with no start last, then by name). */
export function keptSnapshots(rows) {
  const at = (s) => { const t = Number(s && s.start); return isFinite(t) && t > 0 ? t : Infinity; };
  return (rows || []).filter((s) => !snapshotRunning(s))
    .sort((a, b) => { const x = at(a), y = at(b); return x !== y ? (x < y ? -1 : 1) : String(a.id).localeCompare(String(b.id)); });
}

const snapshotOk = (s) => String((s && s.status) || '').toUpperCase() === 'SUCCESS';

/** The snapshot whose total is the base of a repository's size: its oldest SUCCESS one (kept oldest first), or null. */
export function baseSnapshot(kept) {
  return (kept || []).find(snapshotOk) || null;
}

/**
 * Which definition a shared repository size (Play's `repoSize`, PLAY_SHARE_PUT) was worked out
 * by. 2: repoBytesOf's (0.3.104: exact only when proven, else "at least"). A shared figure
 * without it is an older sum of the added bytes alone, which was too low, and is not shown.
 */
export const REPO_SIZE_DEF = 2;

/**
 * Whether a repoBytesOf answer (`m`, over `data`) may be shared with Play: only one worked out
 * from listings read in full. A listing not read (yet, switched off, failed) or cut short is no
 * evidence the size changed, so it never replaces what another page shared.
 */
export function repoShareable(data, m) {
  return !!m && reposRead(data) && !m.more && !(m.unlisted && m.unlisted.length);
}

/**
 * What Snapshots and Reports share with Play for one cluster (PLAY_SHARE_PUT `repoSize`), from a
 * repoBytesOf answer: the size when it is whole; else `bytes` null and "at least" (or null, when
 * nothing is measured). Shared either way, so an exact figure shared earlier never outlives the
 * page's own "at least". `sizesAt`: when the snapshot sizes were measured.
 */
export function repoShareData(m, sizesAt) {
  const whole = !!m && m.total !== null;
  // `why`: the first reason a fully measured size is only "at least" (repoBytesOf), for Play's hover.
  const why = !whole && m && m.why && m.why.length ? String(m.why[0]).slice(0, 300) : null;
  return { def: REPO_SIZE_DEF, bytes: whole ? m.total : null, atLeast: whole || !m ? null : m.atLeast,
    counted: m ? m.counted : 0, failed: m ? m.failed : 0, sizesAt: typeof sizesAt === 'number' && isFinite(sizesAt) ? sizesAt : null, why };
}

/** Where a repository keeps its data, as one key: its type and location (or bucket/base_path); '' when not said. */
const placeKey = (r) => (r && r.location ? `${String(r.type || '').toLowerCase()}|${r.location}` : '');

/**
 * Repositories registered twice at one place (the same type and location, or bucket and base
 * path): `Map` of the second (and later) name → the first's. They hold the same files, so they
 * count once against the capacity and in a cluster's size.
 */
export function sameLocation(repos) {
  const first = new Map(), out = new Map();
  for (const r of repos || []) {
    const k = placeKey(r);
    if (!k) continue;
    if (first.has(k)) out.set(r.name, first.get(k)); else first.set(k, r.name);
  }
  return out;
}

/** The ⓘ of a repository's size, on the Snapshots page's Size column and Backup disk's tile. */
export const REPO_SIZE_INFO = "Elasticsearch does not report the space a repository uses on disk. Worked out from each snapshot's sizes, per shard where the server measured them: the oldest kept successful snapshot's full size, plus what each later one added or still uses. Never above what the repository holds. Exact only when proven: every snapshot from the oldest successful one on is successful, no file comes from a snapshot no longer kept, and every later snapshot is an SLM run with none of its runs missing. Otherwise \"at least\", and why. One thing no figure shows: a snapshot taken by hand and deleted again, whose files a later one still uses; then even an \"exact\" size is that much short. Files a failed delete left behind are in no figure (Clean up removes them).";

/**
 * The one definition of a repository's size, from what is already measured and nothing else (the
 * Clusters page, Reports, Play's backups and the Snapshots page's backup disk all read it).
 *
 * Per repository, from its oldest kept SUCCESS snapshot (the base) on: with each snapshot's sizes
 * per shard (the server's measurement), the per-shard bound of core/repo-proof.js; without them,
 * the base's TOTAL bytes plus the INCREMENTAL bytes of every kept snapshot taken after it. Either
 * is a lower bound of what the repository holds — never above it. It is the size ("exact") only
 * when proven (owner, 2026-12-04): the base is the oldest kept snapshot, it and every later one
 * are SUCCESS, the shard figures show no file from a snapshot no longer kept, and every later
 * snapshot is an SLM run whose schedule shows none missing since the base. Otherwise "at least",
 * with why. Summed over the repositories, a repository registered twice at one place counted once
 * (sameLocation). Files a failed delete left behind are in no figure.
 *
 * Snapshots older than the base (PARTIAL, FAILED) are measured but not added: the base usually
 * references what they wrote, so adding it could pass the real size. With no successful snapshot
 * at all, every kept one's incremental is added: what each wrote new, no file twice.
 *
 * `sizes` is a Map of `repo/snapshot` → incremental bytes, `totals` one → total bytes, `shards`
 * one → the per-shard figures ({index: [inc0, tot0, inc1, tot1, …]}); `failed` the keys whose
 * measurement failed. `only`, when given, limits it to one repository. The SLM policies are the
 * cluster's (`data.slm`), each listing row's `policy` its snapshot's metadata.
 *
 * `{total, atLeast, counted, failed, of, more, unlisted, running, oldestUnknown, notBase,
 * unproven, why, checks}`: `total` only when every figure it needs is measured and the figure is
 * proven, else null — `atLeast` is then the bound of what was measured (null when nothing that
 * adds to it was). `of` is how many finished snapshots the listings name, `more` that a listing
 * was cut, `unlisted` the repositories with no listing, `running` the snapshots still running —
 * not asked and not counted — `oldestUnknown` the repositories whose base's total is not
 * measured, `notBase` those whose oldest kept snapshot is not successful, `unproven` those
 * measured in full but not proven exact, `why` their reasons in words, `checks` what was checked
 * ({what, ok}) for the ⓘ. A short sum is never passed off as a complete one (repoMeasureText).
 */
export function repoBytesOf(data, sizes, failed = new Set(), { only = null, totals = null, shards = null } = {}) {
  let sum = 0, low = 0, counted = 0, nFailed = 0, of = 0, more = false, running = 0, seen = 0, oldestUnknown = 0, notBase = 0, unproven = 0, shardsLeft = 0;
  let got = false;   // a figure went into "at least" (older-than-base ones are counted but add nothing)
  const unlisted = [], why = [], checks = [];
  const num = (m, k) => (m && m.has(k) ? Number(m.get(k)) : NaN);
  const repos = (data && data.repos) || [];
  const twice = only === null ? sameLocation(repos) : new Map();
  const many = repos.filter((r) => (only === null || r.name === only) && !twice.has(r.name)).length > 1;
  for (const repo of repos) {
    if (only !== null && repo.name !== only) continue;
    if (twice.has(repo.name)) continue;
    seen++;
    const listing = repoListing(data, repo);
    if (!listing.rows) { unlisted.push(repo.name); continue; }
    if (listing.cut) more = true;
    const kept = keptSnapshots(listing.rows);
    running += listing.rows.length - kept.length;
    const base = baseSnapshot(kept);
    if (kept.length && kept[0] !== base) notBase++;
    let rSum = 0, rLow = 0, rCounted = 0, rGot = false, rBaseKnown = !base;
    let beforeBase = base !== null;
    for (const s of kept) {
      of++;
      const id = `${repo.name}/${s.id}`;
      const inc = num(sizes, id);
      if (s === base) {
        beforeBase = false;
        // The base: everything it needs, the files other ones share with it included.
        const all = num(totals, id);
        if (isFinite(all)) { rSum += all; rLow += all; rCounted++; rGot = true; rBaseKnown = true; continue; }
        oldestUnknown++;
        if (isFinite(inc)) { rLow += inc; rGot = true; } else if (failed && failed.has(id)) nFailed++;
        continue;
      }
      if (beforeBase) {
        // Older than the base (PARTIAL, FAILED): the base usually still holds what it wrote, so
        // adding it could say more than the repository holds. Measured, never added.
        if (isFinite(inc)) rCounted++; else if (failed && failed.has(id)) nFailed++;
        continue;
      }
      if (isFinite(inc)) { rSum += inc; rLow += inc; rCounted++; rGot = true; } else if (failed && failed.has(id)) nFailed++;
    }
    const complete = rCounted === kept.length && rBaseKnown;
    // The proof, once every figure it needs is measured: the base and what came after it.
    const name = many ? `${repo.name}: ` : '';
    if (base && complete) {
      const chain = kept.slice(kept.indexOf(base));
      const after = chain.slice(1);
      const sc = shardChainOf(shards, repo.name, chain);
      // With the shard figures, their bound; never below the plain sum (both are lower bounds).
      if (sc.bound !== null) { rSum = Math.max(rSum, sc.bound); rLow = rSum; }
      const reasons = [];
      const okAfter = after.every(snapshotOk);
      if (!okAfter) reasons.push('a later snapshot is partial or failed');
      if (after.length && sc.missing) { shardsLeft += sc.missing; reasons.push(`${plural(sc.missing, 'snapshot')} not yet measured per index (the server measures them on its next run)`); }
      if (after.length && sc.none) reasons.push(`${plural(sc.none, 'snapshot')} answered with no per-index sizes, so a deleted snapshot cannot be ruled out`);
      for (const d of sc.deleted.slice(0, 2)) reasons.push(`a snapshot between ${d.before.id} and ${d.after.id} was deleted (${d.after.id} uses files that no kept snapshot before it has)`);
      if (sc.deleted.length > 2) reasons.push(`and ${sc.deleted.length - 2} more like it`);
      if (sc.series.length) reasons.push(`this repository holds more than one set of indices (${sc.series[0].after.id} has indices the oldest kept snapshot has not, with files from snapshots no longer kept)`);
      const slm = slmComplete(base, after, data && data.slm);
      reasons.push(...slm.why);
      checks.push({ what: `${name}the oldest kept snapshot (${base.id}) is successful`, ok: kept[0] === base },
        { what: `${name}every later snapshot is successful`, ok: okAfter });
      if (after.length) {
        checks.push({ what: `${name}the per-index sizes show no file from a deleted snapshot`, ok: sc.bound !== null && !sc.deleted.length && !sc.series.length },
          { what: `${name}every later snapshot is an SLM run, and no run is missing since ${base.id}`, ok: slm.ok });
      }
      if (reasons.length && kept[0] === base) { unproven++; why.push(...reasons.map((r) => name + r)); }
    }
    sum += rSum; low += rLow; counted += rCounted; got = got || rGot;
  }
  // Repositories read and holding no snapshot: 0, measured. A list nobody read: not known.
  const whole = (only !== null ? seen > 0 : reposRead(data)) && counted === of && !more && !unlisted.length && !notBase && !unproven;
  // Nothing that adds measured (only snapshots older than an unread base): not "at least 0 B".
  return { total: whole ? sum : null, atLeast: got ? low : null, counted, failed: nFailed, of, more, unlisted, running, oldestUnknown, notBase, unproven, shardsLeft, why, checks };
}

/**
 * shardChain over a repository's chain, remembered per `shards` Map while the chain and each of its
 * figures are the same objects: every page draws the size several times, and a repository can
 * hold many snapshots of thousands of shards.
 */
const chainMemo = new WeakMap();
function shardChainOf(shards, repoName, chain) {
  const figs = chain.map((s) => (shards && shards.has(`${repoName}/${s.id}`) ? shards.get(`${repoName}/${s.id}`) : undefined));
  const of = new Map(chain.map((s, i) => [s, figs[i]]));
  if (!shards) return shardChain(chain, (s) => of.get(s));
  let m = chainMemo.get(shards);
  if (!m) { m = new Map(); chainMemo.set(shards, m); }
  const key = `${repoName}\u0000${chain.map((s) => s.id).join('\u0000')}`;
  const hit = m.get(key);
  if (hit && hit.figs.length === figs.length && hit.figs.every((f, i) => f === figs[i])) return hit.r;
  const r = shardChain(chain, (s) => of.get(s));
  if (m.size > 200) m.clear();
  m.set(key, { figs, r });
  return r;
}

/** The ⓘ of a size: what it is, then each check and whether it passed. */
export function repoProofText(m) {
  if (!m || !m.checks || !m.checks.length) return REPO_SIZE_INFO;
  return `${REPO_SIZE_INFO}\n${m.checks.map((c) => `${c.ok ? '✓' : '✗'} ${c.what}`).join('\n')}`;
}

/** "measured 60 of 212 snapshots: at least 4.1 TB", for a measurement that is not whole; '' when it is. */
export function repoMeasureText(m, fmt) {
  if (!m || m.total !== null) return '';
  if (!m.of && !m.more && !m.unlisted.length) return 'not measured: the repositories have not been read';
  const all = m.counted === m.of && !m.more;
  const parts = [m.atLeast === null ? `measured ${m.counted} of ${m.of}${m.more ? '+' : ''} snapshots`
    : all ? `at least ${fmt(m.atLeast)}` : `measured ${m.counted} of ${m.of}${m.more ? '+' : ''} snapshots: at least ${fmt(m.atLeast)}`];
  if (m.failed) parts.push(`${m.failed} could not be read`);
  if (m.oldestUnknown) parts.push(m.oldestUnknown === 1 ? "the oldest snapshot's full size not measured" : `the oldest snapshot's full size not measured in ${m.oldestUnknown} repositories`);
  if (m.notBase) parts.push(m.notBase === 1 ? 'the oldest kept snapshot is not successful, so the size is only "at least"' : `the oldest kept snapshot is not successful in ${m.notBase} repositories, so the size is only "at least"`);
  if (m.why && m.why.length) parts.push(...m.why);
  if (m.unlisted && m.unlisted.length) parts.push(`${plural(m.unlisted.length, 'repository', 'repositories')} not listed`);
  if (m.running) parts.push(`${plural(m.running, 'snapshot')} running, not counted`);
  return parts.join(' · ');
}
/**
 * Whether measuring again could make a measurement that is not whole whole (something listed is
 * not measured, or could not be read); false when it is "at least" only for what measuring cannot
 * change: an oldest kept snapshot that is not successful.
 */
export function repoMeasureLeft(m) {
  return !!m && (m.counted < m.of || m.failed > 0 || m.oldestUnknown > 0 || m.shardsLeft > 0);
}
function round1(v) { return v === null || v === undefined || !isFinite(v) ? null : Math.round(v * 10) / 10; }
function floorOrNull(v) { return v === null || v === undefined || !isFinite(v) ? null : Math.floor(v); }

/** How a cell prints — one place, so the grid and the CSV agree. */
export function sheetCell(col, r) {
  const v = col.get(r);
  if (col.kind === 'bool') return v === null || v === undefined ? 'unknown' : v ? 'YES' : 'NO';
  if (v === null || v === undefined || v === '') return '–';
  return String(v);
}
