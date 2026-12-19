/** Application state, refresh loop and auto-reconnect. */

import { namesText } from './log-types.js';
import { serverRunOf, levelsOf } from './delay-levels.js';
import { EsClient, primeWorker, setBadge, requestStats, workerStatus,
         fleetState, clusterDataset, refreshFleet, withFreshReads } from './es.js';
// lib/fmt is a leaf: no cycle, and two alert sentences need to read like the rest of the UI.
import { bytes as bytesish, ago, dur, dtz, hmz } from '../lib/fmt.js';
import { diskState, diskLines, DISK_HYSTERESIS, heapStep, tuneAlerts, alertCounts } from './alert-tuning.js';
import { clusterDiskPercent } from './nodes-shards.js';
import { isAcked, ackFor, acksRev } from './acks.js';
import { mergeAlerts, isOpen, holdUnreachable } from './alert-groups.js';
import { HELD_DATASETS, HELD_MAX_AGE_MS, stampHeld, evaluatedAt } from './alert-held.js';
import { alertHistory } from './alert-history.js';
// Cyclic with field-volume.js, which needs client() from here. Safe because both sides
// only touch the other inside functions, never while the modules are evaluating.
import { fieldVolumeSpikes, clearFieldVolume } from './field-volume.js';
import { diskBalance, balanceHeadline, primaryAction, CLUSTER_SETTINGS_PATH } from './disk-balance.js';
import { DEFAULTS, resolveDiskDefaults, statedDiskLines, authHeaderFor, loadZabbixClusters, mergeZabbixClusters, zabbixDrift, zabbixListProblem } from './config.js';
import { isOff } from './collection.js';
import { loadClusterMeta, slmExempt } from './cluster-kind.js';
import { ZABBIX_ITEMS, fromZabbix } from './zabbix-metrics.js';
import { shardAllocation } from './cluster-detail.js';
import { bridge, subscribe } from './transport.js';
import { automationAlerts } from './automation.js';
import { loadAlertSettings, applySettings, effectiveDefaults, diskLayers, isEnabled, HEAP_HIGH_PERCENT } from './alert-rules.js';
// Bounded fan-out for the fleet refresh loop — see runBounded's own doc comment for why:
// a page asking every cluster something at once is a simultaneous aggregation against
// each one, and the clusters this app watches are the ones already under load.
import { runBounded } from './fleet.js';
import { spanDaysIso, currentRun } from './volume.js';
import { restorableIndices, failedIndexNames, LISTING_SIZE } from './snapshot-restorable.js';
import { clustersToAsk } from '../lib/demand.js';
import { limiter } from '../lib/limit.js';
import { isStale } from '../lib/freshness.js';
import { sortByName } from '../lib/cluster-order.js';
import { ilmErrorsOf } from './lifecycle-errors.js';
import { pausedLine, GAP } from './policy.js';
import { credentialsKeptOnServer } from './server-credentials.js';

class Emitter {
  constructor() { this.map = new Map(); }
  on(ev, fn) { (this.map.get(ev) || this.map.set(ev, new Set()).get(ev)).add(fn); return () => this.off(ev, fn); }
  off(ev, fn) { const s = this.map.get(ev); if (s) s.delete(fn); }
  emit(ev, payload) {
    // Anything but the clock tick may have changed what alerts() would say.
    if (ev !== 'tick' && ev !== 'refreshing') alertsMemo.rev++;
    if (ev === 'data' || ev === 'indices' || ev === 'config') {
      if (typeof payload === 'string') revs.byId.set(payload, (revs.byId.get(payload) || 0) + 1);
      else revs.all++;
    }
    (this.map.get(ev) || []).forEach((fn) => { try { fn(payload); } catch (e) { console.error(e); } });
  }
}

/**
 * alerts() is a walk over every cluster, every repository's snapshots and every node, and
 * a page asks for it several times per draw — on a hundred-odd clusters that was a large
 * part of each redraw. See cachedAlerts().
 */
const alertsMemo = { rev: 0, at: 0, forRev: -1, value: null, held: [], deps: [] };

/**
 * A number that changes whenever a cluster's data does: every 'data' or 'indices' event
 * about it, and every one about no cluster in particular (a new config, a delay summary).
 * Pages use it as part of the signature of what they drew for that cluster (lib/keyed.js),
 * so an unchanged cluster's row is not rebuilt because another cluster's answer arrived.
 */
const revs = { all: 0, byId: new Map() };
export function clusterRev(id) { return `${revs.all}.${revs.byId.get(id) || 0}`; }
const ALERTS_MEMO_MS = 1000;
/** Forget the memoised alert list — for a caller that changed state without the bus. */
export function invalidateAlerts() { alertsMemo.rev++; }

export const bus = new Emitter();

export const state = {
  mode: 'live',        // 'live' | 'snapshot'
  snapshot: null,      // metadata when mode === 'snapshot'
  config: null,
  handle: null,
  /** The Zabbix cluster list could not be read (config.js zabbixListProblem), or null. */
  zabbixList: null,
  defaults: { ...DEFAULTS },
  clients: new Map(),
  data: new Map(),
  indices: new Map(),
  /** Shard table, tasks, thread pools and pending tasks per cluster — see fetchShards. */
  shards: new Map(),
  selected: 'all',
  autoRefresh: false,   // opt-in; see DEFAULTS.autoRefresh and the top-bar toggle
  lastRefresh: 0,
  /**
   * When each dataset was last fetched, keyed `${clusterId}:${dataset}`.
   *
   * Separate from lastRefresh, which says when ANY refresh ran. One timestamp made
   * indices fetched ten minutes ago and disk stats fetched ten seconds ago read as
   * equally current — and once a page serves cached data, its age stops being a detail
   * and becomes part of whether the number is true.
   */
  fetchedAt: {},
  refreshing: false,
  /** Who is signed in ({name, role, scoped, playOnly}), on builds with accounts; null on the portable one. */
  caller: null,
  timer: null,
  tick: null,
  nextRefreshAt: 0,
};

/**
 * The enabled clusters, A–Z (lib/cluster-order.js) — the order every cluster list in the app
 * shows, from the top-bar picker to the per-cluster blocks on each page. Sorted once per
 * config: a config change replaces `config.clusters` outright, so the array is the key.
 */
let byName = { src: null, len: -1, list: [] };
export function clusters() {
  const src = state.config && state.config.clusters;
  if (!src) return [];
  if (byName.src !== src || byName.len !== src.length) {
    byName = { src, len: src.length, list: sortByName(src) };
  }
  return byName.list.filter((c) => c.enabled);
}
export function client(id) { return state.clients.get(id); }
/** EsClient.readingSince, or "now" for a client without it (a stand-in in a check). */
const readingWindow = (cl) => (cl && typeof cl.readingSince === 'function' ? cl.readingSince() : () => Date.now());

/**
 * Record when `dataset` for `clusterId` was fetched: now, or `at` — when the cluster gave the
 * oldest answer it was made of (EsClient.readingSince), so a reading the core served from
 * inside the duplicate-request gap is never stamped as fresher than it is.
 */
export function stampFetch(clusterId, dataset, at = Date.now()) {
  state.fetchedAt[`${clusterId}:${dataset}`] = at;
}

/** When it was fetched, or 0 if this dataset has never been read. */
export function fetchedAt(clusterId, dataset) {
  return state.fetchedAt[`${clusterId}:${dataset}`] || 0;
}

/**
 * The oldest fetch across several clusters — what a fleet-wide page must show.
 * Reporting the newest would describe the freshest cluster and quietly imply the
 * stalest one was just as current.
 */
export function oldestFetch(clusterIds, dataset) {
  const ts = clusterIds.map((id) => fetchedAt(id, dataset)).filter(Boolean);
  return ts.length === clusterIds.length && ts.length ? Math.min(...ts) : 0;
}

/**
 * One cluster's health as the operator should read it: 'green' | 'yellow' | 'red' |
 * 'unreachable' | 'loading'. Unreachable means a fetch was answered "no"; a cluster whose
 * health has not been read yet is 'loading' — never counted as green. The top bar and the
 * Clusters page both read this, so they cannot disagree.
 */
export function healthState(d) {
  if (!d) return 'loading';
  if (!d.reachable && d.updatedAt) return 'unreachable';
  const st = d.healthUnknown ? null : d.health && d.health.status;
  return st === 'green' || st === 'yellow' || st === 'red' ? st : 'loading';
}

export function activeClusters() {
  const all = clusters();
  return state.selected === 'all' ? all : all.filter((c) => c.id === state.selected);
}

/**
 * A credential typed into the app rather than read from the YAML.
 * Memory only: it is never written to disk unless you tick "remember in the OS vault".
 * It is re-applied after a config reload so editing the YAML does not log you out.
 */
let sessionCred = null;

export function hasSessionCredential() { return !!sessionCred; }
export function sessionCredentialLabel() {
  if (!sessionCred) return '';
  if (sessionCred.apiKey) return 'API key';
  if (sessionCred.bearer) return 'bearer token';
  return sessionCred.username || 'credential';
}

/** Clusters the config file did not supply a usable secret for. */
export function clustersNeedingCredential() {
  return clusters().filter((c) => c.needsCred && !c.anonymous && c.source !== 'zabbix');
}

/** Clusters whose credential was rejected by Elasticsearch. */
export function clustersWithAuthError() {
  // A Zabbix cluster's credential is fixed in Vault or on its Zabbix host, never by typing
  // one here — the Config page's Zabbix tab says which.
  return clusters().filter((c) => { const cl = state.clients.get(c.id); return c.source !== 'zabbix' && cl && cl.state === 'auth_error'; });
}

/** A username the YAML already named, to prefill the prompt. */
export function suggestedUsername() {
  const c = clusters().find((x) => x.suggestedUsername);
  return c ? c.suggestedUsername : '';
}

function stampCredential(c, cred) {
  c.authHeader = authHeaderFor(cred);
  c.credSource = 'session';
  c.needsCred = false;
  c.anonymous = false;
  c.clearCred = false;
  c.username = cred.username || (cred.apiKey ? '(api key)' : cred.bearer ? '(bearer)' : '');
}

/** Stamp an unlocked (decrypted) credential onto one cluster — file-sourced, not session. */
export function applyUnlockedCredential(clusterId, cred) {
  const c = state.config && state.config.clusters.find((x) => x.id === clusterId);
  if (!c) return;
  stampCredential(c, cred);
  c.credSource = c.hasOwnCred ? 'cluster' : 'shared';
}

/** Re-apply the typed credential after a config reload. */
export function applySessionCredential({ overrideAll = false } = {}) {
  if (!sessionCred || !state.config) return 0;
  let n = 0;
  for (const c of state.config.clusters) {
    if (c.source === 'zabbix') continue;
    if (c.needsCred || c.credSource === 'session' || overrideAll) { stampCredential(c, sessionCred); n++; }
  }
  return n;
}

/**
 * Store a credential typed by the user and push it to every cluster that needs one
 * (or to all clusters when overrideAll is set), then reconnect.
 */
export async function setSessionCredential(cred, { overrideAll = false } = {}) {
  // Hosted: the server keeps credentials, the browser holds none — a typed one held here rode
  // every later PRIME as the shared credential and could become the default nobody chose.
  if (credentialsKeptOnServer()) { sessionCred = null; await reconnectWithServerCredentials(); return 0; }
  sessionCred = cred;
  const n = applySessionCredential({ overrideAll });
  for (const c of state.config.clusters) {
    const cl = state.clients.get(c.id);
    if (cl) { cl.failures = 0; cl.nextRetryAt = 0; cl.state = 'unknown'; }
  }
  await reprime();
  bus.emit('config', state.config);
  return n;
}

/**
 * Hosted: after a credential was kept on the server (CREDENTIAL_SET / PROMOTE), reconnect with
 * what the server now resolves — nothing typed is held or sent by this page.
 */
export async function reconnectWithServerCredentials() {
  if (!state.config) return;
  for (const c of state.config.clusters) {
    const cl = state.clients.get(c.id);
    if (cl) { cl.failures = 0; cl.nextRetryAt = 0; cl.state = 'unknown'; }
  }
  await reprime();
  bus.emit('config', state.config);
}

/** Drop a typed credential this page holds, without touching what the clusters use. */
export function forgetSessionCredential() { sessionCred = null; }

/**
 * Clusters an admin just gave a credential (the default, or their own) after they were
 * connected without one on purpose: the next PRIME tells the core to drop that decision
 * (`dropAnonymous`), which it otherwise keeps across page loads.
 */
const leavingAnonymous = new Set();
export function withdrawAnonymous(id) {
  if (!id) return;
  leavingAnonymous.add(String(id));
  const c = state.config && state.config.clusters.find((x) => x.id === id);
  if (c) c.anonymous = false;
}

/** Mark the clusters without a credential as deliberately anonymous. */
export async function continueAnonymously() {
  if (!state.config) return;
  for (const c of state.config.clusters) if (c.needsCred) c.anonymous = true;
  await reprime();
  bus.emit('config', state.config);
}

export async function clearSessionCredential() {
  sessionCred = null;
  if (state.config) {
    for (const c of state.config.clusters) {
      // `clearCred` makes the next prime say so explicitly; without it the core would keep
      // the credential it holds, which is the opposite of forgetting it.
      if (c.credSource === 'session' || c.credSource === 'server') {
        c.authHeader = null; c.credSource = 'none'; c.needsCred = true; c.username = ''; c.anonymous = false; c.clearCred = true;
      }
    }
  }
  await reprime();
  bus.emit('config', state.config);
}

export async function setConfig(config, handle) {
  // Every config, however it arrived, gets the clusters that are Zabbix hosts — here, once,
  // so reloading the file from the Config page cannot quietly drop them.
  const zl = await loadZabbixClusters();
  mergeZabbixClusters(config, zl.clusters);
  // Whether that list could be read (0.3.109): a Zabbix cluster missing because the sync failed is
  // said on the Clusters page, not left to vanish (config.js zabbixListProblem).
  state.zabbixList = zabbixListProblem(zl);
  // Hosted: each cluster's type, ULM and SLM expectation, once per config (cluster-kind.js).
  await loadClusterMeta();
  state.config = config;
  state.handle = handle !== undefined ? handle : state.handle;   // the remembered path, or null for load-once
  // Shipped defaults, then the file's, then whatever an admin retuned on the Config page.
  // Applied here so every reader of state.defaults — alerts, pages, charts — sees one
  // answer, rather than each of them remembering to consult the settings.
  // The disk lines once more over every layer that states them (file, Alert triggers, config.txt):
  // the old shipped High 80 / Critical 90 with no Warning reads as today's 80 / 85 / 90 (config.js resolveDiskDefaults).
  // config.defaults has the file's layers resolved already; the disk lines start again from what the
  // file and config.txt STATE, so an Alert-triggers value (say Warning 75) lands on them as stated.
  const alertSettings = loadAlertSettings(config.raw);
  const layers = diskLayers(config.raw);
  state.defaults = resolveDiskDefaults(effectiveDefaults({ ...DEFAULTS, ...config.defaults, ...statedDiskLines([layers[0], layers[2]]) }, alertSettings), layers);
  applySessionCredential();
  state.clients.clear();
  for (const c of config.clusters) {
    state.clients.set(c.id, new EsClient(c, state.defaults, reprime));
  }
  // Drop what we cached for clusters the file no longer names — otherwise a reload
  // that removed or renamed a cluster keeps rendering it from stale data.
  const live = new Set(config.clusters.map((c) => c.id));
  for (const m of [state.data, state.indices, state.shards, fleet.raw]) {
    for (const id of [...m.keys()]) if (!live.has(id)) m.delete(id);
  }
  // The cluster chosen stays chosen across pages (app.js resolveSelection), so a config that no
  // longer names it must let go of it here: a choice of nothing would show nothing and ask nothing.
  if (state.selected && state.selected !== 'all' && !live.has(state.selected)) state.selected = 'all';
  clearFieldVolume();   // field analysis is tied to the config that produced it
  await reprime();
  bus.emit('config', config);
}

export function isReadOnly() { return state.defaults.readOnly !== false; }

