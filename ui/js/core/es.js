/** Elasticsearch client. All network I/O is delegated to the Rust core: it owns the
 *  TLS decisions, the SSH tunnels and the read-only guard, so no page can route around them. */

import { bridge } from './transport.js';
import { setManaged } from './managed.js';
import { NOT_THE_CLUSTER } from './error-codes.js';
import { slmPolicyPath, snapshotsDeletePath } from './snapshot-admin.js';

const send = (msg, o) => bridge(msg, o);

/**
 * Who is asking, for the core's request log and the X-Opaque-Id it sends the cluster:
 * `page:<id>` while a page is open (app.js sets it on every navigation), or what a caller
 * names itself. A request can always say otherwise with `opts.origin`.
 */
let requestOrigin = 'page';
/**
 * The kinds of request a person types and sends as typed, by the `purpose` an ES message
 * carries: sent at once, never held by the duplicate-request gap nor answered from another's
 * reading. The core's list is GAP_EXEMPT in crates/elasticpro-core/src/fleet/policy.rs
 * (tools/unit holds them equal). Only the REST console: the Indices and Snapshots searches
 * match their term in the browser over listings read like any page's.
 */
export const REQUEST_PURPOSE = Object.freeze({ console: 'console' });
export function setRequestOrigin(origin) { requestOrigin = origin || 'page'; }
/** Who is asking right now: `page:<id>` of the page that is open. */
export function getRequestOrigin() { return requestOrigin; }

/**
 * While a person's Refresh is running, reads ask the cluster rather than the core's short
 * read cache (`maxAgeMs: 0`). A depth, not a flag, so overlapping refreshes do not end each
 * other's.
 */
let freshDepth = 0;
export async function withFreshReads(fn) {
  freshDepth++;
  try { return await fn(); } finally { freshDepth--; }
}

/** What the core sent recently and what is still in flight — the Request Centre's feed. */
export const requestLog = (params = {}) => send({ type: 'REQUEST_LOG', ...params });

/** ElasticPro's own health (docs/HEALTH.md): the core's and the worker's, never a cluster's. Admins only. */
export const systemHealth = () => send({ type: 'SYSTEM_HEALTH' });
/** The Jobs page's health lines, kept 7 days on the server (docs/HEALTH.md "History"). User and up. */
export const healthHistory = (range) => send({ type: 'HEALTH_HISTORY', range });

/** Every job, its state and a page of runs (docs/JOBS.md `JOBS_LIST {before?, limit?, jobId?}`). User and up. */
export const jobsList = (params = {}) => send({ type: 'JOBS_LIST', ...params });
/** One run's per-cluster parts and its own log lines (docs/JOBS.md `JOB_RUN_DETAIL {runId}`), read when its row opens. User and up. */
export const jobRunDetail = (runId) => send({ type: 'JOB_RUN_DETAIL', runId });
/** Searches running longer than `minMs` on the clusters the caller sees (docs/JOBS.md `SLOW_SEARCHES {minMs}`). User and up. */
export const slowSearches = (minMs) => send({ type: 'SLOW_SEARCHES', minMs });
/** What ElasticPro's requests cost each cluster per kind over the last day, and the slowest (docs/JOBS.md `REQUEST_COST`). Administrators only. */
export const requestCost = () => send({ type: 'REQUEST_COST' });
/** A job control (docs/JOBS.md "Controls": JOB_RUN, JOB_PAUSE, … JOB_SETTINGS_SET). Administrators only. */
export const jobControl = (type, params = {}) => send({ type, ...params });

export async function primeWorker(clusters, readOnly = true, jumpHosts = [], { persist = true, sharedAuthHeader = undefined, acceptAllCertificates = false, dropAnonymous = [] } = {}) {
  return send({
    type: 'PRIME',
    readOnly,
    persist,
    // Config → Defaults → Certificates = insecure. A core with its own config file reads
    // this from that file instead and ignores what a page says.
    acceptAllCertificates,
    // undefined leaves the core's as it is; '' clears it.
    ...(sharedAuthHeader !== undefined ? { sharedAuthHeader } : {}),
    // Clusters connected without a credential on purpose that an admin has just given one.
    ...(dropAnonymous.length ? { dropAnonymous } : {}),
    // null = "this page has no credential for it", which lets the core keep one it holds;
    // "" = "no credential, on purpose" (continue anonymously, or forget it), which clears.
    clusters: clusters.map((c) => ({ id: c.id, name: c.name, url: c.url, authHeader: (c.anonymous || c.clearCred) ? '' : c.authHeader,
                                     via: c.via || null, tls: c.tls || null,
                                     zabbixGroups: c.zabbixGroups || [],
                                     // The fleet poller builds the ILM-assignment request the
                                     // page used to (`/<logIndexPattern>/_settings…`), so it
                                     // needs the same input; without it the core reads "*".
                                     ...(c.logIndexPattern ? { logIndexPattern: c.logIndexPattern } : {}),
                                     // The log-delay fields: a display link may measure this
                                     // cluster with these and no others (auth.rs DelayShape).
                                     ...(c.timeField ? { timeField: c.timeField } : {}),
                                     ...(c.delayFields ? { delayFields: c.delayFields } : {}),
                                     ...(c.logTimeZone ? { logTimeZone: c.logTimeZone } : {}),
                                     // The collection switches (Edit cluster › Collection): the
                                     // poller and the jobs never ask what is switched off.
                                     ...(c.collection && Object.keys(c.collection).length ? { collection: c.collection } : {}) })),
    jumpHosts: jumpHosts.map((j) => ({ id: j.id, host: j.host, port: j.port, user: j.user, keyFile: j.keyFile || null })),
  });
}