export async function reprime() {
  if (!state.config) return;
  // The server's credential-free view has nothing to prime with, and nobody holding it
  // may prime anyway. The core already holds what an admin gave it.
  if (state.config.serverView) return;
  // Zabbix clusters are the core's own: it read their credentials from Vault, and a
  // browser priming them would only offer it a worse copy.
  // A config cluster set aside because Zabbix has its address is still primed: its
  // credential is the one "use ElasticPro credentials" hands to the Zabbix cluster there.
  // A cluster switched off (enabled: false) is not given to the core, so it is not polled — not
  // even its health (0.3.80; Zabbix clusters switched off were already left out by the core).
  // Leaving it out forgets nothing: a credential kept on the server stays until cleared.
  const own = state.config.clusters.filter((c) => c.source !== 'zabbix' && c.enabled !== false).concat(state.config.shadowedClusters || []);
  const hosted = credentialsKeptOnServer();
  const dropAnonymous = [...leavingAnonymous];
  for (const c of own) if (leavingAnonymous.has(c.id)) c.anonymous = false;
  const res = await primeWorker(own, isReadOnly(), state.config.jumpHosts || [],
    // Unlocked sealed secrets are not written to the server's disk in the clear.
    { persist: !state.config.sealed,
      acceptAllCertificates: !!state.config.acceptAllCertificates,
      // ElasticPro's own credential, for Zabbix clusters when the config asks for it: one
      // typed this session wins, as it does for every cluster; else the config's shared one.
      // Hosted: never one typed here (the browser holds none), and the config file's only as
      // it is in the file — the one-time move to the server; with none, nothing is sent.
      sharedAuthHeader: hosted ? (state.config.sharedAuthHeader || undefined)
        : sessionCred ? authHeaderFor(sessionCred) : (state.config.sharedAuthHeader || ''),
      dropAnonymous });
  if (res && res.ok) for (const id of dropAnonymous) leavingAnonymous.delete(id);
  markServerHeld(res && res.held);
  markServerAnonymous(res && res.anonymous);
  markServerDefault(res && res.defaultCredential, res && res.held);
}

/** What the last PRIME said about the default credential: true, false, or null (not said). */
let serverDefault = null;
export function serverDefaultCredential() { return serverDefault; }

/**
 * Clusters the core's default credential covers need no prompt (0.3.46).
 *
 * The core says, on every PRIME, whether a cluster with no credential of its own is covered —
 * the default kept on the server, or a shared one — never the credential. A cluster that is not
 * anonymous on purpose and has nothing of its own then signs in with it, so it is not listed by
 * `clustersNeedingCredential()`: no "Sign in (N clusters)" and no startup prompt for a cluster
 * added after the default was set. A reply without the field (an older core) changes nothing.
 */
export function markServerDefault(covered, held = []) {
  if (typeof covered !== 'boolean') return;
  serverDefault = covered;
  if (!state.config) return;
  if (!covered) {
    // The default is gone (forgotten, or never set): what this page marked as signed in by the
    // server — and the core no longer holds — needs a credential again, and says so.
    const still = new Set(Array.isArray(held) ? held : []);
    for (const c of state.config.clusters) {
      if (!serverMarked.has(c.id) || still.has(c.id) || c.credSource !== 'server') continue;
      c.needsCred = true;
      c.credSource = 'none';
      if (c.username === '(default credential)' || c.username === '(held by the server)') c.username = '';
      serverMarked.delete(c.id);
    }
    return;
  }
  for (const c of state.config.clusters) {
    if (c.source === 'zabbix' || !c.needsCred || c.anonymous || c.clearCred) continue;
    c.needsCred = false;
    c.credSource = 'server';
    c.username = c.username || '(default credential)';
    serverMarked.add(c.id);
  }
}

/** Ids this page marked as signed in by the server (held, or covered by the default). */
const serverMarked = new Set();

/**
 * Clusters the core already holds a credential for need no prompt.
 *
 * On the hosted build the config file usually holds no password — an admin typed it once
 * and the server kept it. Every page load is a fresh app that re-reads that file, so
 * without this each one asked for the password again although the server had it.
 */
export function markServerHeld(held) {
  if (!Array.isArray(held) || !state.config) return;
  const ids = new Set(held);
  for (const c of state.config.clusters) {
    if (ids.has(c.id) && c.needsCred && !c.anonymous) {
      c.needsCred = false;
      c.credSource = 'server';
      c.username = c.username || '(held by the server)';
      serverMarked.add(c.id);
    }
  }
}

/**
 * Clusters the core was told to connect without a credential — "Continue without
 * credentials" — need no prompt either. That choice is kept by the core, not by the config
 * file this page re-read, so without this every page load asked again for a password the
 * cluster was deliberately connected without.
 */
export function markServerAnonymous(anonymous) {
  if (!Array.isArray(anonymous) || !state.config) return;
  const ids = new Set(anonymous);
  for (const c of state.config.clusters) {
    if (ids.has(c.id) && c.needsCred) c.anonymous = true;
  }
}

/** What to call the config file in a sentence: its name when one is loaded. */
export function configFileName() {
  return (state.config && state.config.fileMeta && state.config.fileMeta.name) || 'The config file';
}

/* ------------------------------- data fetching ------------------------------- */

function repoLocation(settings = {}) {
  if (settings.location) return settings.location;
  if (settings.bucket) return `${settings.bucket}${settings.base_path ? '/' + settings.base_path : ''}`;
  if (settings.container) return `${settings.container}${settings.base_path ? '/' + settings.base_path : ''}`;
  if (settings.url) return settings.url;
  if (settings.path) return settings.path;
  return '';
}

async function settled(p) {
  try { return { ok: true, value: await p }; } catch (e) { return { ok: false, error: e }; }
}

/**
 * Turn raw Elasticsearch responses into the shape every page renders from.
 * `raw` values are {ok, value} pairs, so a live fetch and a snapshot file take the
 * identical path through here — the pages cannot tell the two apart, and neither can
 * drift away from the other.
 */
export function buildClusterData(id, prev, raw) {
  const { root, health, alloc, nodes, repos, slm, slmStatus, ilm, ilmErr, repoPaths,
          ilmPolicies, ilmOfIndices, clusterSettings } = raw;
  const out = { ...prev, id, loading: false, updatedAt: raw.updatedAt || Date.now() };

  out.reachable = root.ok || health.ok;
  out.error = out.reachable ? null : (root.error && root.error.res) || { message: String(root.error && root.error.message) };
  out.info = root.ok ? root.value : prev.info || null;
  out.health = health.ok ? health.value : null;

  // disk usage aggregated from _cat/allocation (bytes)
  if (alloc.ok) {
    const rows = alloc.value.filter((r) => r.node && r.node !== 'UNASSIGNED');
    const sum = (k) => rows.reduce((s, r) => s + (Number(r[k]) || 0), 0);
    out.disk = {
      used: sum('disk.used'), avail: sum('disk.avail'), total: sum('disk.total'),
      indicesBytes: sum('disk.indices'), shards: sum('shards'),
      percent: sum('disk.total') ? (sum('disk.used') / sum('disk.total')) * 100 : NaN,
      nodes: rows,
      unassignedShards: Number((alloc.value.find((r) => r.node === 'UNASSIGNED') || {}).shards || 0),
    };
  }
  out.nodes = nodes.ok ? nodes.value : [];
  // Whether the node list was read: true, false when the read failed, null when it was not asked
  // (never fetched in the fleet — `unknown` with no error of its own — or skipped because the
  // cluster did not answer). An empty list from a read that failed or never went is not "0 nodes".
  const failedRead = !!(nodes.error && nodes.error.res && nodes.error.res.kind && nodes.error.res.kind !== 'unknown');
  out.nodesRead = nodes.ok ? true : nodes.skipped || (nodes.unknown && !failedRead) ? null : false;

  // Total disk CAPACITY, and whether it changed since the last look.
  //
  // Not usage — the size of the disk itself. It should be a constant, so a change means
  // somebody added storage or a data path went away, and the second one is a fault that
  // looks like nothing else on this page.
  //
  // Guarded against the way it would otherwise cry wolf: disk.total is summed over the
  // nodes present in _cat/allocation RIGHT NOW, so a node restarting drops out of the
  // table and capacity appears to fall. A change is only believed when the node count is
  // the same at both readings; when nodes came or went, the new figure is adopted
  // silently as the baseline. A rolling restart should not page anybody.
  out.capacity = alloc.ok && out.disk
    ? capacityChange(prev.capacity, out.disk.total, (out.disk.nodes || []).length)
    : prev.capacity || null;

  // Who is master, and whether that changed since the last look.
  //
  // A master election is not a fault on its own, but it is never nothing: it means the
  // old master left, was partitioned off, or was restarted, and whatever else went wrong
  // in that window usually starts there. The previous holder is remembered so the alert
  // can say what it changed from — "master is node-3" is not news, "master moved from
  // node-1 to node-3" is.
  if (nodes.ok) {
    const now = (out.nodes.find((n) => String(n.master || '').trim() === '*') || {}).name || null;
    out.master = now;
    if (prev.master && now && prev.master !== now) {
      out.masterChangedFrom = prev.master;
      out.masterChangedAt = Date.now();
    } else {
      // Carried forward so the alert survives the refreshes after the election itself.
      out.masterChangedFrom = prev.masterChangedFrom || null;
      out.masterChangedAt = prev.masterChangedAt || null;
    }
  } else {
    out.master = prev.master || null;
    out.masterChangedFrom = prev.masterChangedFrom || null;
    out.masterChangedAt = prev.masterChangedAt || null;
  }
  out.ilm = ilm.ok ? ilm.value : null;
  out.ilmErrorCount = ilmErr.ok && ilmErr.value && ilmErr.value.indices ? Object.keys(ilmErr.value.indices).length : 0;
  out.ilmErrors = ilmErr.ok && ilmErr.value ? ilmErr.value.indices || {} : {};
  out.slmStatus = slmStatus.ok ? slmStatus.value : null;
  out.slm = slm.ok ? Object.entries(slm.value || {}).map(([pid, p]) => ({ id: pid, ...p })) : [];
  // Unknown (the fleet cache has not fetched it yet) is not "this cluster has no SLM API".
  out.slmSupported = slm.ok ? true : slm.unknown ? (prev.slmSupported ?? null) : false;

  if (repoPaths.ok && repoPaths.value && repoPaths.value.nodes) {
    const set = new Set();
    Object.values(repoPaths.value.nodes).forEach((n) => {
      const r = n.settings && n.settings.path && n.settings.path.repo;
      (Array.isArray(r) ? r : r ? [r] : []).forEach((p) => set.add(p));
    });
    out.pathRepo = [...set];
  }

  if (repos.ok) {
    out.repos = Object.entries(repos.value || {}).map(([name, r]) => ({
      name, type: r.type, settings: r.settings || {}, location: repoLocation(r.settings || {}),
    }));
    out.reposRead = true;
  } else {
    // Not read is not "none": reposRead stays false until the list has been answered once.
    out.repos = prev.repos || [];
    out.reposRead = prev.reposRead === true;
  }

  out.clusterSettings = clusterSettings && clusterSettings.ok ? clusterSettings.value : prev.clusterSettings || null;
  out.appliedIlm = appliedIlm(ilmPolicies, ilmOfIndices) || prev.appliedIlm || null;
  // The last answer is kept (the page still has something to name), but when the latest ask
  // failed, or answered something unusable, it is flagged: lifecycle-errors.js ilmPolicyState
  // then says "Not known" rather than presenting the earlier answer as current. A fleet entry
  // whose last fetch failed keeps its last good body marked `stale: 'error'` (fleetPairs); a
  // dataset not fetched yet (`unknown`) is not a failure.
  const ofNow = ilmOfIndex(ilmOfIndices);
  out.ilmOfIndex = ofNow || prev.ilmOfIndex || null;
  out.ilmOfIndexFailed = !!(out.ilmOfIndex && ilmOfIndices
    && (ilmOfIndices.stale === 'error' || (!ofNow && !ilmOfIndices.unknown)));
  out.appliedSlm = appliedSlm(out.slm) || prev.appliedSlm || null;
  // Switched off for this cluster (Edit cluster › Collection, core/collection.js): never asked,
  // so the pages say it is off and where — never "unknown", never 0.
  const conf = (state.clients.get(id) || {}).c || (state.config ? clusters().find((x) => x.id === id) : null);
  out.switchedOff = { ilm: isOff(conf, 'ilm'), snapshots: isOff(conf, 'snapshots') };

  return out;
}

/**
 * The ILM policy the log indices are actually attached to, and the age at which it
 * deletes them — the cluster's real live retention, whatever the config claims.
 *
 * Which policy is in force is answered by the indices themselves rather than guessed:
 * a cluster can define a dozen policies and apply none of them.
 */
/**
 * { index: policy name or null } for every open index of the ilm_assign answer, or null when
 * it was not read — or came from a core that still asked for the policy name alone, which
 * leaves the indices without one out of the answer: their absence would read as "every index
 * managed". An index listed with its uuid and no lifecycle name has no ILM policy.
 */
export function ilmOfIndex(ofIndicesRes) {
  if (!ofIndicesRes || !ofIndicesRes.ok) return null;
  const out = {};
  for (const [index, entry] of Object.entries(ofIndicesRes.value || {})) {
    const s = (entry && entry.settings && entry.settings.index) || {};
    if (!s.uuid) return null;
    out[index] = (s.lifecycle && s.lifecycle.name) || null;
  }
  return out;
}

function appliedIlm(policiesRes, ofIndicesRes) {
  if (!policiesRes || !policiesRes.ok) return null;
  const policies = policiesRes.value || {};

  // Count how many indices name each policy; the commonest one governs the logs.
  const counts = new Map();
  if (ofIndicesRes && ofIndicesRes.ok) {
    for (const entry of Object.values(ofIndicesRes.value || {})) {
      const name = entry && entry.settings && entry.settings.index
        && entry.settings.index.lifecycle && entry.settings.index.lifecycle.name;
      if (name) counts.set(name, (counts.get(name) || 0) + 1);
    }
  }
  let name = null, indices = 0;
  for (const [n, c] of counts) if (c > indices) { name = n; indices = c; }
  // No index says so, but the cluster defines exactly one policy — that is the answer.
  if (!name) {
    const only = Object.keys(policies);
    if (only.length === 1) name = only[0];
  }
  if (!name || !policies[name]) return name ? { name, indices, deleteAfter: null, phases: [] } : null;

  const phases = (policies[name].policy && policies[name].policy.phases) || {};
  const order = ['hot', 'warm', 'cold', 'frozen', 'delete'];
  return {
    name,
    indices,
    deleteAfter: (phases.delete && phases.delete.min_age) || null,
    phases: order.filter((p) => phases[p]).map((p) => ({ phase: p, minAge: phases[p].min_age || '0ms' })),
    modifiedDate: policies[name].modified_date_string || null,
  };
}

/** The SLM policy actually configured, and the age at which it expires snapshots. */
function appliedSlm(slmList) {
  const list = slmList || [];
  if (!list.length) return null;
  // Prefer one that has actually run; a policy that never fired says little.
  const chosen = list.find((p) => p.last_success) || list[0];
  const pol = chosen.policy || {};
  const ret = pol.retention || {};
  return {
    name: chosen.id,
    repository: pol.repository || null,
    schedule: pol.schedule || null,
    expireAfter: ret.expire_after || null,
    minCount: ret.min_count ?? null,
    maxCount: ret.max_count ?? null,
    policies: list.length,
  };
}

/**
 * Re-read one cluster's own state. With the fleet cache: the `health` dataset, fetched now
 * (a Retry on a connection banner means "try again", not "show me the cache"), then
 * whatever else changed. Without it: every call, as it always was.
 */
export async function fetchOverview(id, opts = {}) {
  if (fleetMode() && fleetKnows(id)) {
    const r = await fetchFleetDataset(id, 'health', { maxAgeSec: 0 });
    if (r && r.ok) { await syncFleet(); return state.data.get(id) || null; }
  }
  return fetchOverviewDirect(id, opts);
}

async function fetchOverviewDirect(id, { withSnapshots = true } = {}) {
  const cl = state.clients.get(id);
  if (!cl) return null;
  const since = readingWindow(cl);
  const prev = state.data.get(id) || {};

  // Reach for the cluster before interrogating it.
  //
  // These two decide reachability (see buildClusterData), so both are tried. The other
  // eleven are only worth sending to something that answered: against a cluster that is
  // down they are eleven more connection timeouts establishing a fact the first two
  // already established, and they are why an offline cluster reported twenty-six
  // requests in five minutes — thirteen per refresh, every refresh, none of them
  // arriving anywhere.
  // A cluster that is a Zabbix host: what Zabbix already measured, where it is fresh, so
  // this tab does not poll the same endpoints again. Anything stale or missing is asked
  // of Elasticsearch directly, one call at a time.
  const z = cl.c.source === 'zabbix' ? await zabbixSide(id) : null;
  const [root, health] = await Promise.all([
    z && z.root ? { ok: true, value: { ...(prev.info || {}), ...z.root.value, version: { ...((prev.info || {}).version || {}), ...z.root.value.version } } }
      : settled(cl.root()),
    z && z.health ? z.health : settled(cl.health()),
  ]);
  const answered = root.ok || health.ok;

  // The same shape settled() produces, so buildClusterData cannot tell a skipped call
  // from a failed one and needs no special case for this.
  const skipped = () => ({ ok: false, error: (root.error || health.error), skipped: true });

  const [alloc, nodes, repos, slm, slmStatus, ilm, ilmErr, repoPaths, ilmPolicies,
         ilmOfIndices, clusterSettings] = answered
    ? await Promise.all([
        settled(cl.allocation()), settled(cl.nodes()),
        settled(cl.repositories()), settled(cl.slmPolicies()),
        z && z.slmStatus ? z.slmStatus : settled(cl.slmStatus()),
        z && z.ilm ? z.ilm : settled(cl.ilmStatus()), isOff(cl.c, 'ilm') ? skipped() : settled(cl.ilmErrors(cl.c.logIndexPattern)),
        settled(cl.json('GET', '/_nodes/settings?filter_path=nodes.*.settings.path.repo,nodes.*.name')),
        // What the cluster actually enforces, as opposed to what the config says it should.
        settled(cl.ilmPolicies()),
        isOff(cl.c, 'ilm') ? skipped() : settled(cl.ilmPolicyOfIndices(cl.c.logIndexPattern || '*')),
        // The real watermarks, so disk advice is not given against assumed thresholds. The one
        // path (disk-balance.js CLUSTER_SETTINGS_PATH), the same the core's fleet cache asks.
        settled(cl.json('GET', CLUSTER_SETTINGS_PATH)),
      ])
    : Array.from({ length: 11 }, skipped);

  const out = buildClusterData(id, prev, {
    root, health, alloc, nodes, repos, slm, slmStatus, ilm, ilmErr, repoPaths, ilmPolicies,
    ilmOfIndices, clusterSettings,
  });
  // Without the fleet cache, the last data read while it answered is what a held alert is
  // computed from (heldSource). One entry per cluster that is down; gone once it answers.
  if (answered) lastReachable.delete(id);
  else if (prev.reachable && !prev.healthUnknown) lastReachable.set(id, frozenCopy(prev));
  // The pattern the ILM/SLM error definition (lifecycle-errors.js) is read against.
  out.logIndexPattern = (cl.c && cl.c.logIndexPattern) || undefined;
  // Which figures came from Zabbix, and how old they were — the page says so.
  out.fromZabbix = z ? {
    parts: ['root', 'health', 'ilm', 'slmStatus'].filter((k) => z[k]),
    healthAge: z.ages.health ?? null,
  } : null;
  state.data.set(id, out);
  stampFetch(id, 'data', since());
  bus.emit('data', id);

  if (withSnapshots && out.repos.length && !isOff(cl.c, 'snapshots')) await fetchSnapshotsDirect(id);
  return out;
}

/** Zabbix's latest values for a Zabbix cluster, mapped; null when Zabbix cannot say. */
async function zabbixSide(id) {
  try {
    const res = await bridge({ type: 'ZABBIX_METRICS', clusterId: id, keys: Object.keys(ZABBIX_ITEMS) });
    return res && res.ok ? fromZabbix(res.items || {}, res.now || Math.floor(Date.now() / 1000)) : null;
  } catch (_) {
    return null;
  }
}

/**
 * Snapshot inventory per repo, with the index names in each snapshot.
 *
 * With the fleet cache this is the `snapshots_full` dataset (the verbose listing), asked
 * for now — the background `snapshots` dataset is the light _cat listing, which counts
 * snapshots but cannot say what is in them. Without it, the listing is fetched directly.
 */
export async function fetchSnapshots(id, { force = true } = {}) {
  if (fleetMode() && fleetKnows(id)) {
    const r = await fetchFleetDataset(id, 'snapshots_full', { maxAgeSec: force ? 0 : undefined });
    if (r && r.ok) return;
  }
  return fetchSnapshotsDirect(id);
}

/**
 * Make sure the snapshot listing in state.data carries index names, where that is what the
 * caller is about to ask (coverage days, "is this index in a snapshot").
 *
 * A no-op on the direct path, whose listing is already the verbose one. With the fleet
 * cache it asks for `snapshots_full` — answered at once when the core holds a fresh one —
 * which also marks it watched, so the core keeps it current while somebody is looking.
 */
export async function ensureFullSnapshots(id) {
  if (!fleetMode() || !fleetKnows(id)) return;
  await fetchFleetDataset(id, 'snapshots_full', {});
}

/**
 * One snapshot row per snapshot, from the verbose `_snapshot/<repo>/_all` listing.
 *
 * One definition for the direct fetch and the fleet cache's `snapshots_full`, which
 * carries the same body — the pages cannot tell which one they are reading.
 */
export function snapshotRowsVerbose(j, reSrc) {
  return ((j && j.snapshots) || []).map((s) => {
    const names = s.indices || [];
    const failed = (s.shards || {}).failed || 0;
    const row = {
      id: s.snapshot, status: s.state,
      start: s.start_time_in_millis || (s.start_time ? Date.parse(s.start_time) : 0),
      end: s.end_time_in_millis || (s.end_time ? Date.parse(s.end_time) : 0),
      duration: s.duration_in_millis,
      indices: names.length,
      indexNames: names,
      // Which indices lost a shard; null when the answer does not say (snapshot-restorable.js).
      failedIndices: failedIndexNames(s.failures, failed),
      successful: (s.shards || {}).successful || 0, failed,
      total: (s.shards || {}).total || 0,
    };
    return { ...row, ...restorableDays(row, reSrc) };
  }).sort((a, b) => b.start - a.start);
}

/** The same rows from `_cat/snapshots/<repo>` — counts only, no index names. */
export function snapshotRowsCat(rows) {
  return (Array.isArray(rows) ? rows : []).map((r) => ({
    id: r.id,
    status: r.status,
    start: Number(r.start_epoch) * 1000,
    end: Number(r.end_epoch) * 1000,
    duration: r.duration,
    indices: Number(r.indices) || 0,
    // _cat does not name the indices, so the covered range is unknown rather
    // than empty — the page says so instead of showing a misleading blank.
    indexNames: null,
    failedIndices: null,
    coverFrom: null, coverTo: null, coverDays: 0, missingDays: 0, leftDays: null, days: [],
    successful: Number(r.successful_shards) || 0,
    failed: Number(r.failed_shards) || 0,
    total: Number(r.total_shards) || 0,
  })).sort((a, b) => b.start - a.start);
}

async function fetchSnapshotsDirect(id) {
  const cl = state.clients.get(id);
  const d = state.data.get(id);
  if (!cl || !d) return;
  const since = readingWindow(cl);
  d.snapshots = d.snapshots || {};
  d.snapshotTotals = d.snapshotTotals || {};
  for (const repo of d.repos) {
    try {
      // The verbose listing is one call per repository and carries the index names,
      // which is what makes "which days of logs are actually in here" answerable.
      // _cat/snapshots is cheaper but returns only a count, so it is the fallback.
      const j = await cl.snapshots(repo.name, LISTING_SIZE);
      d.snapshots[repo.name] = snapshotRowsVerbose(j, cl.c.indexNameRegex);
      d.snapshotTotals[repo.name] = totalsOf(j);
      repo.error = null;
    } catch (e) {
      try {
        d.snapshots[repo.name] = snapshotRowsCat(await cl.snapshotsCat(repo.name));
        d.snapshotTotals[repo.name] = { whole: true };
        repo.error = null;
      } catch (e2) {
        // Not listed: absent, so every reader takes it as not known rather than as empty.
        delete d.snapshots[repo.name];
        delete d.snapshotTotals[repo.name];
        repo.error = e2.message || 'the listing could not be read';
      }
    }
  }
  state.data.set(id, d);
  stampFetch(id, 'data', Math.min(since(), fetchedAt(id, 'data') || Infinity));
  bus.emit('data', id);
}

/** What Elasticsearch said about how many snapshots there are, beside a verbose listing (7.14+). */
export function totalsOf(a) {
  const j = a && a.json ? a.json : a;
  const n = (k) => { const v = [a && a[k], j && j[k]].find((x) => Number.isFinite(x)); return v === undefined ? null : v; };
  return { total: n('total'), remaining: n('remaining') };
}

/** The days a snapshot row can give back: coveredDays over what is restorable, and those days. */
export function restorableDays(row, reSrc) {
  const { seen, ...cover } = daysIn(restorableIndices(row), reSrc);
  return { ...cover, days: [...seen].sort() };
}

/** One string per calendar day: a fleet's listings name the same few hundred days many thousands of times. */
const dayNames = new Map();
function internDay(day) { const k = dayNames.get(day); if (k) return k; dayNames.set(day, day); return day; }

/**
 * Which days of data a snapshot actually holds, read from the dates in its index names.
 *
 * This is not the same question as when the snapshot ran: a snapshot taken this morning
 * can contain ninety days of daily indices, and it is the span of those that says how
 * far back the backup reaches.
 */
export function coveredDays(names, reSrc) {
  const { seen: _, ...cover } = daysIn(names, reSrc);
  return cover;
}

function daysIn(names, reSrc) {
  let dated = 0;
  const perDay = new Map();
  for (const n of names || []) {
    const parsed = parseIndexName(n, reSrc).day;
    if (!parsed) continue;
    const day = internDay(parsed);
    dated++;
    perDay.set(day, (perDay.get(day) || 0) + 1);
  }
  const seen = new Set(perDay.keys());
  // The cover is the run of days that reaches the newest (volume.js currentRun): a few stray
  // old indices before a long gap do not make the snapshot reach back to them. They are
  // still in `seen` (and so in `days`) — restorable, and counted apart as leftDays.
  const run = currentRun([...seen]);
  const span = spanDaysIso(run.from, run.to);
  const left = run.left ? { days: run.left.days, from: run.left.from, to: run.left.to, gapDays: run.left.gapDays,
    indices: run.left.list.reduce((n, d) => n + perDay.get(d), 0) } : null;
  // Days inside the span that no index in the snapshot carries: a gap in what it holds.
  return { coverFrom: run.from, coverTo: run.to, coverDays: span, datedIndices: dated,
    missingDays: span - run.days.length, leftDays: left, seen };
}

/**
 * The index list. With the fleet cache (and the whole list, which is the only one it
 * keeps) the core's `indices` dataset, fetched first when it is older than its interval —
 * or at once when `force`, which is what a Reload button means. Otherwise directly.
 *
 * Throws when there is no list to give, as the direct call always has: an index list that
 * could not be fetched is unknown, and an empty array would read as "no indices".
 */
export async function fetchIndices(id, pattern = '*', { force = false } = {}) {
  if (pattern === '*' && fleetMode() && fleetKnows(id)) {
    const r = await fetchFleetDataset(id, 'indices', { maxAgeSec: force ? 0 : undefined });
    if (r && r.ok) {
      const e = r.entry || {};
      const a = e.data && e.data.indices;
      if (a && !a.ok) throw answerError(a);
      if (a && state.indices.has(id)) return state.indices.get(id);
      if (r.paused && !e.error) throw pausedError(r.paused);
      throw new Error((e.error && e.error.message)
        || (r.timedOut ? notInYet('The index list')
                       : 'the index list has not been fetched yet'));
    }
    if (r && !FALL_BACK_KINDS.has(r.kind)) throw new Error(r.message || r.kind || 'the index list could not be read');
  }
  const cl = state.clients.get(id);
  if (!cl) return [];
  const since = readingWindow(cl);
  let rows;
  try { rows = await cl.indices(pattern); } catch (e) { since(); throw e; }
  const parsed = rows.map((r) => parseIndexName(r.index, cl.c.indexNameRegex, r));
  state.indices.set(id, parsed);
  stampFetch(id, 'indices', since());
  bus.emit('indices', id);
  return parsed;
}

/**
 * The default naming pattern before 2.6.1. It demanded a source between `logstash-` and the
 * date, so a plain daily index — `logstash-2026.09.23` — matched nothing and read as
 * undated everywhere: the snapshot dialog said "no dated indices" while listing seven of
 * them. The example config copied this string into `defaults:`, so most config files carry
 * it verbatim; it is read as the current default rather than asking everyone to edit
 * theirs. A pattern anyone actually wrote is used exactly as written.
 */
export const LEGACY_INDEX_RE = '^(?<prefix>[a-z0-9_.-]*?logstash)-(?<source>.+)-(?<date>\\d{4}[.\\-]\\d{2}[.\\-]\\d{2})$';

/** The pattern a cluster's index names are read with — the legacy default upgraded. */
export function effectiveIndexRe(reSrc) {
  if (reSrc === undefined || reSrc === null || reSrc === '' || reSrc === LEGACY_INDEX_RE) return DEFAULTS.indexNameRegex;
  return reSrc;
}

const catNum = (v) => { const n = v === null || v === undefined || v === '' ? NaN : Number(v); return isFinite(n) ? n : null; };

let cachedRe = { src: null, re: null };
export function parseIndexName(name, reSrc, row = {}) {
  if (cachedRe.src !== reSrc) {
    try { cachedRe = { src: reSrc, re: new RegExp(effectiveIndexRe(reSrc)) }; }
    catch { cachedRe = { src: reSrc, re: null }; }
  }
  const m = cachedRe.re ? cachedRe.re.exec(name) : null;
  const g = (m && m.groups) || {};
  return {
    index: name,
    // The named group is `source`; `client` is still accepted because configs written
    // before the rename use it, and "client" means a whole cluster in this app.
    source: g.source || g.client || null,
    day: g.date ? g.date.replace(/[.\-]/g, '-') : null,
    health: row.health, status: row.status,
    pri: Number(row.pri) || 0, rep: Number(row.rep) || 0,
    // Null when Elasticsearch did not report it (a closed index, a red one): never 0
    // (core/index-figures.js sums them and says what is not counted).
    docs: catNum(row['docs.count']),
    deleted: catNum(row['docs.deleted']),
    size: catNum(row['store.size']),
    priSize: catNum(row['pri.store.size']),
    created: Number(row['creation.date']) || 0,
    uuid: row.uuid,
  };
}

/* --------------------------------- refreshing -------------------------------- */

/**
 * Re-read the fleet, or just the part of it being looked at.
 *
 * `selected: true` follows the cluster picker — one cluster when one is chosen, the whole
 * fleet on "All clusters". That is what the Refresh button means: refresh what is on
 * screen, not eleven clusters because one of them is.
 *
 * Everything else still sweeps the fleet, deliberately. Auto-refresh feeds the alert list
 * and the tab badge, which cover every cluster whichever one is selected, and a fleet
 * that only updated the cluster in front of you would go quietly stale everywhere else —
 * the failure being watched for is usually on the cluster nobody is looking at.
 */
/**
 * The datasets each refresh-menu entry asks the core for. The snapshot entry includes the
 * verbose listing only once something in this tab has needed it — asking for it marks it
 * watched, and the core then keeps polling it for every cluster named.
 */
function moduleDatasets(module) {
  if (module === 'health') return ['health'];
  if (module === 'indices') return ['indices'];
  // `snapshot_status` too: while this page is open (and for the watch window after) the core
  // keeps the running-snapshot reading fresh, which is what the page menu's dot reads
  // (core/snapshot-running.js) under a policy that fetches nothing on its own.
  if (module === 'snapshots') return ['policies', 'snapshots', 'snapshot_status', ...(fleet.onDemand.has('snapshots_full') ? ['snapshots_full'] : [])];
  return backgroundNames();
}

/**
 * Re-read the fleet.
 *
 * With the core's fleet cache (PING says `fleetCache: true`) this reads what the core
 * last found — FLEET_STATE {since} — and asks nobody anything; `force` (a person pressed
 * Refresh, or trusted a certificate) first has the core fetch the background datasets of
 * the named clusters now. The first read in a tab is never forced: a page load reading the
 * cache is the point of having one. Without the cache, every cluster is asked directly,
 * as it always was.
 */
export async function refreshAll({ force = false, selected = false } = {}) {
  if (state.refreshing || !state.config) return;
  // A Refresh a person pressed reads past the core's few-second read cache.
  if (force) return withFreshReads(() => refreshAllInner({ force, selected }));
  return refreshAllInner({ force, selected });
}

async function refreshAllInner({ force, selected }) {
  if (state.refreshing || !state.config) return;
  state.refreshing = true;
  bus.emit('refreshing', true);
  try {
    const viaFleet = (await detectFleet()) === 'fleet'
      && await refreshAllFleet({ force: force && !!state.lastRefresh, selected });
    if (!viaFleet) {
      const targets = (selected ? activeClusters() : clusters()).filter((c) => {
        const cl = state.clients.get(c.id);
        return force || !cl || cl.state === 'online' || cl.state === 'unknown' || cl.canTryNow;
      });
      // Bounded fan-out (limit 6, see fleet.js) rather than every cluster's thirteen calls
      // landing on the core at once — see SPEC.md, "Measured problem": that was ~1,540
      // simultaneous requests on a 120-cluster fleet.
      await runBounded(targets, (c) => fetchOverviewDirect(c.id), { limit: 6 });
    }
    await refreshRequestLoad();
    state.lastRefresh = Date.now();
    state.nextRefreshAt = state.lastRefresh + (fleetMode() ? FLEET_FALLBACK_MS : state.defaults.refreshIntervalSec * 1000);
  } finally {
    state.refreshing = false;
    bus.emit('refreshing', false);
    // The timer's sweep (no `force`) is the app's own doing; Refresh, the `r` key, Retry and
    // the actions that follow a trust decision all pass `force` and are a person's.
    bus.emit('refreshed', { byPerson: !!force });
  }
  updateBadge();
  publishPopupSummary();
}