/* ---- desktop-only messages ---- */
export const tunnels = () => send({ type: 'TUNNELS' });
export const trustCert = (host, sha256) => send({ type: 'TRUST_CERT', host, sha256 });
export const untrustCert = (host) => send({ type: 'UNTRUST_CERT', host });
export const trustHostKey = (jumpId, fingerprint) => send({ type: 'TRUST_HOSTKEY', jumpId, fingerprint });
export const untrustHostKey = (jumpId) => send({ type: 'UNTRUST_HOSTKEY', jumpId });
export const tunnelSecret = (jumpId, secret) => send({ type: 'TUNNEL_SECRET', jumpId, ...secret });
export const tunnelReconnect = (jumpId) => send({ type: 'TUNNEL_RECONNECT', jumpId });
export const listPins = () => send({ type: 'PINS' });
/** Requests this app sent to each cluster in the last five minutes — our load on it. */
export const requestStats = () => send({ type: 'REQUEST_STATS' });
/** REST console write unlock. Session-only in the core: never persisted, gone on restart. */
export const writeUnlock = (on) => send({ type: 'WRITE_UNLOCK', on: !!on });
/**
 * The scheduled log-delay measurement. Hosted only: every other edition answers
 * `supported: false`, because only the bridge daemon is still running when nobody is
 * looking at the app. Admin only, like everything that decides what this process does
 * on its own.
 */
export const delaySinkGet = () => send({ type: 'DELAY_SINK_GET' });
export const delaySinkSet = (config) => send({ type: 'DELAY_SINK_SET', config });
/** Run it now, at a moment a person chose. Same work the timer does. */
export const delaySinkRun = () => send({ type: 'DELAY_SINK_RUN' });

/**
 * Housekeeping: the core cleaning what it leaves behind (cache files, stale sessions, ...).
 * Admin only. GET is the status; RUN deletes now (or, with dryRun, only says what would go).
 */
export const housekeepingGet = () => send({ type: 'HOUSEKEEPING_GET' });
export const housekeepingRun = (dryRun = false) => send({ type: 'HOUSEKEEPING_RUN', dryRun: !!dryRun });

/**
 * The Zabbix connection (Config → Zabbix). Hosted and admin only. No answer ever carries
 * the API token or the sign-in secret — except ZABBIX_PAIR_BEGIN's pairing code, once.
 * docs/HANDBOOK.md, "Zabbix connection — the message contract".
 */
export const zabbixLinkGet = () => send({ type: 'ZABBIX_LINK_GET' });
export const zabbixLinkSet = (changes) => send({ type: 'ZABBIX_LINK_SET', ...changes });
export const zabbixLinkTest = () => send({ type: 'ZABBIX_LINK_TEST' });
export const zabbixPairBegin = (zabbixUrl, epUrl) => send({ type: 'ZABBIX_PAIR_BEGIN', zabbixUrl, epUrl });
export const zabbixUnpair = () => send({ type: 'ZABBIX_UNPAIR' });

export const vaultGet = (scope) => send({ type: 'VAULT_GET', scope });
export const vaultSet = (scope, value) => send({ type: 'VAULT_SET', scope, value });
export const vaultDel = (scope) => send({ type: 'VAULT_DEL', scope });

/* ---- the core's fleet cache (docs/HANDBOOK.md, "Fleet cache — the message contract") ---- */

/**
 * What the core last found for every cluster this caller may see.
 * `since` (the `seq` of the previous answer) returns only what changed after it; `include`
 * names the datasets wanted, the background set when omitted.
 */
export const fleetState = ({ since, include } = {}) => send({
  type: 'FLEET_STATE',
  ...(since ? { since } : {}),
  ...(include && include.length ? { include } : {}),
});
/**
 * One dataset of one cluster. Fresh (younger than `maxAgeSec`, default the dataset's own
 * interval) answers at once; otherwise the core fetches it first, and `wait` (true, or
 * seconds, at most 20) holds the answer until it has.
 */
export const clusterDataset = (clusterId, dataset, { maxAgeSec, wait } = {}) => send({
  type: 'CLUSTER_DATASET', clusterId, dataset,
  ...(maxAgeSec !== undefined && maxAgeSec !== null ? { maxAgeSec } : {}),
  ...(wait !== undefined ? { wait } : {}),
});
/**
 * Fetch now rather than when due. `clusterIds` is an array or "all"; rate-limited per person.
 * The duplicate-request gap still holds (a dataset answered less than a minute ago is that
 * reading). `watcher: 'play'` is a Play display saying what it shows: the core keeps it coming
 * at the request policy's Play pace instead (fleet/mod.rs refresh_msg).
 */
export const refreshFleet = ({ clusterIds, datasets, watcher } = {}) => send({
  type: 'REFRESH',
  ...(clusterIds ? { clusterIds } : {}),
  ...(datasets && datasets.length ? { datasets } : {}),
  ...(watcher ? { watcher } : {}),
});
export { refreshFleet as refresh };
/** A single-use, sixty-second ticket for GET /events. */
export const eventsTicket = () => send({ type: 'EVENTS_TICKET' });
/**
 * The request policy (Config → Requests): when the poller goes to the clusters, how hard,
 * and whether at all. GET is a user's (the strip says "emergency stop" from it); SET an admin's,
 * and the core ignores `paused` in it: the emergency stop is policyPause / policyResume, below.
 * Reply: {ok, policy, defaults, effective: {dataset: 'background'|'onDemand'}, stored,
 * saved?, warning?, running}. policy = {mode: 'background'|'hybrid'|'on-demand',
 * intervalsSec: {dataset: s}, watchMinutes, concurrency: {global, perCluster, tunnel},
 * timeoutMs, paused: {all, minutes, since, until, by}}.
 */
export const policyGet = () => send({ type: 'POLICY_GET' });
export const policySet = (policy) => send({ type: 'POLICY_SET', policy });
/**
 * The emergency stop alone, begun for `minutes` (15, 30 or 60) or ended: an operator's as
 * well as an admin's, and nothing else in the policy changes (fleet/mod.rs policy_pause_msg).
 * A stop asked for while one holds keeps the one in force. Answered like POLICY_SET.
 */
export const policyPause = (minutes) => send({ type: 'POLICY_PAUSE', minutes });
export const policyResume = () => send({ type: 'POLICY_RESUME' });

/** Ask the worker what it is currently enforcing (source of truth, not the UI's copy). */
export async function workerStatus() {
  const st = await send({ type: 'PING' });
  // Every PING is also where the server says what config.txt manages; see managed.js.
  setManaged(st);
  // …and, when the core says it, the server's time zone (an IANA name): times on the Log Delay
  // page are shown in it. Not said: null, and the page uses the browser's zone and says which.
  const tz = st && (st.tz || st.timeZone);
  if (typeof tz === 'string' && tz) serverTz = tz;
  return st;
}

let serverTz = null;
/** The server's time zone as the core said it (PING `tz`), or null when it has not. */
export const serverZoneName = () => serverTz;

/**
 * Turn on exact net:: error reporting. Needs the optional "webRequest" permission, which
 * Chrome will only grant from a user gesture — call this straight from a click handler.
 */
export async function enableNetErrors() { return { ok: true, always: true }; }

/** Raw probe against an arbitrary URL, used by connection diagnostics. */
export async function probeUrl(clusterId, url, timeoutMs = 8000) {
  return send({ type: 'ES', clusterId, url, path: '/', method: 'GET', timeoutMs });
}

export async function forgetWorker() { return send({ type: 'FORGET' }); }
export async function setBadge(text, color, title) { return send({ type: 'BADGE', text, color, title }); }
export async function openApp() { return send({ type: 'OPEN_APP' }); }

/**
 * When the cluster gave an answer (ms, this browser's clock): now, or — when the core answered from
 * its read cache inside the duplicate-request gap (`cached`, `ageMs`) — that long ago. A reading
 * stamped "now" when it is a copy of one a minute old is shown as fresh, and a rate divided by the
 * wrong time. One definition: readingSince() windows and EsClient.jsonAt read it.
 */
export function answeredAt(res, now = Date.now()) {
  const age = res && res.cached && Number(res.ageMs) > 0 ? Number(res.ageMs) : 0;
  return now - age;
}

/** Connection state machine per cluster, with exponential backoff re-connect. */
export class EsClient {
  constructor(cluster, defaults, onPrimeNeeded) {
    this.c = cluster;
    this.defaults = defaults;
    this.onPrimeNeeded = onPrimeNeeded;
    this.state = 'unknown'; // unknown | connecting | online | offline | auth_error | tls_error | tunnel_error
    this.lastError = null;
    this.lastOkAt = 0;
    this.failures = 0;
    this.nextRetryAt = 0;
    this.info = null;
    /** Open readingSince() windows: each keeps the oldest answer seen while it is open. */
    this._reads = new Set();
  }