async function refreshAllFleet({ force, selected }) {
  const targets = selected ? activeClusters() : clusters();
  if (force) {
    const ids = targets.filter((c) => fleetKnows(c.id)).map((c) => c.id);
    const r = await refreshFleet({ clusterIds: ids, datasets: backgroundNames() });
    // The one cluster's health, waited for as it lands (maxAgeSec 0: not the answer this page was
    // handed a few seconds ago) — unless the core read it within its minimum gap, which it then
    // hands back as it is. What is on screen is then the newest reading there is, its age true.
    if (r && r.ok && ids.length === 1) await fetchFleetDataset(ids[0], 'health', { maxAgeSec: 0 });
  }
  const res = await syncFleet({ full: !fleet.seq });
  if (!res || !res.ok) {
    // An older core that does not know the message, or one that stopped its poller:
    // the direct path, for the rest of this page's life.
    if (res && NO_CACHE_KINDS.has(res.kind)) { fleet.mode = 'direct'; return false; }
    return true;   // e.g. a network blip: what is on screen stays, labelled with its age
  }
  if (res.running === false) { fleet.mode = 'direct'; return false; }
  // Clusters the core does not hold — in this config but never primed to it — are asked
  // directly, as before, rather than shown as unknown forever.
  const rest = targets.filter((c) => !fleetKnows(c.id));
  if (rest.length) await runBounded(rest, (c) => fetchOverviewDirect(c.id), { limit: 6 });
  return true;
}

export function startAutoRefresh() {
  stopAutoRefresh();
  if (fleetMode()) {
    // Told, not polling: the core says what changed (SSE in the browser, a 5 s local poll
    // on the desktop) and FLEET_STATE {since} fetches only that. The 60 s timer is the
    // fallback for a stream that died without saying so — a proxy that drops idle
    // connections, a laptop that slept.
    fleet.unsub = subscribe(onFleetEvent);
    state.nextRefreshAt = Date.now() + FLEET_FALLBACK_MS;
    state.timer = setInterval(() => {
      if (Date.now() < state.nextRefreshAt) return;
      state.nextRefreshAt = Date.now() + FLEET_FALLBACK_MS;
      pushedSync();
    }, 1000);
  } else {
    state.nextRefreshAt = Date.now() + state.defaults.refreshIntervalSec * 1000;
    state.timer = setInterval(() => {
      // Decided after the timer started (the first refresh found the cache): switch over.
      if (fleetMode()) { startAutoRefresh(); return; }
      if (!state.autoRefresh) { state.nextRefreshAt = Date.now() + state.defaults.refreshIntervalSec * 1000; return; }
      if (document.hidden) return;
      if (Date.now() >= state.nextRefreshAt) refreshAll();
    }, 1000);
  }
  state.tick = setInterval(() => bus.emit('tick'), 1000);
}
export function stopAutoRefresh() {
  if (state.timer) clearInterval(state.timer);
  if (state.tick) clearInterval(state.tick);
  state.timer = state.tick = null;
  if (fleet.unsub) { fleet.unsub(); fleet.unsub = null; }
  if (fleet.pushTimer) { clearTimeout(fleet.pushTimer); fleet.pushTimer = null; }
}

/**
 * Nodes and shards, tasks, thread pools and pending cluster tasks — what the Nodes &
 * shards page reads, kept in state.shards so a pushed update reaches the page.
 *
 * `{rows, error, tasks, pools, pending, at}`: `rows` null with `error` when the shard table
 * could not be read (unknown, not "no shards"); the other three null when theirs could not.
 */
export async function fetchShards(id, { force = false } = {}) {
  if (fleetMode() && fleetKnows(id)) {
    const r = await fetchFleetDataset(id, 'shards', { maxAgeSec: force ? 0 : undefined });
    if (r && r.ok) {
      const got = state.shards.get(id);
      if (got) return got;
      const e = r.entry || {};
      // `pending`: nothing went wrong, the core simply has not finished; it pushes the
      // table when it lands, so the page waits rather than asking again.
      const out = { rows: null, tasks: null, pools: null, pending: !e.error && !r.paused, at: 0,
        paused: r.paused || null,
        error: (e.error && e.error.message) || (r.paused && pausedLine(r.paused))
          || (r.timedOut ? notInYet('The shard table')
                         : 'the shard table has not been fetched yet') };
      state.shards.set(id, out);
      return out;
    }
    if (r && !FALL_BACK_KINDS.has(r.kind)) {
      const out = { rows: null, error: r.message || r.kind, tasks: null, pools: null, pending: null, at: 0 };
      state.shards.set(id, out);
      return out;
    }
  }
  const cl = state.clients.get(id);
  if (!cl) return null;
  const since = readingWindow(cl);
  const out = { rows: null, error: null, tasks: null, pools: null, pending: null, at: Date.now() };
  try { out.rows = await cl.shardsAll(); } catch (e) { out.error = e.message || String(e); }
  // What the cluster is busy doing. Separate from the shard read so one failing does not
  // take the other with it — an old cluster without _cat/tasks should still list shards.
  const [tasks, pools, pending] = await Promise.all([
    cl.tasks().catch(() => null), cl.threadPools().catch(() => null), cl.pendingTasks().catch(() => null),
  ]);
  Object.assign(out, { tasks, pools, pending: pending && pending.tasks });
  out.at = since();
  state.shards.set(id, out);
  stampFetch(id, 'shards', out.at);
  bus.emit('data', id);
  return out;
}

/**
 * After this app changed something on a cluster: make sure the page shows it.
 *
 * With the fleet cache nothing is needed for a write the core recognises — it queues the
 * datasets a write changes (a snapshot → snapshots and policies; an index → indices,
 * shards, health) 3 s after it succeeds, and the answer arrives like any other change.
 * `coreCovers: false` is for a write whose effect the core does not map (running an SLM
 * policy writes to `_slm` but creates a snapshot): one REFRESH, 3 s later, instead.
 * Without the cache, the one delayed re-read the pages used to schedule for themselves.
 */
export function expectChange(clusterId, what = 'snapshots', { coreCovers = true } = {}) {
  if (fleetMode()) {
    if (coreCovers) return;
    setTimeout(() => {
      refreshFleet({ clusterIds: [clusterId], datasets: moduleDatasets(what) }).catch(() => {});
    }, 3000);
    return;
  }
  setTimeout(() => {
    if (what === 'snapshots') fetchSnapshotsDirect(clusterId).catch(() => {});
    else if (what === 'indices') fetchIndices(clusterId, '*').catch(() => {});
    else fetchOverviewDirect(clusterId).catch(() => {});
  }, 3500);
}

/* ------------------------------ the fleet cache ------------------------------- *
 * The core polls every cluster itself and keeps what it found (crates/elasticpro-core/src/
 * fleet, docs/HANDBOOK.md "Fleet cache — the message contract"). A page reads that, so
 * two hundred browser tabs are still one poller's load on each cluster. Everything below
 * turns the core's entries into exactly the {ok, value, error} pairs buildClusterData
 * already took from a direct fetch — one place computes the figures, whichever way the
 * bodies arrived.
 */

/** The answers each dataset carries, by the names buildClusterData reads them under. */
export const FLEET_KEYS = {
  health: ['root', 'health'],
  nodes: ['nodes', 'alloc'],
  ilm_errors: ['ilmErr'],
  policies: ['repos', 'slm', 'slmStatus', 'ilm', 'ilmPolicies', 'repoPaths', 'clusterSettings'],
  ilm_assign: ['ilmOfIndices'],
  snapshot_status: ['status'],
};
/** What FLEET_STATE sends without `include` — until its own catalogue says otherwise. */
const BACKGROUND = ['health', 'nodes', 'ilm_errors', 'policies', 'ilm_assign', 'snapshots', 'snapshot_status'];
const ON_DEMAND = new Set(['snapshots_full', 'indices', 'shards']);
/**
 * Whether the running policy fetches a dataset only while a page looks at it. The core's
 * catalogue says (`effectiveClass`, from policy.json's mode); until it has answered, the
 * shipped classes stand.
 */
export function isOnDemand(dataset) {
  const d = fleet.catalogue.find((x) => x.dataset === dataset);
  if (d && d.effectiveClass) return d.effectiveClass === 'onDemand';
  return ON_DEMAND.has(dataset);
}
/** The request policy as FLEET_STATE last reported it: {mode, pausedAll, pausedSince, pausedUntil, pausedBy}, or null. */
export function fleetPolicy() { return fleet.policy; }
/**
 * The core's minimum gap between two reads of the same thing, as it runs (FLEET_STATE `minGapSec`,
 * Config › Requests "Duplicate requests"; 30–600 s). It holds a page's own reads too: asked again
 * inside it, the core hands back the reading it holds. When the policy is not known yet the
 * shipped default is assumed, never none. One definition: Nodes & shards' tick and the rate
 * readings (core/node-rates.js) read it.
 */
export function minGapMs(policy = fleet.policy) {
  const s = Number(policy && policy.minGapSec);
  return (Number.isFinite(s) && s > 0 ? s : GAP.def) * 1000;
}
/** Answers that mean "this core has no fleet cache for that": ask the cluster directly. */
const FALL_BACK_KINDS = new Set(['fleet_off', 'not_found', 'bad_message', 'bad_request', 'worker_error']);
/** …of which these say the core has none at all (an older core, a stopped poller). A
 *  network blip ('worker_error') is not one of them: it must not end the cache for good. */
const NO_CACHE_KINDS = new Set(['fleet_off', 'bad_message']);
/** How often the page reads FLEET_STATE {since} when nothing has told it to. */
export const FLEET_FALLBACK_MS = 60 * 1000;

export const fleet = {
  mode: null,              // null (not asked yet) | 'fleet' | 'direct'
  seq: 0,                  // the core's seq at the last FLEET_STATE; `since` for the next
  epoch: null,             // which run of the core that seq belongs to (FLEET_STATE.epoch)
  skew: 0,                 // core clock minus ours, so "fetched 2 min ago" is about the core's 2 min
  catalogue: [],
  ids: null,               // the clusters the core holds for this caller (null: not known yet)
  onDemand: new Set(),     // on-demand datasets this tab has asked for, kept current by FLEET_STATE
  policy: null,            // {mode, pausedAll, pausedUntil, …} from FLEET_STATE — the core's request policy, in brief
  raw: new Map(),          // clusterId → {reach, datasets: {name: entry}}, as the core sent them
  unsub: null, pushTimer: null, syncing: null, again: null, lastAnnounce: 0, announceTimer: null, lastPushSync: 0,
};

export function fleetMode() { return fleet.mode === 'fleet'; }

/** For tests, and for a core that turned out not to have the cache after all. */
export function setFleetMode(mode) {
  fleet.mode = mode;
  if (mode !== 'fleet') { fleet.seq = 0; fleet.epoch = null; fleet.ids = null; fleet.raw.clear(); fleet.onDemand.clear(); }
}

/** Whether the core holds this cluster (true until it has said which ones it holds). */
function fleetKnows(id) { return !fleet.ids || fleet.ids.has(id); }

/**
 * The datasets a plain refresh (the button, `r`, Retry, a trust action) asks for, and the
 * FLEET_STATE default. `snapshot_status` is left out unless the running policy fetches it on
 * its own (`effectiveClass: 'background'`): under Client basis and Hybrid only the Snapshots
 * page asks for it (moduleDatasets), so a refresh elsewhere does not send a request the page
 * does not show. Keep in step with `refresh_msg` in fleet/mod.rs.
 */
export const POLICY_ONLY = new Set(['snapshot_status']);
function backgroundNames() {
  const cat = fleet.catalogue || [];
  const bg = cat.filter((c) => c.class === 'background').map((c) => c.dataset);
  const names = bg.length ? bg : BACKGROUND;
  return names.filter((d) => {
    if (!POLICY_ONLY.has(d)) return true;
    const entry = cat.find((c) => c.dataset === d);
    return !!(entry && entry.effectiveClass === 'background');
  });
}

/** A core timestamp as ours. */
const local = (ts) => (ts ? Number(ts) - fleet.skew : 0);

async function detectFleet() {
  if (fleet.mode) return fleet.mode;
  // A snapshot file is not live, and no server: nothing to ask.
  if (state.mode !== 'live') return 'direct';
  let st = null;
  try { st = await workerStatus(); } catch (_) { /* no core answering: direct */ }
  fleet.mode = st && st.ok && st.fleetCache === true ? 'fleet' : 'direct';
  return fleet.mode;
}

/** An Error the way EsClient.json() throws one, so a caller cannot tell the two apart. */
function answerError(a) {
  const e = new Error((a && a.message) || (a && a.status ? `HTTP ${a.status}` : 'no answer'));
  e.res = a;
  return e;
}

/** "Requests are paused…": an Error a page shows as it is, with the pause on it. */
function pausedError(p) {
  const e = new Error(pausedLine(p));
  e.paused = p;
  return e;
}

/** Why a dataset has no value: never fetched, or its last fetch never reached the cluster. */
function entryError(entry, dataset) {
  const err = entry && entry.error;
  const res = err
    ? { ok: false, ...err }
    : { ok: false, kind: 'unknown', message: `${dataset} has not been fetched yet` };
  const e = new Error(res.message || res.kind || 'unknown');
  e.res = res;
  return e;
}

/** One answer from an entry's `data` as a settled() pair. */
export function answerToPair(a) {
  return a && a.ok ? { ok: true, value: a.json } : { ok: false, error: answerError(a) };
}

/**
 * The raw pairs buildClusterData takes, from one cluster's entries.
 *
 * Unknown is not zero, in three ways:
 *   * a dataset never fetched gives `{ok: false, unknown: true}` — not an empty value;
 *   * one whose last fetch failed keeps its LAST GOOD answers, marked `stale: 'error'`,
 *     rather than going blank — the freshness line names their age;
 *   * except `health`, whose failure is the fact that the cluster is not answering: its
 *     last good body would make a cluster that is down read as up. The answers fail with
 *     the error, and buildClusterData keeps the rest of what it knew from `prev` as always.
 * `restored` (read back from the core's disk at start-up) is used, marked `stale: 'restored'`.
 */
export function fleetPairs(cs, { lastGood = false } = {}) {
  const out = {};
  const ds = (cs && cs.datasets) || {};
  for (const [name, keys] of Object.entries(FLEET_KEYS)) {
    const e = ds[name];
    // `lastGood` (heldAlerts only): health's last good body too — the cluster as it was when
    // it last answered, which is what a held alert is about and never what is shown as now.
    const usable = !!(e && e.data && e.status !== 'never' && !(name === 'health' && e.status === 'error' && !lastGood));
    for (const k of keys) {
      const a = usable ? e.data[k] : null;
      // A failed health check is a known fact (the cluster did not answer); anything else
      // without a value is not known.
      if (!a) { out[k] = { ok: false, unknown: !(name === 'health' && e && e.status === 'error'), error: entryError(e, name) }; continue; }
      const p = answerToPair(a);
      if (e.status !== 'ok') p.stale = e.status;
      out[k] = p;
    }
  }
  return out;
}

/**
 * Parsed listings per entry object. A verbose listing is every snapshot's every index name
 * run through the index-name pattern, and the cluster's data is rebuilt whenever any of
 * its datasets changes — health every few seconds — so on a fleet this re-parsed hundreds
 * of thousands of names a minute to arrive at the same rows. The core sends a new entry
 * object whenever the listing changes, so the entry itself is the key.
 */
const listingCache = new WeakMap();
/** One repository's listing from a snapshot dataset entry, or null when it has none. */
function listingOf(entry, repo, reSrc) {
  if (!entry || typeof entry !== 'object') return null;
  let byRepo = listingCache.get(entry);
  if (!byRepo) { byRepo = new Map(); listingCache.set(entry, byRepo); }
  const k = `${repo}\u0000${reSrc || ''}`;
  if (!byRepo.has(k)) byRepo.set(k, parseListing(entry, repo, reSrc));
  const got = byRepo.get(k);
  // `at` in our clock, which moves with the measured skew; the rows do not.
  return got ? { ...got, at: local(entry.fetchedAt) } : null;
}

function parseListing(entry, repo, reSrc) {
  if (!entry || !entry.data || entry.status === 'never') return null;
  const a = (entry.data.byRepo || {})[repo];
  if (!a) return null;
  const at = local(entry.fetchedAt);
  if (!a.ok || a.repoError) return { error: a.repoError || a.message || `HTTP ${a.status}`, at };
  const verbose = a.source === 'verbose';
  const rows = verbose ? snapshotRowsVerbose(a.json, reSrc) : snapshotRowsCat(a.json);
  // _cat has no size limit: it is the whole list. The verbose one is the newest LISTING_SIZE.
  return { rows, at, source: verbose ? 'verbose' : 'cat', totals: verbose ? totalsOf(a) : { whole: true } };
}

const COVERAGE = ['indexNames', 'failedIndices', 'coverFrom', 'coverTo', 'coverDays', 'datedIndices', 'missingDays', 'leftDays', 'days'];