  /**
   * When the oldest of the answers that follow was given by the cluster: a page's own read can
   * be served from a reading the core already holds (the duplicate-request gap, `cached` with
   * `ageMs`), and a page that stamps "fetched now" on it would show a reading up to a minute
   * old as fresh. Call it before the requests; the function it returns closes the window and
   * says when (ms; now when nothing was older).
   */
  readingSince() {
    const w = { oldest: Infinity };
    this._reads.add(w);
    return () => { this._reads.delete(w); return Number.isFinite(w.oldest) ? w.oldest : Date.now(); };
  }

  get backoffMs() {
    return Math.min(60000, 2000 * Math.pow(2, Math.min(this.failures, 5)));
  }

  get canTryNow() { return Date.now() >= this.nextRetryAt; }

  /**
   * `opts.allowWrites` is set by the REST console alone, for a request a person typed.
   * The core still refuses it unless the session has been unlocked, so leaving it off
   * everywhere else is what keeps polling and page loads read-only.
   */
  async request(method, path, body = null, opts = {}) {
    const msg = {
      type: 'ES',
      clusterId: this.c.id,
      url: this.c.url,
      method,
      path,
      body: body == null ? null : typeof body === 'string' ? body : JSON.stringify(body),
      timeoutMs: opts.timeoutMs || this.defaults.requestTimeoutMs,
      allowWrites: opts.allowWrites === true,
      origin: opts.origin || requestOrigin,
      // What a person is doing, where it decides how the core treats the request: the REST
      // console is never held by the duplicate-request gap (fleet/policy.rs GAP_EXEMPT;
      // REQUEST_PURPOSE above).
      ...(opts.purpose ? { purpose: opts.purpose } : {}),
      ...(opts.maxAgeMs !== undefined ? { maxAgeMs: opts.maxAgeMs } : freshDepth > 0 ? { maxAgeMs: 0 } : {}),
    };
    // A view's own AbortController (opts.signal) lets go of this request when the view is left.
    const o = opts.signal ? { signal: opts.signal } : undefined;
    let res = await send(msg, o);
    if (res.kind === 'no_creds' && this.onPrimeNeeded) {
      await this.onPrimeNeeded();
      res = await send(msg, o);
    }
    const at = answeredAt(res);
    for (const w of this._reads) if (at < w.oldest) w.oldest = at;
    this._track(res);
    return res;
  }

  _track(res) {
    // An abort is this app letting go of its own request (the page that asked was left); a
    // gate refusal or an answer too large to read is the core's own limit. None of them
    // says anything about the cluster, so none is a failure or a reason to back off.
    if (NOT_THE_CLUSTER.has(res.kind)) return;
    if (res.ok) {
      this.state = 'online';
      this.failures = 0;
      this.nextRetryAt = 0;
      this.lastOkAt = Date.now();
      this.lastError = null;
      return;
    }
    this.lastError = res;
    if (res.status === 401 || res.status === 403) {
      this.state = 'auth_error';
      this.failures = Math.min(this.failures + 1, 3);
    } else if (res.kind === 'tls_or_network' || res.kind === 'tls_untrusted' || res.kind === 'tls_pin_mismatch' || res.kind === 'tls_error') {
      this.state = 'tls_error';
      this.failures += 1;
    } else if (res.kind === 'tunnel_error') {
      this.state = 'tunnel_error';
      this.failures += 1;
    } else if (res.status && res.status >= 400) {
      // A 4xx/5xx on one endpoint does not mean the cluster is down.
      if (this.state !== 'online') this.state = 'online';
    } else {
      this.state = 'offline';
      this.failures += 1;
    }
    this.nextRetryAt = Date.now() + this.backoffMs;
  }

  /** Convenience wrapper returning the JSON payload or throwing. */
  async json(method, path, body = null, opts = {}) {
    return (await this.jsonAt(method, path, body, opts)).json;
  }

  /**
   * json(), with when the cluster gave the answer (`answeredAt`: now, or the age of the reading the
   * core answered from its cache) and whether it was such a copy (`cached`). Taken from this
   * answer alone — a readingSince() window would take the oldest of every read made meanwhile.
   */
  async jsonAt(method, path, body = null, opts = {}) {
    const res = await this.request(method, path, body, opts);
    if (!res.ok) {
      const e = new Error(res.message || `HTTP ${res.status}`);
      e.res = res;
      throw e;
    }
    return { json: res.json, at: answeredAt(res), cached: !!res.cached };
  }

  /* ------------------------------ ES endpoints ------------------------------ */
  root() { return this.json('GET', '/'); }
  health() { return this.json('GET', '/_cluster/health'); }
  stats() { return this.json('GET', '/_cluster/stats?filter_path=indices.docs,indices.store,nodes.count,nodes.jvm.mem,nodes.os.mem,nodes.fs'); }
  allocation() { return this.json('GET', '/_cat/allocation?format=json&bytes=b'); }
  nodes() {
    // `jdk` rides along in the request already being made: the JVM a node runs on is
    // a version somebody has to know at upgrade time, and asking for it separately
    // would be a second call for one string.
    const h = 'id,name,ip,version,jdk,node.role,master,heap.percent,heap.current,heap.max,ram.percent,cpu,load_1m,load_5m,disk.used,disk.avail,disk.total,disk.used_percent,uptime';
    return this.json('GET', `/_cat/nodes?format=json&bytes=b&h=${encodeURIComponent(h)}`);
  }
  /**
   * The counters behind the Query pressure card (core/node-rates.js): searches and their time,
   * documents indexed and deleted, the search and write pools' rejections and queues, and the
   * breaker trips — per node, filtered to those fields so the answer does not grow with what
   * else a node reports. Two readings make the rates; one is only a baseline. `{json, at, cached}`
   * (jsonAt): a reading is stamped with when the cluster gave it — core/node-rates.js takeReading.
   */
  nodesRates() {
    const want = ['name', 'indices.search.query_total', 'indices.search.query_time_in_millis',
      'indices.indexing.index_total', 'indices.indexing.delete_total',
      'thread_pool.search.rejected', 'thread_pool.search.queue', 'thread_pool.write.rejected', 'thread_pool.write.queue',
      'thread_pool.bulk.rejected', // clusters before 6.3 (core/node-rates.js bulkRejected)
      'breakers.*.tripped'].map((f) => `nodes.*.${f}`).join(',');
    return this.jsonAt('GET', `/_nodes/stats/indices,thread_pool,breaker?filter_path=${want}`);
  }
  /**
   * Each node's processor count (`os.allocated_processors`, what Elasticsearch sizes its
   * thread pools by): the scale a load average is read against. _cat/nodes has no such
   * column, so it is one more call, made by the page that draws the load.
   */
  nodesOs() {
    // The search and write pools' queue sizes ride along (core/nodes-shards.js queueSizes): the
    // scale a queue is read against, as static as the processor count.
    return this.json('GET', '/_nodes/_all/os,thread_pool?filter_path=nodes.*.name,nodes.*.os.allocated_processors,nodes.*.thread_pool.search.queue_size,nodes.*.thread_pool.write.queue_size');
  }
  /**
   * `cluster.routing.allocation.enable` as the cluster has it — transient, persistent and the
   * default, so the page can say which one is in force (core/nodes-shards.js allocationSetting).
   */
  allocationEnable() {
    return this.json('GET', '/_cluster/settings?include_defaults=true&filter_path=*.cluster.routing.allocation.enable');
  }
  /**
   * Switch shard allocation: `all`, `primaries`, `new_primaries` or `none`, as a persistent
   * setting. A transient value outranks it, so `clearTransient` (the value read was transient)
   * removes that one in the same call — otherwise the switch would be acknowledged and change
   * nothing. A write — the flag alone grants nothing; the core refuses it unless the session is
   * unlocked (core/writes.js).
   */
  setAllocationEnable(value, clearTransient = false) {
    const KEY = 'cluster.routing.allocation.enable';
    return this.json('PUT', '/_cluster/settings',
      { persistent: { [KEY]: value }, ...(clearTransient ? { transient: { [KEY]: null } } : {}) },
      { allowWrites: true, timeoutMs: 30000 });
  }
  /**
   * Why ONE shard is unassigned: the explain API with the shard named in the body
   * (core/shard-fixes.js explainBody). A POST, because the core sends no body with a GET; the
   * read-only guard knows this one POST changes nothing (guard.rs is_read_post).
   */
  explainShard(body) {
    return this.json('POST', '/_cluster/allocation/explain', body, { timeoutMs: 30000 });
  }
  indices(pattern = '*') {
    const h = 'health,status,index,uuid,pri,rep,docs.count,docs.deleted,store.size,pri.store.size,creation.date';
    return this.json('GET', `/_cat/indices/${encodeURIComponent(pattern)}?format=json&bytes=b&expand_wildcards=open,closed&h=${encodeURIComponent(h)}`);
  }
  /**
   * Every shard, with the bytes it occupies and where it sits.
   *
   * `bytes=b` because the default is a human string that cannot be sorted or summed, and
   * the shards page ranks by size. Unassigned shards come back with an empty node and a
   * reason, which is the row that matters most.
   */
  /**
   * The cluster's own accounts and roles.
   *
   * Native-realm only: these are the users Elasticsearch stores itself. A cluster using
   * LDAP or SAML answers with just the built-ins, and one with security switched off
   * refuses outright — both are worth showing as what they are rather than as an empty
   * list, so the caller gets the error instead of a silent nothing.
   */
  /**
   * Indices whose data is on disk but which the cluster state does not know about.
   *
   * Usually the remains of a node that was removed while an index still lived on it. They
   * occupy disk that nothing accounts for, which is what makes the allocation figures and
   * the index list disagree.
   */
  /**
   * Which of these fields exist, and what they are.
   *
   * The preflight for anything that aggregates. Elasticsearch does not error on a field
   * that is not mapped — a terms agg on one returns zero buckets — so asking first is the
   * only way to tell "nothing matched" apart from "I cannot see this field".
   */
  fieldCaps(pattern, fields) {
    return this.json('GET',
      `/${encodeURIComponent(pattern)}/_field_caps?ignore_unavailable=true&fields=${encodeURIComponent(fields.join(','))}`);
  }