/**
 * One repository's rows from the two listings the core keeps: `snapshots` (_cat, every
 * 30 min, no index names) and `snapshots_full` (verbose, on demand).
 *
 * The NEWER of the two decides which snapshots exist and their status — a snapshot taken
 * since the verbose listing was read must still count, and one deleted since must not. The
 * other lends only index names, and only to the same snapshot id, since what a finished
 * snapshot holds does not change. A row neither can name the indices of keeps
 * `indexNames: null`, which every reader treats as unknown, never as "holds nothing".
 *
 * What can be restored follows the NEWER status: a snapshot read verbosely while it was
 * running lends its names only, and its days are worked out again.
 *
 * @returns {{rows, at, source: 'cat'|'verbose'|'mixed', totals} | {error, at} | null} null = unknown.
 */
export function mergeSnapshotListings(cat, full, reSrc) {
  const good = [cat, full].filter((l) => l && l.rows);
  if (!good.length) {
    const bad = [cat, full].filter((l) => l && l.error).sort((a, b) => b.at - a.at)[0];
    return bad || null;
  }
  let rows, at, totals;
  if (good.length === 1) ({ rows, at, totals } = good[0]);
  else {
    const [newer, other] = full.at >= cat.at ? [full, cat] : [cat, full];
    const byId = new Map(other.rows.map((r) => [r.id, r]));
    ({ at, totals } = newer);
    rows = newer.rows.map((r) => {
      if (r.indexNames != null) return r;
      const o = byId.get(r.id);
      if (!o || o.indexNames == null) return r;
      const lent = {};
      for (const k of COVERAGE) lent[k] = o[k];
      const row = { ...r, ...lent };
      if (String(o.status || '').toUpperCase() === String(r.status || '').toUpperCase()) return row;
      row.failedIndices = Number(r.failed) === 0 ? [] : null;
      return { ...row, ...restorableDays(row, reSrc) };
    });
  }
  const named = rows.filter((r) => r.indexNames != null).length;
  const source = !rows.length ? good[good.length - 1].source
    : named === rows.length ? 'verbose' : named ? 'mixed' : 'cat';
  return { rows, at, source, totals: totals || null };
}

/** d.snapshots from the two snapshot datasets, per repository in d.repos. */
function applySnapshotEntries(d, cur, reSrc) {
  const cat = cur.datasets.snapshots, full = cur.datasets.snapshots_full;
  const snaps = {}, source = {}, totals = {};
  for (const repo of d.repos || []) {
    const m = mergeSnapshotListings(listingOf(cat, repo.name, reSrc), listingOf(full, repo.name, reSrc), reSrc);
    // Not listed yet, or not readable: left out, so it reads as unknown rather than as "no snapshots".
    if (!m) continue;
    if (m.error) { repo.error = m.error; continue; }
    snaps[repo.name] = m.rows;
    source[repo.name] = m.source;
    totals[repo.name] = m.totals;
    repo.error = null;
  }
  d.snapshots = snaps;
  d.snapshotsSource = source;
  d.snapshotTotals = totals;
}

/** Per-dataset status, for the freshness lines: the entry minus its bodies, in our clock. */
function datasetMeta(cur) {
  const out = {};
  for (const [name, e] of Object.entries(cur.datasets)) {
    out[name] = { status: e.status, fetchedAt: local(e.fetchedAt), attemptedAt: local(e.attemptedAt),
      nextDue: local(e.nextDue), staleAfterMs: e.staleAfterMs, error: e.error || null };
  }
  return out;
}

/**
 * The EsClient's connection state, from what the core found rather than from a request
 * this page made — the banners and the credential prompt read it.
 */
function applyReach(cl, cur) {
  if (!cl) return;
  const r = cur.reach;
  const h = cur.datasets.health;
  const before = cl.lastError;
  if (h && h.data && h.status !== 'error') {
    const a = [h.data.root, h.data.health].find((x) => x && x.ok) || h.data.root || h.data.health;
    if (a) cl._track(a);
    if (a && a.ok) cl.lastOkAt = local(h.fetchedAt);
  } else if (h && h.status === 'error' && h.error) {
    cl._track({ ok: false, ...h.error });
  }
  if (r) {
    if (r.state === 'unreachable') {
      if (cl.state === 'online' || cl.state === 'unknown') cl.state = 'offline';
      if (r.lastError) cl.lastError = { ok: false, ...r.lastError };
    } else if (r.state === 'unknown' && (!h || h.status === 'never')) {
      cl.state = 'unknown';
    }
    cl.failures = r.failures || 0;
    if (r.nextProbeAt) cl.nextRetryAt = local(r.nextProbeAt);
  }
  // The core's error names the kind; the certificate or host key a banner offers to trust
  // comes only with a request's own answer. Keep a richer copy of the same error.
  if (before && cl.lastError && before.kind === cl.lastError.kind
      && (before.cert || before.hostKey || before.tunnel) && !(cl.lastError.cert || cl.lastError.hostKey)) {
    cl.lastError = before;
  }
  // …and ask for one, once per outage, when it is a trust decision the banner must offer.
  const needs = cl.state === 'tls_error' || cl.state === 'tunnel_error';
  const le = cl.lastError || {};
  const outage = (r && r.since) || (h && h.attemptedAt) || 0;
  if (needs && !(le.cert || le.hostKey || le.tunnel) && cl._enrichedFor !== outage && typeof cl.request === 'function') {
    cl._enrichedFor = outage;
    cl.request('GET', '/').then(() => bus.emit('data', cl.c.id)).catch(() => {});
  }
}

/**
 * Take one cluster's part of a FLEET_STATE (or CLUSTER_DATASET) answer into state.
 *
 * `clusterState` is `{reach?, datasets: {name: entry}}`, possibly partial (FLEET_STATE with
 * `since` sends only what changed); it is merged over what this cluster already had.
 */
export function applyFleetEntry(id, clusterState) {
  if (!clusterState) return null;
  const cur = fleet.raw.get(id) || { reach: null, datasets: {} };
  if (clusterState.reach) cur.reach = clusterState.reach;
  const changed = Object.keys(clusterState.datasets || {});
  for (const n of changed) cur.datasets[n] = clusterState.datasets[n];
  fleet.raw.set(id, cur);

  const cl = state.clients.get(id);
  const reSrc = cl && cl.c ? cl.c.indexNameRegex : undefined;
  const prev = state.data.get(id) || {};
  const rebuild = !state.data.has(id) || changed.some((n) => n in FLEET_KEYS);
  let d = prev;
  if (rebuild) {
    const raw = fleetPairs(cur);
    raw.updatedAt = local(cur.datasets.health && cur.datasets.health.fetchedAt) || undefined;
    d = buildClusterData(id, prev, raw);
    d.fromZabbix = null;
    // Never checked is not "unreachable": the overview says loading, and no alert is raised
    // about a cluster nobody has asked yet.
    const he = cur.datasets.health;
    d.healthUnknown = !he || he.status === 'never';
    if (d.healthUnknown) { d.updatedAt = 0; d.reachable = false; }
  }
  if (rebuild || changed.includes('snapshots') || changed.includes('snapshots_full')) {
    applySnapshotEntries(d, cur, reSrc);
  }
  d.datasets = datasetMeta(cur);
  d.reach = cur.reach ? { ...cur.reach, since: local(cur.reach.since), nextProbeAt: local(cur.reach.nextProbeAt) } : null;
  state.data.set(id, d);

  // Fetch stamps in our clock. `data` is the OLDEST of the datasets the overview is built
  // from, so the page never calls a figure fresher than the stalest one beside it.
  const bgAt = Object.keys(FLEET_KEYS).map((n) => cur.datasets[n] && local(cur.datasets[n].fetchedAt)).filter(Boolean);
  if (bgAt.length) state.fetchedAt[`${id}:data`] = Math.min(...bgAt);
  for (const n of changed) {
    const e = cur.datasets[n];
    if (e && e.fetchedAt) state.fetchedAt[`${id}:${n}`] = local(e.fetchedAt);
  }

  const ie = cur.datasets.indices;
  if (changed.includes('indices') && ie && ie.data && ie.data.indices && ie.data.indices.ok) {
    const rows = Array.isArray(ie.data.indices.json) ? ie.data.indices.json : [];
    state.indices.set(id, rows.map((r) => parseIndexName(r.index, reSrc, r)));
    bus.emit('indices', id);
  }
  const se = cur.datasets.shards;
  if (changed.includes('shards') && se && se.data) {
    const a = se.data;
    const val = (k) => (a[k] && a[k].ok ? a[k].json : null);
    state.shards.set(id, {
      rows: a.shards && a.shards.ok ? a.shards.json : null,
      error: a.shards && !a.shards.ok ? (a.shards.message || `HTTP ${a.shards.status}`)
        : !a.shards ? 'the shard table was not in the answer' : null,
      tasks: val('tasks'), pools: val('threadPools'), pending: (val('pendingTasks') || {}).tasks || null,
      at: local(se.fetchedAt), status: se.status,
    });
  }
  applyReach(cl, cur);
  bus.emit('data', id);
  return d;
}

/** The part of the brief policy the emergency stop is: whether it holds, since and until when. */
function pauseSig(p) { return p ? [!!p.pausedAll, p.pausedSince || 0, p.pausedUntil || 0] : null; }

/**
 * What every FLEET_STATE answer says about the core rather than about a cluster: its clock,
 * its catalogue and its request policy. One place, because two readers of FLEET_STATE (the
 * full sync and readDatasetOnce's side read) each kept their own copy, and the second one
 * learned of the catalogue but never of the policy.
 */
function applyFleetMeta(res) {
  if (typeof res.now === 'number') fleet.skew = res.now - Date.now();
  if (Array.isArray(res.catalogue) && res.catalogue.length) fleet.catalogue = res.catalogue;
  if (res.policy && typeof res.policy === 'object') {
    const was = JSON.stringify(pauseSig(fleet.policy));
    fleet.policy = res.policy;
    // A stop begun, ended or lifted, here or by anybody: the top bar and the open page say so now.
    if (JSON.stringify(pauseSig(fleet.policy)) !== was) bus.emit('pause-changed');
  }
  followZabbixList(res.zabbixList);
}

/**
 * Whether the Zabbix cluster list could be read, as every FLEET_STATE says it (0.3.110): the
 * Clusters page's notice follows the sync both ways while the page is open — it appears when the
 * sync starts failing and goes when it works again, with the same clusters as before. Read
 * through the one definition (config.js zabbixListProblem) and compared as that, so a sync that
 * worked again (a new `lastSync`, same answer) redraws nothing. An answer without it (an older
 * core) leaves what setConfig read alone.
 */
function followZabbixList(z) {
  if (!z || typeof z !== 'object' || state.mode !== 'live') return;
  const next = zabbixListProblem({ ok: true, ...z });
  if (JSON.stringify(next) === JSON.stringify(state.zabbixList)) return;
  state.zabbixList = next;
  bus.emit('data');
}

/** A whole FLEET_STATE answer. */
export function applyFleetState(res) {
  if (!res || !res.ok) return;
  applyFleetMeta(res);
  if (Array.isArray(res.clusterIds)) {
    fleet.ids = new Set(res.clusterIds);
    if (res.full) for (const id of [...fleet.raw.keys()]) if (!fleet.ids.has(id)) fleet.raw.delete(id);
  }
  for (const [id, cs] of Object.entries(res.clusters || {})) applyFleetEntry(id, cs);
  if (typeof res.seq === 'number') fleet.seq = res.full ? res.seq : Math.max(fleet.seq, res.seq);
  if (res.epoch) fleet.epoch = res.epoch;
  if (Array.isArray(res.clusterIds)) followZabbix(res.clusterIds);
}

/**
 * The Zabbix clusters on this page are read once, when the config loads. The core re-reads
 * Zabbix every five minutes and its poller picks a new host up at once — so FLEET_STATE
 * names a cluster added in Zabbix (or by Cluster Management) long before this page would.
 * When it does, or stops naming one this page still shows, the list is re-read the same
 * way the Config page's "Sync now" does. Once per difference (see zabbixDrift): an id the
 * Zabbix list cannot explain is left alone rather than re-asked on every read.
 */
const zbxFollow = { tried: '', busy: false };
function followZabbix(ids) {
  if (state.mode !== 'live' || !state.config || zbxFollow.busy) return;
  const sig = zabbixDrift(ids, state.config);
  if (!sig || sig === zbxFollow.tried) return;
  zbxFollow.tried = sig;
  zbxFollow.busy = true;
  // Not inside the FLEET_STATE being applied: setConfig asks the core again.
  setTimeout(async () => {
    try {
      await setConfig(state.config, state.handle);
      await pushedSync({ full: true });
    } catch (e) {
      console.error(e);
    } finally {
      zbxFollow.busy = false;
    }
  }, 0);
}

/**
 * CLUSTER_DATASET, applied. Returns the answer; `fleet_off` switches this page to direct.
 * The same question already in flight is shared, not asked twice — pages re-check what
 * they are missing on every data event, and each ask can wait up to 20 s in the core.
 */
const inflight = new Map();
/**
 * Held requests at once. A CLUSTER_DATASET with `wait` stays open until the cluster
 * answers (up to 20 s); the browser has six connections to the core and the event stream
 * holds one, so more than a couple of these left nothing for a click or a tab switch.
 */
const waitSlots = limiter(2);
/**
 * How long a page waits for a cluster before it says so (0.3.44): 10 s, not the core's 20.
 * What the core already holds is shown at once whatever its age; this bounds only the wait
 * for a cluster nothing is held for yet. The fetch goes on, and its answer lands as a push.
 */
export const PAGE_WAIT_SEC = 10;
const notInYet = (what) => `${what} did not arrive within ${PAGE_WAIT_SEC} s \u2014 ElasticPro keeps asking, and it appears here as soon as the cluster answers`;
/**
 * The last answer per question, for a caller that is not forcing a fetch. Pages re-check
 * what they are missing on every redraw; a cluster whose answer was "not fetched yet" (it
 * is unreachable, or the core is still on it) was asked again on each one, for as long as
 * the page stayed open.
 */
const recentAnswers = new Map();
const RECENT_MS = 10000;
function fetchFleetDataset(id, dataset, { maxAgeSec } = {}) {
  const key = `${id}\u0000${dataset}\u0000${maxAgeSec ?? ''}`;
  if (inflight.has(key)) return inflight.get(key);
  const recent = maxAgeSec === 0 ? null : recentAnswers.get(key);
  if (recent && Date.now() - recent.at < RECENT_MS) {
    // …with the entry as it is NOW: a push may have delivered it since.
    const cur = fleet.raw.get(id);
    const entry = (cur && cur.datasets[dataset]) || recent.r.entry;
    return Promise.resolve({ ...recent.r, entry, reach: (cur && cur.reach) || recent.r.reach });
  }
  const p = waitSlots(() => askFleetDataset(id, dataset, { maxAgeSec }))
    .then((r) => { if (r && r.ok) recentAnswers.set(key, { at: Date.now(), r }); return r; })
    .finally(() => inflight.delete(key));
  inflight.set(key, p);
  return p;
}

/**
 * One CLUSTER_DATASET, asked now and applied — no sharing with an ask in flight, no
 * recent-answer shortcut. Exported for "Read all (one at a time)" (lib/read-all.js), which
 * is a person asking for each dataset in turn and must see each answer land.
 */
export async function askFleetDataset(id, dataset, { maxAgeSec } = {}) {
  if (isOnDemand(dataset)) fleet.onDemand.add(dataset);
  const r = await clusterDataset(id, dataset, { wait: PAGE_WAIT_SEC, maxAgeSec });
  if (!r || !r.ok) {
    if (r && r.kind === 'fleet_off') fleet.mode = 'direct';
    return r || { ok: false, kind: 'worker_error' };
  }
  applyFleetEntry(id, { reach: r.reach, datasets: { [dataset]: r.entry } });
  return r;
}

/**
 * One dataset for many clusters, without a request per cluster.
 *
 * Reads what the core already holds for it (once per tab: after that FLEET_STATE {since}
 * carries it, since it is now in fleet.onDemand), then asks the core in ONE REFRESH to
 * fetch it for the clusters that have none or an old one (lib/demand.js decides which).
 * Nothing waits for the clusters: their answers arrive as pushes, and each page redraws
 * as they land, showing the ones not in yet as unknown rather than as empty.
 *
 * Returns false when there is no fleet cache (the caller then asks the clusters itself),
 * true otherwise. `force` is a Refresh press: fetch even what is fresh.
 */