  danglingIndices() { return this.json('GET', '/_dangling'); }

  /**
   * What the cluster is busy doing, and how hard.
   *
   * `running_time_ns` alongside the human string because "2.3h" cannot be sorted or
   * compared against a threshold, and finding the one query that has been running for
   * twenty minutes is the entire point of looking.
   */
  tasks() {
    const h = 'action,task_id,parent_task_id,node,running_time,running_time_ns,type,description';
    return this.json('GET', `/_cat/tasks?format=json&detailed&h=${encodeURIComponent(h)}`);
  }

  /**
   * The open row on the Clusters page: how many tasks are running and how long, and the
   * cluster-wide search and indexing counters (two readings make a rate). Both filtered
   * to the fields read, so neither answer grows with the node count.
   */
  taskCounts() {
    return this.json('GET', '/_tasks?filter_path=nodes.*.tasks.*.running_time_in_nanos');
  }
  rateCounters() {
    return this.json('GET', '/_nodes/stats/indices/search,indexing?filter_path=nodes.*.indices.search.query_total,nodes.*.indices.indexing.index_total');
  }

  /**
   * The Cluster health button of the open Clusters row, asked only when the button is opened
   * (never on the poll): the indices of one health, the cluster's shard states (the unassigned ones carry a
   * reason code), and Elasticsearch's own explanation of ONE unassigned shard — a GET with no
   * body explains the first one it finds; choosing the shard is a POST the core does not treat
   * as a read.
   */
  indicesOfHealth(health) {
    return this.json('GET', `/_cat/indices?format=json&bytes=b&health=${encodeURIComponent(health)}&expand_wildcards=open,closed&h=index,health,status,pri,rep`);
  }
  // One listing, not one path per index name (long names overflow the URL); the caller keeps the unassigned ones of the indices it lists.
  shardStates() {
    return this.json('GET', '/_cat/shards?format=json&h=index,shard,prirep,state,unassigned.reason');
  }
  allocationExplain() { return this.json('GET', '/_cluster/allocation/explain'); }

  /** Active, queued and — the one that matters — rejected work, per node. */
  threadPools() {
    return this.json('GET',
      '/_cat/thread_pool/search,write,get,bulk?format=json&h=node_name,name,active,queue,rejected,completed');
  }

  /** Cluster-state changes waiting on the master. A backed-up master shows here first. */
  pendingTasks() { return this.json('GET', '/_cluster/pending_tasks'); }

  securityUsers() { return this.json('GET', '/_security/user'); }
  securityRoles() { return this.json('GET', '/_security/role'); }

  deleteSecurityUser(name) {
    return this.json('DELETE', `/_security/user/${encodeURIComponent(name)}`, null,
      { allowWrites: true, timeoutMs: 30000 });
  }

  /**
   * Update an existing account: roles, full name, email.
   *
   * PUT _security/user replaces the whole document, so the caller must send every field
   * it wants kept. `password` is deliberately never sent from here — omitting it leaves
   * the existing one in place, and an edit form that quietly reset passwords to blank
   * would lock people out of a cluster while looking like it worked. Changing a password
   * is its own action.
   */
  updateSecurityUser(name, body) {
    return this.json('PUT', `/_security/user/${encodeURIComponent(name)}`, body,
      { allowWrites: true, timeoutMs: 30000 });
  }

  setSecurityUserEnabled(name, on) {
    return this.json('PUT', `/_security/user/${encodeURIComponent(name)}/_${on ? 'enable' : 'disable'}`,
      null, { allowWrites: true, timeoutMs: 30000 });
  }

  shardsAll() {
    return this.json('GET',
      '/_cat/shards?format=json&bytes=b&h=index,shard,prirep,state,node,store,docs,unassigned.reason&s=index,shard');
  }

  shardsUnassigned() {
    return this.json('GET', '/_cat/shards?format=json&h=index,shard,prirep,state,unassigned.reason,node&s=state');
  }
  repositories() { return this.json('GET', '/_snapshot?local=false'); }
  /** ES >= 7.14 supports sort/size/order on the get-snapshots API. */
  snapshots(repo, size = 500, opts = {}) {
    return this.json('GET', `/_snapshot/${encodeURIComponent(repo)}/_all?ignore_unavailable=true&verbose=true&sort=start_time&order=desc&size=${size}`, null, opts);
  }
  snapshotsCat(repo) {
    return this.json('GET', `/_cat/snapshots/${encodeURIComponent(repo)}?format=json&s=end_epoch:desc&h=id,status,start_epoch,end_epoch,duration,indices,successful_shards,failed_shards,total_shards`);
  }
  snapshotStatus(repo, snap) {
    return this.json('GET', `/_snapshot/${encodeURIComponent(repo)}/${encodeURIComponent(snap)}/_status`, null, { timeoutMs: 120000 });
  }
  slmPolicies() { return this.json('GET', '/_slm/policy'); }
  /** Every ILM policy with its phases — the delete phase is the real live retention. */
  ilmPolicies() { return this.json('GET', '/_ilm/policy'); }
  /**
   * Which ILM policy the log indices are actually attached to. filter_path keeps the
   * response to one line per index instead of the whole settings block; the uuid is there
   * so an index WITHOUT a policy is still listed (filter_path drops an empty entry), which
   * is how the ILM pill tells "every log index managed" from "some are not" (0.3.44).
   */
  ilmPolicyOfIndices(pattern) {
    return this.json('GET',
      `/${encodeURIComponent(pattern)}/_settings?filter_path=*.settings.index.lifecycle.name,*.settings.index.uuid` +
      '&expand_wildcards=open&ignore_unavailable=true&allow_no_indices=true');
  }
  slmStats() { return this.json('GET', '/_slm/stats'); }
  slmStatus() { return this.json('GET', '/_slm/status'); }
  ilmStatus() { return this.json('GET', '/_ilm/status'); }
  /**
   * The log indices in ILM error, only the fields the pages read: the request the core's
   * `ilm_errors` dataset makes (fleet/catalogue.rs `ilm_errors_path`), character for character.
   */
  ilmErrors(pattern) {
    return this.json('GET', `/${encodeURIComponent(String(pattern || '').trim() || '*')}/_ilm/explain?only_errors=true&only_managed=true` +
      '&filter_path=indices.*.policy,indices.*.phase,indices.*.step,indices.*.failed_step,indices.*.step_info.type,indices.*.step_info.reason');
  }
  aliases() { return this.json('GET', '/_cat/aliases?format=json&h=alias,index,is_write_index'); }
  search(index, body, opts = {}) {
    const qs = opts.qs ? `?${opts.qs}` : '?ignore_unavailable=true&allow_no_indices=true';
    return this.json('POST', `/${encodeURIComponent(index)}/_search${qs}`, body, opts);
  }
  resolveIndex(pattern) { return this.json('GET', `/_resolve/index/${encodeURIComponent(pattern)}?expand_wildcards=open,closed`); }

  /* --------------------------- snapshot management ---------------------------
   * Everything below changes the cluster, so each call carries `allowWrites`. That
   * flag alone grants nothing: the core refuses it unless the operator has unlocked
   * writes for the session. See core/writes.js and the Rust guard.
   */

  /** Full detail for one snapshot — the index list, shard counts and any failures. */
  snapshotDetail(repo, snapshot) {
    return this.json('GET', `/_snapshot/${encodeURIComponent(repo)}/${encodeURIComponent(snapshot)}?ignore_unavailable=true`,
      null, { timeoutMs: 60000 });
  }

  /**
   * Start a snapshot. `wait_for_completion=false` returns as soon as it is accepted —
   * a large snapshot can run for hours, and the page polls for the result instead.
   */
  createSnapshot(repo, name, body) {
    return this.json('PUT', `/_snapshot/${encodeURIComponent(repo)}/${encodeURIComponent(name)}?wait_for_completion=false`,
      body, { allowWrites: true, timeoutMs: 60000 });
  }

  deleteSnapshot(repo, name) {
    return this.json('DELETE', snapshotsDeletePath(repo, [name]), null, { allowWrites: true, timeoutMs: 120000 });
  }

  /** Several snapshots in one request — one batch of core/snapshot-admin.js snapshotDeleteBatches. */
  deleteSnapshots(repo, names) {
    return this.json('DELETE', snapshotsDeletePath(repo, names), null, { allowWrites: true, timeoutMs: 300000 });
  }

  restoreSnapshot(repo, name, body) {
    return this.json('POST', `/_snapshot/${encodeURIComponent(repo)}/${encodeURIComponent(name)}/_restore?wait_for_completion=false`,
      body, { allowWrites: true, timeoutMs: 60000 });
  }

  /* ------------------------------- repositories ------------------------------- */