const demandAsked = new Map();
const datasetRead = new Map();
export async function demandDataset(ids, dataset, { force = false, maxAgeMs = null } = {}) {
  if ((await detectFleet()) !== 'fleet') return false;
  const known = (ids || []).filter(fleetKnows);
  if (!known.length) return true;
  if (isOnDemand(dataset)) fleet.onDemand.add(dataset);
  if (!datasetRead.has(dataset)) {
    datasetRead.set(dataset, readDatasetOnce(dataset).catch(() => { datasetRead.delete(dataset); }));
  }
  await datasetRead.get(dataset);
  if (!fleetMode()) return false;
  const cat = (fleet.catalogue || []).find((c) => c.dataset === dataset);
  const now = Date.now();
  const due = clustersToAsk(known.map((id) => {
    const cur = fleet.raw.get(id);
    const e = cur && cur.datasets[dataset];
    return {
      id, reach: cur && cur.reach, askedAt: demandAsked.get(`${id}\u0000${dataset}`),
      entry: e ? { status: e.status, fetchedAt: local(e.fetchedAt), attemptedAt: local(e.attemptedAt) } : null,
    };
  }), { now, force, intervalMs: maxAgeMs || (cat && cat.intervalSec ? cat.intervalSec * 1000 : 0) });
  if (!due.length) return true;
  for (const id of due) demandAsked.set(`${id}\u0000${dataset}`, now);
  const r = await refreshFleet({ clusterIds: due, datasets: [dataset] });
  if (r && !r.ok && NO_CACHE_KINDS.has(r.kind)) { fleet.mode = 'direct'; return false; }
  return true;
}

/**
 * What a Play display shows, said to the core once a minute: every cluster on the wall and
 * every dataset its slides read, as Play-watched (`REFRESH {watcher: 'play'}`). The core keeps
 * each coming at the request policy's Play pace (Config › Requests › While Play runs) and
 * fetches at once only what it never has; the answers arrive as pushes like any other. Unlike
 * demandDataset it decides nothing by age here: the pace is the core's, one definition.
 *
 * Returns false when there is no fleet cache (the caller then asks the clusters itself).
 */
export async function watchForPlay(ids, datasets) {
  if ((await detectFleet()) !== 'fleet') return false;
  const known = (ids || []).filter(fleetKnows);
  if (!known.length || !datasets || !datasets.length) return true;
  for (const ds of datasets) {
    if (isOnDemand(ds)) fleet.onDemand.add(ds);
    if (!datasetRead.has(ds)) datasetRead.set(ds, readDatasetOnce(ds).catch(() => { datasetRead.delete(ds); }));
  }
  await Promise.all(datasets.map((ds) => datasetRead.get(ds)));
  if (!fleetMode()) return false;
  const r = await refreshFleet({ clusterIds: known, datasets, watcher: 'play' });
  if (r && !r.ok && NO_CACHE_KINDS.has(r.kind)) { fleet.mode = 'direct'; return false; }
  return true;
}

/**
 * Whether the running request policy fetches nothing on its own (Client basis, the
 * shipped one): the core goes to a cluster only when a page asks. Under it a page that
 * simply reads what the core holds opens onto a fleet nothing was ever fetched for.
 * False until the core has said which policy it runs.
 */
export function fetchesOnlyOnAsk() {
  const p = fleet.policy;
  return fleetMode() && !!p && (p.resolvedMode || p.mode) === 'on-demand';
}

/**
 * What a page does on opening under such a policy: asks the core, in one message per
 * dataset, for the datasets it shows — for the clusters that have none or an old one
 * (demandDataset decides which, and does not ask twice in a row). The answers arrive as
 * pushes and the page redraws as they land, the ones not in yet shown as unknown.
 *
 * A no-op under every other policy: the core is already keeping those fresh, and a fleet
 * that chose `hybrid` chose reading the rest to be a decision (the page's coverage bar).
 * Returns whether it asked.
 */
/**
 * A page that must not show old figures (the Clusters list, 0.3.80: health and nodes at most
 * `maxAgeMs` old while it is open), in every request mode — not only Client basis: the clusters
 * on screen whose reading is older are asked for again (REFRESH), each at most every 30 s.
 */
export async function keepFresh(ids, datasets, maxAgeMs) {
  if (!ids || !ids.length) return false;
  for (const ds of datasets) await demandDataset(ids, ds, { maxAgeMs }).catch(() => false);
  return true;
}

export async function askForPage(ids, datasets, { force = false } = {}) {
  if (!fetchesOnlyOnAsk() || !ids || !ids.length) return false;
  for (const ds of datasets) await demandDataset(ids, ds, { force }).catch(() => false);
  return true;
}

/**
 * What the core holds for one dataset, every cluster, applied — without moving `seq`: this
 * is a side read, and the next FLEET_STATE {since} must still hear everything else that
 * changed since the last one.
 */
async function readDatasetOnce(dataset) {
  const res = await fleetState({ include: [dataset] });
  if (!res || !res.ok) {
    if (res && NO_CACHE_KINDS.has(res.kind)) fleet.mode = 'direct';
    throw new Error((res && res.message) || 'FLEET_STATE failed');
  }
  applyFleetMeta(res);
  for (const [id, cs] of Object.entries(res.clusters || {})) {
    const e = cs && cs.datasets && cs.datasets[dataset];
    if (!e) continue;
    // Only when it is news: an entry this tab already holds at the same seq changes nothing.
    const cur = fleet.raw.get(id);
    const had = cur && cur.datasets[dataset];
    if (had && had.seq === e.seq && had.status === e.status) continue;
    applyFleetEntry(id, { datasets: { [dataset]: e } });
  }
}

/**
 * FLEET_STATE, applied: `since` the last one unless `full`. Calls that arrive while one
 * is in flight collapse into one more after it, so a burst of pushes is two reads.
 */
export function syncFleet({ full = false } = {}) {
  if (fleet.syncing) {
    fleet.again = full || fleet.again === 'full' ? 'full' : 'since';
    return fleet.syncing;
  }
  const run = async () => {
    const include = fleet.onDemand.size ? [...new Set([...backgroundNames(), ...fleet.onDemand])] : undefined;
    const res = await fleetState({ since: full ? undefined : fleet.seq || undefined, include });
    if (!res || !res.ok) return res || { ok: false, kind: 'worker_error' };
    // A core that restarted counts from zero again; `since` our old number would hear
    // nothing ever again. Start over. The epoch says so directly — a restarted core that
    // has already counted past our number would slip through the seq check alone.
    const restarted = !!(res.epoch && fleet.epoch && res.epoch !== fleet.epoch);
    if (!res.full && (restarted || (typeof res.seq === 'number' && res.seq < fleet.seq))) {
      fleet.seq = 0;
      fleet.again = 'full';
      return res;
    }
    applyFleetState(res);
    return res;
  };
  fleet.syncing = run().finally(() => {
    fleet.syncing = null;
    const again = fleet.again;
    fleet.again = null;
    if (again) syncFleet({ full: again === 'full' });
  });
  return fleet.syncing;
}

/** What the core pushed. Batched: a burst of dataset events becomes one FLEET_STATE. */
function onFleetEvent(ev) {
  if (!ev) return;
  if (ev.type === 'resync') { pushedSync({ full: true }); return; }
  if (fleet.pushTimer) return;
  // While a refresh streams in, the core announces several changes a second; reading them
  // four times a second bought nothing the page can show faster than it redraws. The first
  // change after a quiet spell is still read within a quarter of a second.
  const busy = Date.now() - fleet.lastPushSync < 2000;
  fleet.pushTimer = setTimeout(() => { fleet.pushTimer = null; fleet.lastPushSync = Date.now(); pushedSync(); },
    ev.type === 'poll' ? 0 : busy ? 1000 : 250);
}

async function pushedSync({ full = false } = {}) {
  if (!fleetMode()) return;
  const res = await syncFleet({ full });
  if (!res || !res.ok) return;
  state.lastRefresh = Date.now();
  state.nextRefreshAt = state.lastRefresh + FLEET_FALLBACK_MS;
  // The desktop asks every 5 s and is usually told "nothing": no redraw for that.
  if (!res.full && !Object.keys(res.clusters || {}).length) return;
  // `refreshed` redraws the shell and announces new alerts. Pushes can arrive every
  // second on a large fleet; once every five is plenty for a toast, and the page itself
  // is already redrawn by the (coalesced) data events.
  const since = Date.now() - fleet.lastAnnounce;
  if (since >= 5000) announceRefreshed();
  else if (!fleet.announceTimer) fleet.announceTimer = setTimeout(announceRefreshed, 5000 - since);
}

function announceRefreshed() {
  if (fleet.announceTimer) { clearTimeout(fleet.announceTimer); fleet.announceTimer = null; }
  fleet.lastAnnounce = Date.now();
  // Not something a person asked for: the page body waits for idle (onRefreshed, quiet-ui.js).
  bus.emit('refreshed', { byPerson: false });
  updateBadge();
  publishPopupSummary();
}

/**
 * One dataset's freshness for lib/freshness.js: when, and — with the fleet cache — its
 * status, its own staleness threshold and the cluster's reach. `dataset` is a fleet name
 * (`health`, `indices`, `shards`, `snapshots`, …); on the direct path it falls back to the
 * page's own stamp for the same thing.
 */
export function datasetFreshness(clusterId, dataset) {
  const cur = fleet.raw.get(clusterId);
  const e = cur && cur.datasets[dataset];
  if (!fleetMode() || !e) {
    const legacy = dataset === 'indices' || dataset === 'shards' ? dataset : 'data';
    return { ts: fetchedAt(clusterId, legacy) };
  }
  const r = cur.reach;
  return {
    ts: local(e.fetchedAt), status: e.status, staleAfterMs: e.staleAfterMs, error: e.error || null,
    reach: r ? { ...r, since: local(r.since) } : null,
  };
}

/**
 * How much of what a fleet page shows has actually been read, and how old it is.
 *
 * Under the hybrid and on-demand policies the poller no longer reads most datasets by
 * itself, so a fleet page can open onto clusters whose data was never fetched. This says
 * so — built from datasetFreshness() alone, so "stale" here is the same test the freshness
 * line beside each figure uses (the dataset's own staleAfterMs).
 *
 * Each cluster lands in exactly one bucket, so the counts add up to `clusters`:
 *   unreachable  the core cannot reach it, or a dataset's last fetch failed
 *   never        some dataset was never fetched — unknown, not empty
 *   stale        all fetched, at least one older than its threshold
 *   read         every dataset fetched (or restored from cache) and within its threshold
 * `oldestMs` is the age of the oldest dataset that HAS been fetched, across every cluster
 * (a never-read one has no age and is counted under `never` instead); null when nothing
 * has been fetched at all.
 */
export function coverage(clusterIds, datasets, now = Date.now()) {
  const names = new Map(clusters().map((c) => [c.id, c.name]));
  const out = { clusters: 0, read: 0, never: 0, stale: 0, unreachable: 0, oldestMs: null, perCluster: [] };
  for (const id of clusterIds || []) {
    let never = false, stale = false, bad = false, oldest = null;
    const cur = fleet.raw.get(id);
    for (const ds of datasets || []) {
      // With the fleet cache, a dataset the core has sent nothing for was never read here —
      // datasetFreshness would fall back to the page's own stamp, which for `data` is the
      // age of OTHER datasets and would count this one as read.
      if (fleetMode() && !(cur && cur.datasets[ds])) {
        never = true;
        if (cur && cur.reach && cur.reach.state === 'unreachable') bad = true;
        continue;
      }
      const f = datasetFreshness(id, ds);
      if (f.reach && f.reach.state === 'unreachable') bad = true;
      if (f.status === 'error') bad = true;
      if (f.status === 'never' || !f.ts) { never = true; continue; }
      const age = Math.max(0, now - f.ts);
      if (oldest === null || age > oldest) oldest = age;
      if (isStale(f.ts, now, f.staleAfterMs)) stale = true;
    }
    const status = bad ? 'unreachable' : never ? 'never' : stale ? 'stale' : 'read';
    out.clusters++;
    out[status]++;
    if (oldest !== null && (out.oldestMs === null || oldest > out.oldestMs)) out.oldestMs = oldest;
    out.perCluster.push({ id, name: names.get(id) || id, status, oldestMs: oldest });
  }
  return out;
}

/* ---------------------------------- alerts ----------------------------------- */

/**
 * Everything currently wrong across the fleet.
 *
 * Each alert carries a `key` that identifies the PROBLEM rather than its current value —
 * `<cluster>:disk`, not "disk 87.3%". An acknowledgement is stored against that key, so
 * it survives the number moving and only disappears when the problem itself clears.
 */
/**
 * The last log-delay measurement per cluster: `summarise()` of its devices, and when.
 *
 * Published by whoever measured — the Log delay page when a person runs it, the scraper
 * on its own schedule — because measuring is one aggregation per cluster and alerts()
 * runs on every refresh. A measurement older than DELAY_ALERT_HOURS says nothing about now
 * and raises nothing. The server's own scheduled runs are read beside it (delayReading).
 */
const delaySummaries = new Map();
const DELAY_ALERT_HOURS = 2;

export function setDelaySummary(clusterId, summary, at = Date.now()) {
  if (summary) delaySummaries.set(clusterId, { summary, at });
  else delaySummaries.delete(clusterId);
  bus.emit('data');
}

export function delaySummaryFor(clusterId) { return delaySummaries.get(clusterId) || null; }

/**
 * The log-delay reading the cluster's alert rests on now (delayReading below): `{summary, at, server}`,
 * or null when nothing measured it lately. One definition for the alert, Play's Fleet card and
 * whether Play has been watching it (play/opened.js).
 */
export function delayReadingOf(clusterId, now = Date.now()) { return delayReading(clusterId, now); }

/**
 * What the log-delay alert rests on: the newest of the browser's measurement and the server's last
 * run (delay-levels.js serverRunOf) — an older one never replaces it, even once the newest is too
 * old to say anything. `{summary, at, server, levels, failed}`, or null: nothing measured, or the
 * newest is out of date. A server run by log types stands over a newer measurement without them. A measurement of ours is good DELAY_ALERT_HOURS; a run of the server's until the next
 * one is due and the core's grace is over, and not once the core itself calls it stale.
 */
function delayReading(clusterId, now) {
  const mine = delaySummaries.get(clusterId);
  const run = state.mode === 'snapshot' ? null : serverRunOf(clusterId);
  const ours = DELAY_ALERT_HOURS * 3600 * 1000;
  const over = !!run && (run.stale || now >= (run.goodUntil === null ? run.at + ours : run.goodUntil));
  // Play measures a device by its newest document only: on a cluster measured by log types that cannot
  // tell part delayed from late or on time, so it does not replace a run of the server's that does.
  const coarse = !!run && run.typed && !run.failed && !over && !!mine && !mine.summary.logTypes;
  if (run && (!mine || run.at > mine.at || coarse)) {
    if (over) return null;
    return { summary: run.summary, at: run.at, server: true, levels: run.levels, failed: run.failed };
  }
  return mine && now - mine.at < ours ? { summary: mine.summary, at: mine.at, server: false, levels: levelsOf(clusterId), failed: false } : null;
}

/**
 * alerts(), memoised for the places that ask on every redraw — the tab badge, the topbar,
 * the Clusters banner and its per-row counts. Recomputed when anything was emitted on the
 * bus since, when one of its inputs was replaced outright, and at least once a second
 * regardless, since some rules are about how long ago something happened. alerts() itself
 * always computes: anything that has just changed state by hand and asks gets the truth.
 */
export function cachedAlerts() {
  const now = Date.now();
  const deps = [state.config, state.defaults, state.data, state.indices, state.clients];
  if (alertsMemo.value && alertsMemo.forRev === alertsMemo.rev && now - alertsMemo.at < ALERTS_MEMO_MS
      && deps.every((d, i) => d === alertsMemo.deps[i])) {
    return [...alertsMemo.value];
  }
  const value = alerts();
  Object.assign(alertsMemo, { value, held: heldAlerts(now), forRev: alertsMemo.rev, at: now, deps });
  return [...value];
}

export function alerts() {
  const out = [];
  const add = (...a) => out.push(...a.filter(Boolean));
  const now = Date.now();
  for (const c of clusters()) {
    const d = state.data.get(c.id);
    const cl = state.clients.get(c.id);
    // Not read yet — no data at all, or the fleet cache has not checked it: nothing is known,
    // so nothing is raised. (No data used to read as unreachable, and every cluster paged as
    // down for the moments after sign-in.) A cluster that was tried and failed has data with
    // reachable:false, and is raised below.
    if (!d || d.healthUnknown) continue;
    if (!d || !d.reachable) {
      add({ key: `${c.id}:unreachable`, level: 'critical', cluster: c, title: `${c.name} unreachable`,
        detail: (cl && cl.lastError && cl.lastError.message) || 'No response', kind: cl && cl.state });
      // Its other rules are evaluated from cached data, and only ever held: heldAlerts().
      continue;
    }
    clusterAlerts(c, d, add, { now, live: true });
  }
  // Automations the operator wrote, from the last automation run. Computed there because
  // evaluating a rule can need a snapshot listing and this function is synchronous.
  for (const a of automationAlerts((id) => clusters().find((c) => c.id === id))) add(a);

  // Rules an admin switched off are removed here rather than never raised, so the code
  // above stays one description of what is true and the registry decides what is shown.
  // Then the tuning: one row per problem, and a stale reading says how old it is.
  return tuneAlerts(applySettings(out, loadAlertSettings(state.config && state.config.raw)), {
    ageOf: (id, ds) => {
      if (!fleetMode()) return null;
      const f = datasetFreshness(id, ds);
      return f && f.ts && f.staleAfterMs ? { ageMs: Date.now() - f.ts, staleAfterMs: f.staleAfterMs } : null;
    },
    ago: dur,
  });
}