  createRepository(name, body) {
    return this.json('PUT', `/_snapshot/${encodeURIComponent(name)}?verify=true`, body,
      { allowWrites: true, timeoutMs: 60000 });
  }

  deleteRepository(name) {
    return this.json('DELETE', `/_snapshot/${encodeURIComponent(name)}`, null, { allowWrites: true });
  }

  verifyRepository(name) {
    return this.json('POST', `/_snapshot/${encodeURIComponent(name)}/_verify`, null,
      { allowWrites: true, timeoutMs: 60000 });
  }

  /** Remove data in the repository no snapshot references any more. */
  cleanupRepository(name) {
    return this.json('POST', `/_snapshot/${encodeURIComponent(name)}/_cleanup`, null,
      { allowWrites: true, timeoutMs: 120000 });
  }

  /* ----------------------------------- SLM ----------------------------------- */

  executeSlmPolicy(id) {
    return this.json('POST', `${slmPolicyPath(id)}/_execute`, null, { allowWrites: true });
  }

  /** One policy as it is now — what the Edit dialog starts from (a read). */
  slmPolicy(id) { return this.json('GET', slmPolicyPath(id)); }

  /** Replace a policy with `body` (core/snapshot-admin.js slmPolicyBody). */
  putSlmPolicy(id, body) {
    return this.json('PUT', slmPolicyPath(id), body, { allowWrites: true, timeoutMs: 30000 });
  }

  /** Remove a policy. The snapshots it took stay in their repository. */
  deleteSlmPolicy(id) {
    return this.json('DELETE', slmPolicyPath(id), null, { allowWrites: true, timeoutMs: 30000 });
  }

  /* ---------------------------- index management -----------------------------
   * Operator actions from the Indices page. Same rule as the snapshot calls: the
   * `allowWrites` flag is necessary but not sufficient — the core refuses it unless
   * the session has been unlocked.
   */

  /**
   * Delete an index from the CLUSTER. The usual reason is that it is safely in a
   * snapshot and the disk is wanted back — the snapshot copy is not affected.
   */
  deleteIndex(name, { origin } = {}) {
    return this.json('DELETE', `/${encodeURIComponent(name)}`, null, { allowWrites: true, timeoutMs: 60000, origin });
  }

  /** A closed index keeps its data but uses almost no heap and cannot be searched. */
  openIndex(name) {
    return this.json('POST', `/${encodeURIComponent(name)}/_open?wait_for_active_shards=0`, null,
      { allowWrites: true, timeoutMs: 120000 });
  }

  closeIndex(name) {
    return this.json('POST', `/${encodeURIComponent(name)}/_close`, null, { allowWrites: true, timeoutMs: 120000 });
  }

  refreshIndex(name) {
    return this.json('POST', `/${encodeURIComponent(name)}/_refresh`, null, { allowWrites: true });
  }

  flushIndex(name) {
    return this.json('POST', `/${encodeURIComponent(name)}/_flush`, null, { allowWrites: true, timeoutMs: 60000 });
  }

  clearIndexCache(name) {
    return this.json('POST', `/${encodeURIComponent(name)}/_cache/clear`, null, { allowWrites: true, timeoutMs: 60000 });
  }

  /** Merges segments. Expensive, so it runs detached and the page does not wait. */
  forceMergeIndex(name, maxSegments = 1) {
    return this.json('POST',
      `/${encodeURIComponent(name)}/_forcemerge?max_num_segments=${Number(maxSegments) || 1}&wait_for_completion=false`,
      null, { allowWrites: true, timeoutMs: 60000 });
  }

  updateIndexSettings(name, settings) {
    return this.json('PUT', `/${encodeURIComponent(name)}/_settings`, settings, { allowWrites: true, timeoutMs: 60000 });
  }

  indexSettings(name) {
    return this.json('GET', `/${encodeURIComponent(name)}/_settings?flat_settings=true`);
  }

  /** Where each shard of an index currently sits — the input to a move. */
  shardsOf(name) {
    return this.json('GET',
      `/_cat/shards/${encodeURIComponent(name)}?format=json&bytes=b&h=index,shard,prirep,state,node,store,unassigned.reason`);
  }

  /** Move one shard between nodes, or retry allocations that gave up. */
  reroute(commands) {
    return this.json('POST', '/_cluster/reroute?metric=none', { commands }, { allowWrites: true, timeoutMs: 60000 });
  }

  retryFailedAllocation() {
    return this.json('POST', '/_cluster/reroute?retry_failed=true&metric=none', null,
      { allowWrites: true, timeoutMs: 60000 });
  }

  /** Indices, for choosing what a snapshot should contain. */
  indexNames(pattern = '*') {
    return this.json('GET',
      `/_cat/indices/${encodeURIComponent(pattern)}?format=json&bytes=b&expand_wildcards=open,closed&h=index,health,status,store.size,docs.count`);
  }
}