/**
 * Every per-cluster rule, for one cluster, from its data `d`, as of `now`. The one
 * description of what is wrong with a cluster: alerts() calls it with what the cluster said
 * just now (`live`), heldAlerts() with what it said last, before it stopped answering.
 * Pushes through `add`; nothing here fetches.
 */
function clusterAlerts(c, d, add, { now = Date.now(), live = true } = {}) {
  // Devices shipping late, from the last measurement — ours or the server's (delayReading).
  const ds = delayReading(c.id, now);
  if (ds) {
    const by = ds.summary.by || {};
    const w = ds.summary.worst;
    const worst = w && w.delayMinutes !== null ? ` Worst: ${w.device}, ${w.delayLogType ? `log type ${w.delayLogType}, ` : ''}${Math.round(w.delayMinutes)} min behind${w.notMeasuredSince ? ` when last measured ${hmz(w.notMeasuredSince, now)}` : ''}.` : '';
    // The server's run says which: "as of last run 14:02 GMT+5:30"; a newer one that failed is said too.
    const asOf = ds.server ? `, as of last run ${hmz(ds.at, now)}${ds.failed ? ' (a newer run failed)' : ''}` : '';
    const lv = ds.levels || { delayFrom: 30, criticalOver: 60 };
    // Part delayed (0.3.90): only some of a device's log types late. Said beside the delayed ones, which
    // alone decide the level; on its own it is a warning. Nothing where log types were not measured.
    const partN = by.PART_DELAY || 0;
    const partTypes = (ds.summary.partLate || []).map((x) => x.logType);
    const part = partN ? ` · ${partN} part delayed${partTypes.length ? ` (log types: ${namesText(partTypes, 5)})` : ''}` : '';
    // Past the red line (classify's CRITICAL, over 60 min) is High, not critical: logs late
    // are searches seeing the past, not data lost (the owner's rule, 2026-11-01).
    if (by.CRITICAL) {
      add({ key: `${c.id}:log-delay`, level: 'high', cluster: c,
        title: `${c.name}: ${by.CRITICAL} device(s) shipping logs over ${lv.criticalOver} min late`,
        detail: `${by.CRITICAL} over ${lv.criticalOver} min, ${by.DELAYED || 0} ${lv.delayFrom}–${lv.criticalOver} min late, of ${ds.summary.devices}${part}${asOf}.${worst}` });
    } else if (by.DELAYED) {
      add({ key: `${c.id}:log-delay`, level: 'warning', cluster: c,
        title: `${c.name}: ${by.DELAYED} device(s) shipping logs late`,
        detail: `${by.DELAYED} delayed of ${ds.summary.devices}${part}${asOf}.${worst}` });
    } else if (partN) {
      const wt = ds.summary.worstLogType;
      add({ key: `${c.id}:log-delay`, level: 'warning', cluster: c,
        title: `${c.name}: ${partN} device(s) part delayed, the other log types on time`,
        detail: `0 delayed of ${ds.summary.devices}${part}${asOf}.${wt ? ` Worst log type: ${wt.logType} on ${wt.device}, ${Math.round(wt.delayMinutes)} min behind.` : worst}` });
    }
  }
  // The unassigned count is the one shard split's (cluster-detail.js shardAllocation); not reported is said.
  const alloc = shardAllocation(d.health);
  const unassignedText = alloc ? `${alloc.unassigned} unassigned shards` : 'unassigned shards not reported';
  if (d.health && d.health.status === 'red') add({ key: `${c.id}:health`, level: 'critical', cluster: c, title: `${c.name} health is RED`, detail: unassignedText });
  else if (d.health && d.health.status === 'yellow') add({ key: `${c.id}:health`, level: 'warning', cluster: c, title: `${c.name} health is YELLOW`, detail: unassignedText });
  const bal = diskBalance(d, d.clusterSettings);
  // The fullest data node decides (Elasticsearch acts on a node, not on the average); the
  // cluster's own figure only when it lists no node: core/nodes-shards.js clusterDiskPercent, the
  // same figure the Clusters list shows, colours and sorts by.
  const cd = clusterDiskPercent(d.disk);
  const fullest = cd.of === 'node' ? { name: cd.node, pct: cd.pct } : null;
  const diskAverage = d.disk && isFinite(d.disk.percent) ? d.disk.percent : NaN;
  const diskPct = cd.pct === null ? NaN : cd.pct;
  if (isFinite(diskPct)) {
    // With hysteresis (alert-tuning.js diskState / diskLevel): raised at the line, cleared two
    // points below it, so a disk at 84.9–85.0% does not open and close on every refresh.
    const lines = diskLines(state.defaults);
    const lvl = diskState(diskPct, lines, diskHeld.get(c.id) || null).level;
    // Only a live reading moves the hysteresis: a held evaluation reads it, never writes it.
    if (live) { if (lvl) diskHeld.set(c.id, lvl); else diskHeld.delete(c.id); }
    if (lvl) add({ key: `${c.id}:disk`, level: lvl, cluster: c, diskPercent: diskPct, diskNode: fullest ? fullest.name : null, diskAverage,
      title: `${c.name} disk ${diskPct.toFixed(1)}%${fullest ? ` on ${fullest.name}` : ''}`,
      detail: (diskPct >= lines[lvl] ? `At or above the ${lvl} line (${lines[lvl]}%)` : `Stays ${lvl} until it falls below ${lines[lvl] - DISK_HYSTERESIS}%`)
        + (fullest && bal.nodes.length > 1 && isFinite(diskAverage) ? `. Cluster average ${diskAverage.toFixed(1)}%` : '') });
  } else if (live) {
    diskHeld.delete(c.id);
  }
  // Log indices only, and only while ILM runs: the one definition (lifecycle-errors.js), the same the Clusters dot reads.
  const ilmE = ilmErrorsOf(d, c.logIndexPattern || d.logIndexPattern || state.defaults.logIndexPattern);
  if (ilmE.count) add({ key: `${c.id}:ilm`, level: 'warning', cluster: c, title: `${c.name}: ${ilmE.count} log index(es) in ILM error step`, detail: ilmE.names.slice(0, 3).join(', ') });
  // ULM on and SLM not expected (cluster-kind.js): no snapshot, SLM stopped and a stale
  // listing are this cluster's normal state. A policy that exists and fails still raises.
  const exempt = slmExempt(c);
  if (!exempt && d.slmStatus && d.slmStatus.operation_mode && d.slmStatus.operation_mode !== 'RUNNING') add({ key: `${c.id}:slm-mode`, level: 'warning', cluster: c, title: `${c.name}: SLM is ${d.slmStatus.operation_mode}`, detail: 'Snapshot lifecycle is not running' });
  // Disk balance across data nodes — only meaningful with more than one.
  if (bal.applicable && (bal.verdict === 'critical' || bal.verdict === 'required' || bal.verdict === 'watch')) {
    const act = primaryAction(bal);
    add({ key: `${c.id}:disk-balance`,
      // Past a node's flood stage, critical; past its high watermark, high: at the default
      // watermarks (95 / 90) the same lines as the disk rule's.
      level: bal.verdict === 'critical' ? 'critical' : (bal.causes || []).includes('high') ? 'high' : 'warning',
      cluster: c, balanceCauses: bal.causes || [],
      title: `${c.name}: ${balanceHeadline(bal)}`,
      // One suggestion, named — an alert that only states a problem leaves the reader
      // to work out the next step for themselves.
      detail: bal.reasons[0] + (act ? `  Suggested: ${act.title} (${act.method} ${act.path}).` : '') });
  }

  // JVM heap, per node, from the same node rows the node table reads — with hysteresis
  // (alert-tuning.js heapStep): raised after two readings in a row over 85 %, cleared below
  // 80 %. A reading is a new node list (each fetch parses a new one; a redraw does not), and
  // only a live one moves the rule: a held evaluation reads it, never writes it. A node whose
  // heap was not read is left out, never counted as 0.
  {
    const rows = (d.nodes || []).map((n) => ({ name: n.name, pct: Number(n['heap.percent']) })).filter((n) => n.name);
    let seen = heapHeld.get(c.id);
    if (live && (!seen || seen.reading !== d.nodes)) {
      const prev = seen ? seen.nodes : new Map();
      seen = { reading: d.nodes, nodes: new Map(rows.map((n) => [n.name, heapStep(prev.get(n.name) || null, n.pct)])) };
      heapHeld.set(c.id, seen);
    }
    const hot = rows.filter((n) => Number.isFinite(n.pct) && seen && seen.nodes.get(n.name) && seen.nodes.get(n.name).raised)
      .sort((a, b) => b.pct - a.pct);
    if (hot.length) {
      add({ key: `${c.id}:heap`, level: 'high', cluster: c, heapNodes: hot,
        title: `${c.name}: JVM heap above ${HEAP_HIGH_PERCENT}% on ${hot.length === 1 ? hot[0].name : `${hot.length} nodes`}`,
        detail: hot.slice(0, 3).map((n) => `${n.name} ${Math.round(n.pct)}%`).join(', ')
          + (hot.length > 3 ? ` and ${hot.length - 3} more` : '') });
    }
  }

  // Field-volume spikes, when the Indices page has run an analysis for this cluster.
  for (const sp of spikesFor(c.id)) {
    add({ key: `${c.id}:volume:${sp.field}:${sp.term}`, level: 'warning', cluster: c,
      title: `${c.name}: ${sp.field} "${sp.term}" volume up ${Math.round(sp.changePct)}%`,
      detail: `${sp.latest.docs.toLocaleString()} documents on ${sp.latestDay} against a ` +
              `${Math.round(sp.baseline).toLocaleString()} average over the previous ${sp.baselineDays} days` });
  }
  // Who holds the master role, and whether it just changed hands.
  if (d.master === null && d.nodes && d.nodes.length) {
    add({ key: `${c.id}:no-master`, level: 'critical', cluster: c,
      title: `${c.name}: no master node`,
      detail: `${d.nodes.length} node(s) answered but none holds the master role. The cluster `
            + 'cannot accept changes to its state until one is elected.' });
  } else if (d.masterChangedAt && now - d.masterChangedAt < MASTER_ALERT_HOURS * 3600 * 1000) {
    // A routine re-election on a cluster that is green again is worth knowing, not paging
    // over: critical only while the cluster is not green.
    add({ key: `${c.id}:master-changed:${d.masterChangedFrom}->${d.master}`,
      level: d.health && d.health.status === 'green' ? 'warning' : 'critical', cluster: c,
      title: `${c.name}: master moved from ${d.masterChangedFrom} to ${d.master}`,
      detail: `Elected ${ago(d.masterChangedAt)}. The previous master left, was cut off or was `
            + 'restarted; anything else that went wrong around then probably started there.' });
  }

  // The disk itself getting bigger or smaller.
  if (d.capacity && d.capacity.changedAt
      && now - d.capacity.changedAt < CAPACITY_ALERT_HOURS * 3600 * 1000) {
    const from = d.capacity.changedFrom, to = d.capacity.total;
    const grew = to > from;
    add({
      key: `${c.id}:capacity:${from}->${to}`,
      level: grew ? 'warning' : 'critical',
      cluster: c,
      title: grew
        ? `${c.name}: disk capacity grew to ${bytesish(to)}`
        : `${c.name}: disk capacity FELL to ${bytesish(to)}`,
      detail: grew
        ? `Was ${bytesish(from)}, now ${bytesish(to)} — ${bytesish(to - from)} added ${ago(d.capacity.changedAt)}. `
          + 'The total disk the nodes report; why it changed is not measured.'
        : `Was ${bytesish(from)}, now ${bytesish(to)} — ${bytesish(from - to)} gone ${ago(d.capacity.changedAt)}. `
          + 'The node count is unchanged. This is the total disk the nodes report; why it changed is not measured.',
    });
  }

  // Shard data the nodes report that the index list does not hold. The gap is measured; its cause is not.
  {
    const acct = diskAccounting(d, state.indices.get(c.id));
    if (acct.material) {
      const dang = danglingFor(c.id);
      const named = dang && dang.indices && dang.indices.length
        ? ` ${dang.indices.length} dangling index(es): ${dang.indices.slice(0, 3).map((x) => x.index_name).join(', ')}.`
        : '';
      add({ key: `${c.id}:disk-unaccounted`, level: 'warning', cluster: c,
        title: `${c.name}: ${bytesish(acct.gap)} of shard data is not in the index list`,
        detail: `Nodes report ${bytesish(acct.held)} of shard data; the index list (hidden indices not listed, closed indices without a size) `
              + `totals ${bytesish(acct.accounted)}. This does not measure dangling or orphaned data.${named}` });
    }
  }

  // Snapshots, per repository, over the last five runs and no further back.
  //
  // A repository that has been running for a year holds hundreds of snapshots, and
  // whether the one from March failed says nothing about whether backups work today.
  // Five is enough to tell a bad night from a broken schedule, and short enough that
  // the answer is about now.
  //
  // Per repository rather than per cluster: two repositories are two different places
  // the data is being written to, and one of them failing while the other succeeds is
  // exactly the case a merged view hides.
  for (const repo of d.repos || []) {
    // A repository whose listing has not been read yet is unknown — "no snapshots" would
    // be a guess presented as a finding.
    if (!repo.error && !Array.isArray((d.snapshots || {})[repo.name])) continue;
    add(...snapshotAlertsFor(c, repo, ((d.snapshots || {})[repo.name]) || [], now).filter((a) => !exempt || !EXEMPT_REPO.test(a.key)));
  }

  (d.slm || []).forEach((p) => {
    const lf = p.last_failure, ls = p.last_success;
    const repo = (p.policy && p.policy.repository) || null;   // so a failing repository is raised once (alert-tuning.js)
    // High: one failed run is a backup to retry today; the repository rule says when backups are broken.
    if (lf && (!ls || lf.time > ls.time)) add({ key: `${c.id}:slm-fail:${p.id}`, level: 'high', cluster: c, repo, title: `${c.name}/${p.id}: last SLM run failed`, detail: String(lf.details || '').slice(0, 160) });
    const staleMs = state.defaults.snapshotStaleHours * 3600 * 1000;
    if (!exempt && ls && now - ls.time > staleMs) add({ key: `${c.id}:slm-stale:${p.id}`, level: 'warning', cluster: c, repo, title: `${c.name}/${p.id}: no successful snapshot recently`, detail: `Last success ${snapDay(ls.time)}` });
  });
}

/** The heap rule's state per cluster: the node list it last stepped on, and each node's {streak, raised}. */
const heapHeld = new Map();

/* ------------------------------ held, from cached data ------------------------------ */

/**
 * Without the fleet cache: a down cluster's data as it was when it last answered
 * (fetchOverviewDirect), as a copy that shares nothing the page goes on writing to. With
 * the fleet cache, the core's cache is the record and this stays empty — or holds an entry
 * from a moment the page fell back to direct fetches, which is dropped once the cluster
 * is not down (heldAlerts).
 */
const lastReachable = new Map();
/** Per down cluster: the data rebuilt from the cache, until one of its readings changes. */
const heldMemo = new Map();

/** Whether this cluster reads as down now: tried, and not answering (what raises its unreachable alert). */
function isDown(id) {
  const d = state.data.get(id);
  return !!d && !d.healthUnknown && !d.reachable;
}

/**
 * `d` frozen for the held list. A refresh builds the next state.data entry over it — a skipped
 * repositories call keeps the same `repos` objects, and the snapshot listing then writes the
 * outage's error and an empty listing into them and into `snapshots` — so the copy has its own
 * repository objects and its own listing per repository.
 */
export function frozenCopy(d) {
  return {
    ...d,
    repos: (d.repos || []).map((r) => ({ ...r })),
    snapshots: Object.fromEntries(Object.entries(d.snapshots || {}).map(([k, v]) => [k, Array.isArray(v) ? [...v] : v])),
  };
}

/** When the index list this page holds for a cluster was read: the on-demand `indices` reading. */
function indicesAt(id) {
  return Array.isArray(state.indices.get(id)) ? fetchedAt(id, 'indices') : 0;
}

/**
 * A down cluster's newest cached data — `{d, at: {dataset: ms}}` — or null when there is none.
 * Nothing is fetched. With the fleet cache: its entries, which keep the last good answer and
 * its fetchedAt when a fetch fails, health included (fleetPairs lastGood), built by the same
 * buildClusterData as the live view. Without it: the last data this page read while the
 * cluster answered, all of it as of that read. Either way the index list is dated by its own
 * read (`indices`), which may be much older.
 */
function heldSource(id) {
  const cur = fleetMode() ? fleet.raw.get(id) : null;
  if (cur) {
    const at = {};
    for (const n of HELD_DATASETS) {
      const e = cur.datasets[n];
      if (e && e.data && e.status !== 'never' && e.fetchedAt) at[n] = local(e.fetchedAt);
    }
    if (!Object.keys(at).length) return null;
    if (indicesAt(id)) at.indices = indicesAt(id);
    const cl = state.clients.get(id);
    const reSrc = cl && cl.c ? cl.c.indexNameRegex : undefined;
    const sig = `${HELD_DATASETS.map((n) => at[n] || 0).join(',')}|${reSrc || ''}`;
    const memo = heldMemo.get(id);
    if (memo && memo.sig === sig) return { ...memo, at };
    const raw = fleetPairs(cur, { lastGood: true });
    raw.updatedAt = at.health || undefined;
    const prev = state.data.get(id) || {};
    const d = buildClusterData(id, prev, raw);
    // Its own repository objects: the snapshot listing writes `error` onto them.
    d.repos = (d.repos || []).map((r) => ({ ...r }));
    d.logIndexPattern = prev.logIndexPattern;
    applySnapshotEntries(d, cur, reSrc);
    const out = { d, at, sig };
    heldMemo.set(id, out);
    return out;
  }
  const d = lastReachable.get(id);
  const t = d && Number(d.updatedAt);
  if (!t) return null;
  const at = Object.fromEntries(HELD_DATASETS.map((n) => [n, t]));
  if (indicesAt(id)) at.indices = indicesAt(id);
  return { d, at };
}

/** The cached data a held alert on this cluster was computed from — only while it is down. */
export function heldDataFor(id) {
  if (!isDown(id)) return null;
  const m = heldMemo.get(id);
  return m ? m.d : lastReachable.get(id) || null;
}

/**
 * Every rule, evaluated for each cluster that cannot be reached, from its newest cached data
 * (heldSource) — what was wrong with it when it was last read. Each alert carries `asOf` and
 * `cached: true`; mergedAlerts holds them under the cluster's unreachable line, so none is
 * ever open, counted, announced or sent to Zabbix. A rule whose data is unknown or older
 * than HELD_MAX_AGE_MS (alert-held.js) says nothing. Not part of alerts(), which stays
 * "what is true now" for every reader that takes it raw (the Zabbix scraper among them).
 */
export function heldAlerts(now = Date.now()) {
  const settings = loadAlertSettings(state.config && state.config.raw);
  const out = [];
  // Held only behind an unreachable line: with that rule switched off there is no line.
  if (isEnabled(settings, 'unreachable')) {
    for (const c of clusters()) {
      if (!isDown(c.id)) continue;
      const src = heldSource(c.id);
      const when = src && evaluatedAt(src.at);
      if (!when || now - when > HELD_MAX_AGE_MS) continue;
      const raised = [];
      clusterAlerts(c, src.d, (...a) => raised.push(...a.filter(Boolean)), { now: when, live: false });
      const ds = delayReading(c.id, when);
      out.push(...stampHeld(raised, { at: src.at, delayAt: ds ? ds.at : null, now }));
    }
  }
  // Bounded: an entry only for a configured cluster that is down now. One that answers again —
  // by whichever path, the fleet cache included — keeps nothing frozen.
  const configured = new Set(clusters().map((c) => c.id));
  for (const m of [heldMemo, lastReachable]) {
    for (const id of [...m.keys()]) if (!configured.has(id) || !isDown(id)) m.delete(id);
  }
  // Tuned like the live list (one row per problem), without the staleness note: `asOf` says it.
  return tuneAlerts(applySettings(out, settings), {});
}

/** The repository rules an SLM-exempt cluster does not raise: none, and not recent. Failing still does. */
const EXEMPT_REPO = /:repo:.*:(none|stale)$/;

/** The disk rule's last level per cluster, for its hysteresis. */
const diskHeld = new Map();
/**
 * The level the disk rule holds a cluster at (its hysteresis), or null: read-only, for the
 * Clusters list, so a row coloured from the same figure shows the level its open alert has.
 */
export const diskHeldLevel = (id) => diskHeld.get(id) || null;

/**
 * Open alerts — neither acknowledged nor silenced — and their counts by level. The one
 * definition every count on screen uses: the Clusters summary, the nav badge, the top bar
 * and the per-cluster column. The Alerts page lists acknowledged ones too, separately.
 */
export function openAlertsNow() { return mergedAlerts().filter(isOpen); }
export function openAlertCounts() { return alertCounts(openAlertsNow()); }

/**
 * Alerts as the Alerts page shows them: repeats of one rule on one cluster merged into one
 * (core/alert-groups.js), each with its state — open, acknowledged, silenced or, for a cluster
 * that cannot be reached, held (holdUnreachable: listed, never counted). The one list
 * behind every count: the Alerts page, the tab badge, the top bar and the Clusters summary
 * all read it, so "open" is one definition and one number.
 *
 * Memoised on what can change it: the alert list itself, the bus (data, acknowledgements,
 * silences — see alertsMemo.rev), and the acknowledgement store.
 */
const mergedMemo = { alerts: null, rev: -1, acks: -1, at: 0, value: [] };
function mergeContext(now) {
  return {
    now,
    // A held alert's items (disk per node, ILM per index) come from the data it was raised from.
    data: (id) => heldDataFor(id) || state.data.get(id) || null,
    defaults: state.defaults,
    ackFor, isAcked, silenced: (a) => alertSilenced(a),
    startOf: (k) => alertHistory.startOf(k),
    itemFirstSeen: (k, id) => alertHistory.itemFirstSeen(k, id),
    approxStart: (k) => alertHistory.approxStart(k),
  };
}
/**
 * `fresh` computes from alerts() itself rather than the memo — for the caller that must see
 * a change made by hand a moment ago (the notifier, which compares one pass with the next).
 */
export function mergedAlerts({ fresh = false } = {}) {
  const now = Date.now();
  if (fresh) return holdUnreachable(mergeAlerts([...alerts(), ...heldAlerts(now)], mergeContext(now)));
  const raw = [...cachedAlerts(), ...alertsMemo.held];
  const same = alertsMemo.value === mergedMemo.alerts && alertsMemo.rev === mergedMemo.rev
    && acksRev() === mergedMemo.acks && now - mergedMemo.at < ALERTS_MEMO_MS;
  if (same) return mergedMemo.value;
  const value = holdUnreachable(mergeAlerts(raw, mergeContext(now)));
  Object.assign(mergedMemo, { alerts: alertsMemo.value, rev: alertsMemo.rev, acks: acksRev(), at: now, value });
  return value;
}

/** Set by the silences store (core/silences.js) once it has loaded; nothing is silenced before. */
let alertSilenced = () => false;
export function setSilencePredicate(fn) { alertSilenced = typeof fn === 'function' ? fn : () => false; alertsMemo.rev++; bus.emit('data'); }

/**
 * Whether the size of the disk changed, and whether that change is believable.
 *
 * Separated out because the guard is the whole point and it is the part that has to be
 * right. `disk.total` is summed over the nodes present in _cat/allocation at this
 * instant, so a node restarting drops out of the table and capacity appears to collapse.
 * A change is therefore only believed when the node count is identical at both readings;
 * when nodes came or went, the new figure becomes the baseline silently. A rolling
 * restart must not page anybody.
 */
export function capacityChange(prev, total, nodeCount) {
  const prevTotal = prev && prev.total;
  const sameFleet = prev && prev.nodeCount === nodeCount;
  const changed = !!(sameFleet && prevTotal && total && prevTotal !== total);
  return {
    total,
    nodeCount,
    changedFrom: changed ? prevTotal : (prev && prev.changedFrom) || null,
    changedAt: changed ? Date.now() : (prev && prev.changedAt) || null,
  };
}

/** How long a master election stays worth an alert. */
export const MASTER_ALERT_HOURS = 24;

/** And how long a change in the size of the disk does. */
export const CAPACITY_ALERT_HOURS = 48;

/**
 * Shard data the nodes report that the index list does not hold.
 *
 * `_cat/allocation` reports what the shards on each node occupy (`disk.indices`); `_cat/indices`
 * reports the listed indices' sizes. The list leaves out hidden indices and gives closed ones no
 * size, so a gap is a difference between two readings — it does not measure dangling or orphaned
 * data, and the alert does not say so.
 *
 * Reported as unknown rather than zero when either figure is missing: a missing index
 * list would otherwise make the whole of allocation look unaccounted for.
 */
export const DISK_GAP_MIN_BYTES = 1024 ** 3;     // a gigabyte
export const DISK_GAP_MIN_RATIO = 0.05;          // and at least 5% of what ES holds

export function diskAccounting(d, indices) {
  const held = d && d.disk ? Number(d.disk.indicesBytes) || 0 : 0;
  if (!held || !Array.isArray(indices) || !indices.length) {
    return { known: false, held, accounted: 0, gap: 0, material: false };
  }
  const accounted = indices.reduce((sum, i) => sum + (Number(i.size) || 0), 0);
  const gap = held - accounted;
  const material = gap > DISK_GAP_MIN_BYTES && gap > held * DISK_GAP_MIN_RATIO;
  return { known: true, held, accounted, gap, material };
}

/** Dangling indices, per cluster (core/nodes-shards.js danglingAnswer, plus `at`) — read by the Nodes & shards page; null: not known. */
const dangling = new Map();
export function setDangling(clusterId, v) { dangling.set(clusterId, v); }
export function danglingFor(clusterId) { return dangling.get(clusterId) || null; }

/** Snapshot alerts look this far back, and no further. */
export const SNAPSHOT_WINDOW = 5;

const SNAP_BAD = new Set(['FAILED', 'PARTIAL']);
/** A snapshot's time in an alert's text: the browser's zone, as every other time on the page, and named. */
const snapDay = (ms) => (ms ? dtz(ms) : 'unknown');

/**
 * What the last five snapshots in one repository say about it.
 *
 * Returns the alerts for that repository — never more than one, because "it is failing"
 * and "it is stale" are the same problem seen twice and two rows for one repository is
 * how an alert list stops being read.
 *
 * When something is failing, the useful figure is not that it failed but since when. That
 * is the oldest run in the unbroken failing streak counting back from the newest: a repo
 * that failed last night and has failed every night since reads as one problem starting
 * then, not five. If the streak fills the whole window the start is older than we looked,
 * and the alert says so rather than naming the fifth-oldest run as the beginning.
 */
function snapshotAlertsFor(c, repo, all, now = Date.now()) {
  const key = `${c.id}:repo:${repo.name}`;
  if (repo.error) {
    return [{ key: `${key}:unreadable`, level: 'warning', cluster: c, repo: repo.name,
      title: `${c.name}/${repo.name}: repository could not be read`,
      detail: `${repo.error}. Snapshot coverage for this repository is unknown, not empty.` }];
  }

  const recent = all.slice(0, SNAPSHOT_WINDOW);   // fetchSnapshots sorts newest first
  if (!recent.length) {
    return [{ key: `${key}:none`, level: 'warning', cluster: c, repo: repo.name,
      title: `${c.name}/${repo.name}: no snapshots`,
      detail: 'The repository is registered but holds none.' }];
  }

  const latest = recent[0];
  const staleMs = state.defaults.snapshotStaleHours * 3600 * 1000;
  const isNew = now - latest.start <= staleMs;
  // Carried structurally as well as in the prose so the alerts table can show the date
  // and the new/old answer in their own column rather than making them be read out of a
  // sentence.
  const snapshot = {
    repo: repo.name, id: latest.id, at: latest.start,
    status: String(latest.status || '').toUpperCase(), isNew,
    windowChecked: recent.length, windowTotal: all.length,
  };

  let streak = 0;
  while (streak < recent.length && SNAP_BAD.has(String(recent[streak].status || '').toUpperCase())) streak++;

  if (streak) {
    const since = recent[streak - 1];
    const older = streak === recent.length && all.length > recent.length;
    // Critical when backups are actually broken: two or more runs in a row, at least one
    // of them FAILED. One bad night, or runs that only came back PARTIAL (some shards
    // missed, the rest saved), is a warning — worth a look, not a page.
    const failedInStreak = recent.slice(0, streak).some((x) => String(x.status || '').toUpperCase() === 'FAILED');
    return [{
      key: `${key}:failing`, level: streak >= 2 && failedInStreak ? 'critical' : 'warning', cluster: c, repo: repo.name, snapshot,
      failingSince: since.start,
      title: `${c.name}/${repo.name}: ${streak} of the last ${recent.length} snapshots failed`,
      detail: `Failing since ${snapDay(since.start)} (${since.id})`
            + `${older ? ' — or earlier; every run in the window failed' : ''}. `
            + `Newest ${latest.id} is ${snapshot.status} at ${snapDay(latest.start)}.`,
    }];
  }

  if (!isNew) {
    const bad = recent.filter((x) => SNAP_BAD.has(String(x.status || '').toUpperCase())).length;
    return [{
      key: `${key}:stale`, level: 'warning', cluster: c, repo: repo.name, snapshot,
      title: `${c.name}/${repo.name}: newest snapshot is not recent`,
      detail: `${latest.id} (${snapshot.status || 'state not reported'}) started ${snapDay(latest.start)}, which is older than the `
            + `${state.defaults.snapshotStaleHours}h this cluster allows. `
            + `${bad ? `${bad} of` : 'None of'} the last ${recent.length} run${recent.length === 1 ? '' : 's'} failed or came back partial.`,
    }];
  }
  return [];
}

/** Spikes the Indices page found for this cluster, if it has been asked to look. */
function spikesFor(clusterId) {
  try { return fieldVolumeSpikes().filter((s) => s.clusterId === clusterId); }
  catch (_) { return []; }
}

/**
 * Our own load on each cluster: requests sent in the last five minutes, per cluster.
 * Refreshed alongside the data so the number on screen is never older than the data
 * beside it. The core keeps the log; this is only the latest reading.
 */
export const requestLoad = { at: 0, windowSec: 300, clusters: {} };

export async function refreshRequestLoad() {
  try {
    const r = await requestStats();
    if (r && r.ok && r.requests) {
      requestLoad.at = Date.now();
      requestLoad.windowSec = r.requests.windowSec || 300;
      requestLoad.clusters = r.requests.clusters || {};
    }
  } catch (_) { /* the previous reading stands */ }
  return requestLoad;
}

export function requestsFor(clusterId) {
  return requestLoad.clusters[clusterId] || { last5m: 0, perMinute: 0, perSecond: 0 };
}

export function worstHealth() {
  let worst = 'grey';
  const rank = { grey: 0, green: 1, yellow: 2, red: 3 };
  for (const c of clusters()) {
    const d = state.data.get(c.id);
    const s = !d || d.healthUnknown ? 'grey' : !d.reachable ? 'red' : (d.health && d.health.status) || 'grey';
    if (rank[s] > rank[worst]) worst = s;
  }
  return worst;
}

function updateBadge() {
  const { total, critical: crit, high, warning: warn } = openAlertCounts();
  const w = worstHealth();
  const color = crit ? '#d03b3b' : high ? '#ff8c42' : warn ? '#f2c01e' : w === 'green' ? '#0ca30c' : '#64748b';
  setBadge(total ? String(total) : '', color,
    total ? `ElasticPro — ${crit} critical, ${high} high, ${warn} warning` : 'ElasticPro — all clusters healthy');
}

/** Small, credential-free summary so the toolbar popup can render instantly. */
function publishPopupSummary() {
  try {
    const rows = clusters().map((c) => {
      const d = state.data.get(c.id) || {};
      return {
        id: c.id, name: c.name, host: c.origin,
        status: !d.reachable ? 'offline' : (d.health && d.health.status) || 'grey',
        nodes: (d.health && d.health.number_of_nodes) || 0,
        diskPct: d.disk && isFinite(d.disk.percent) ? Math.round(d.disk.percent) : null,
        version: (d.info && d.info.version && d.info.version.number) || '',
      };
    });
    if (globalThis.chrome && chrome.storage && chrome.storage.session) chrome.storage.session.set({ summary: { at: Date.now(), rows, alerts: openAlertsNow().length } });
  } catch (_) { /* storage.session unavailable */ }
}

/**
 * Which JVM a cluster's nodes are running on.
 *
 * One definition because two screens want it: the fleet summary needs one line per
 * cluster, and a node listing needs the same words for the same thing. A cluster whose
 * nodes disagree is the interesting case — that is a half-finished upgrade, and it must
 * not be flattened to whichever node happened to answer first.
 *
 * Elasticsearch reports this only for nodes that answered. If none did, the answer is
 * "unknown", never a blank that reads as "none".
 *
 * @returns {{text: string, mixed: boolean, versions: string[], detail: string}}
 */
export function jvmSummary(nodes) {
  const seen = (nodes || [])
    .map((n) => String((n && n.jdk) || '').trim())
    .filter(Boolean);
  if (!seen.length) {
    return { text: 'unknown', mixed: false, versions: [], detail: 'no node reported a JVM version' };
  }
  const versions = [...new Set(seen)].sort();
  if (versions.length === 1) {
    return { text: versions[0], mixed: false, versions, detail: `every node runs JVM ${versions[0]}` };
  }
  const byVersion = versions.map((v) => `${v} (${seen.filter((x) => x === v).length})`);
  return {
    text: `mixed (${versions.length})`,
    mixed: true,
    versions,
    detail: `nodes disagree: ${byVersion.join(', ')}`,
  };
}
