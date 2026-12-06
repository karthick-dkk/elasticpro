#!/usr/bin/env node
/**
 * A stand-in Elasticsearch, just complete enough for every page to render with data.
 *
 * `render-check.mjs` against an empty config only ever draws "No cluster selected", which
 * exercises almost nothing. Pointing it at this instead makes the pages walk their real
 * paths — tables, charts, coverage strips, snapshot lists — which is where render bugs are.
 *
 *   node tools/mock-es.mjs [port]        # default 9299
 *   node tools/mock-es.mjs --ports 9300-9335   # a fleet: one cluster per port
 *
 * For load testing (tools/load-check.mjs), all optional:
 *   MOCK_LATENCY_MS   every answer waits this long (default 0)
 *   MOCK_JITTER_MS    …plus up to this much more, at random (default 0)
 *   MOCK_INDEX_COUNT  _cat/indices lists this many more indices (a big cluster's answer)
 *   MOCK_429_RATE     this fraction of requests (0..1) is answered 429 Too Many Requests
 *   MOCK_SEARCH_DELAY_MS  every _search waits this long: `45000`, or a range `30000-90000`
 *   MOCK_LD_TZ_OFFSET_MIN an IST-skewed log delay cluster: `330` adds 5 h 30 to every raw gap (@timestamp stamped in local time)
 *                     (each search a random time in it) — a slow cluster behind a jump host,
 *                     one daily-volume day per search. Nothing else is slowed.
 *   MOCK_VOLUME_DAYS  days of logstash-<source>-<day> indices (default 45), so a slow
 *                     collection has an end a test can wait for
 *   MOCK_ILM_UNMANAGED  comma-separated index names left without an ILM policy, so the
 *                       ILM pill's red "N of M open log indices have no policy" shows
 * Each instance counts the requests it is holding at once; GET /_mock/stats answers
 * {port, now, peak, total, rejected429} and POST /_mock/reset starts the count again.
 * GET /_mock/index-deletes answers the index names a `DELETE /<index>` reached and finished
 * (in order; the caller still connected when the answer was due); an index whose name starts
 * `slow-` takes 600 ms to delete, so a check can leave the page while one is in flight.
 *
 * At scale, for the fleet cache's memory (tools/fleet-load.sh): MOCK_INDICES=4000 makes
 * every listing that many indices long — _cat/indices and _cat/shards, the ILM settings and
 * policies' in_use_by, ILM errors for one index in twenty, and MOCK_SNAPSHOTS (default 1000)
 * snapshots whose verbose listing names MOCK_SNAP_INDICES (default 200) indices each. Real
 * production bodies are megabytes; the default fixture's are a few hundred bytes, which is
 * how a cache that does not count its own memory passed every test.
 *
 * The two index knobs differ on purpose: MOCK_INDEX_COUNT only lengthens _cat/indices and
 * leaves the five-index fixture every page reads; MOCK_INDICES replaces the fixture with N
 * generated indices everywhere. Both may be set. A fleet is always --ports: each port is
 * its own cluster, named MOCK_CLUSTER_NAME-<port> with its own uuid.
 *
 * Log delay at scale (docs/LOGDELAY.md "Measurement"): MOCK_LD_DEVICES=25000 makes the
 * device aggregation answer that many devices — the composite pages the core reads
 * (`after_key`, `size`, a `term` on one device) and the terms answer the browser's live check
 * reads (cut at its `size`, the rest in `sum_other_doc_count`) — from one generator, so both
 * paths are asked about the same devices. Every 20th is delayed (41 min), every 50th
 * critical (95), every 97th has its clock ahead (-37), every 33rd carries no event time
 * (can't measure); odd devices carry `event_created`, even ones `ingested_time` (a mapping
 * with both, a device with one); Zone dc1–dc4 and tag1 firewall/proxy/switch on each.
 *
 * Read-only fixture: any write returns {"acknowledged": true} without changing anything —
 * except snapshot deletes (one or several, `a,b`), SLM policy PUT/DELETE, index-template PUT/DELETE
 * and the shard-allocation cluster setting, which are honoured in memory.
 */

import http from 'node:http';
import { clusterSettingsAnswer, flattenSettings, nestSettings } from './lib/mock-settings.mjs';

/** `--ports 9300-9335` or `--ports 9300,9301`: a fleet of clusters, one per port. */
function portsFromArgs(argv) {
  const i = argv.indexOf('--ports');
  if (i < 0) return [Number(argv[2]) || 9299];
  const spec = String(argv[i + 1] || '');
  const out = [];
  for (const part of spec.split(',').filter(Boolean)) {
    const [a, b] = part.split('-').map(Number);
    for (let p = a; p <= (b || a); p++) out.push(p);
  }
  if (!out.length || out.some((p) => !Number.isInteger(p) || p < 1 || p > 65535)) {
    console.error(`mock-es: --ports wants 9300-9335 or 9300,9301; got ${JSON.stringify(spec)}`);
    process.exit(2);
  }
  return out;
}
const ports = portsFromArgs(process.argv);
const fleet = ports.length > 1;
const bind = process.env.MOCK_BIND || '127.0.0.1';
const LATENCY_MS = Math.max(0, Number(process.env.MOCK_LATENCY_MS) || 0);
const JITTER_MS = Math.max(0, Number(process.env.MOCK_JITTER_MS) || 0);
const INDEX_COUNT = Math.max(0, Number(process.env.MOCK_INDEX_COUNT) || 0);
/** How many dangling indices GET /_dangling lists (default one; the checks count on it). */
const DANGLING = Math.max(1, Number(process.env.MOCK_DANGLING) || 1);
const RATE_429 = Math.min(1, Math.max(0, Number(process.env.MOCK_429_RATE) || 0));
const SEARCH_DELAY = (() => {
  const m = /^\s*(\d+)(?:\s*-\s*(\d+))?\s*$/.exec(String(process.env.MOCK_SEARCH_DELAY_MS || ''));
  if (!m) return null;
  const lo = Number(m[1]);
  return { lo, hi: Math.max(lo, Number(m[2] ?? m[1])) };
})();
// Identity, so several instances can stand in for a fleet rather than for one cluster.
// Without this every instance calls itself "mock" with uuid "mock-uuid", and anything
// that keys clusters by uuid — which the fleet cache does — treats ten of them as one.
const clusterName = process.env.MOCK_CLUSTER_NAME || 'mock';
// MOCK_LD_TZ_OFFSET_MIN=330: an IST-skewed cluster (docs/LOGDELAY.md "Time zones") — every log
// delay document's event time is this many minutes further back than its real delay, as a cluster
// whose @timestamp is stamped in local time and stored as UTC shows it. Default 0: UTC, as before.
const LD_TZ_OFFSET_MIN = Number(process.env.MOCK_LD_TZ_OFFSET_MIN) || 0;
const clusterUuid = process.env.MOCK_CLUSTER_UUID || `${clusterName}-uuid`;
// In fleet mode each port is its own cluster, by name and by uuid.
const nameFor = (port) => (fleet ? `${clusterName}-${port}` : clusterName);
const uuidFor = (port) => (fleet ? `${clusterName}-${port}-uuid` : clusterUuid);
const DAY = 86400000;

const index = (name, size, status = 'open', health = 'green') => ({
  index: name, health, status, uuid: name, pri: '1', rep: '1',
  'docs.count': '1000', 'docs.deleted': '12',
  'store.size': String(size), 'pri.store.size': String(Math.round(size / 2)),
  'creation.date': String(Date.now() - DAY),
});

const SCALE = Math.max(0, Number(process.env.MOCK_INDICES) || 0);
const LD_DEVICES = Math.max(0, Math.min(1_000_000, Number(process.env.MOCK_LD_DEVICES) || 0));
const TENANTS = ['acme', 'beta', 'gamma', 'delta', 'omega', 'sigma', 'kappa', 'zeta'];
const scaledName = (i) => `logstash-${TENANTS[i % TENANTS.length]}-${new Date(Date.now() - Math.floor(i / TENANTS.length) * DAY).toISOString().slice(0, 10).replace(/-/g, '.')}-${String(i).padStart(6, '0')}`;

const INDICES = SCALE ? Array.from({ length: SCALE }, (_, i) => index(scaledName(i), 1e8 + i * 12345, i % 97 === 0 ? 'close' : 'open', i % 53 === 0 ? 'yellow' : 'green')) : [
  index('logstash-acme-2026.09.09', 5e9),
  index('logstash-acme-2026.09.08', 4e9),
  index('logstash-acme-2026.09.07', 4.2e9, 'close'),
  index('logstash-beta-2026.09.09', 2e9, 'open', 'yellow'),
  index('metrics-2026.09', 9e8),
];
/**
 * The daily volume record (docs/VOLUME.md, "Collection") reads every
 * logstash-<source>-<day> index the cluster has. 45 days of two sources, dated back from
 * today (UTC, as the core counts days), so the per-day and per-month views have a history
 * to show. Deterministic per date, so a re-run draws the same picture; acme jumps
 * 60 % yesterday, so the peak label and the red "vs avg" have a case.
 * Today's indices are a third full: today is still filling up.
 *
 * Listed by _cat/indices and searched by the per-day `_search` only — the five-index
 * fixture above is what shards, ILM and snapshots keep reading.
 */
const VOLUME_DAYS = Math.max(1, Number(process.env.MOCK_VOLUME_DAYS) || 45);
const VOLUME_SOURCES = { acme: { bytes: 6e9, docs: 4.2e6 }, beta: { bytes: 2.1e9, docs: 1.6e6 } };
const ymdUtc = (n) => new Date(Date.now() - n * DAY).toISOString().slice(0, 10);
/** 0.8 .. 1.2, the same every time for the same day and salt. */
function wobble(ymd, salt) {
  let x = 7;
  for (const ch of `${ymd}|${salt}`) x = (x * 31 + ch.charCodeAt(0)) >>> 0;
  return 0.8 + (x % 401) / 1000;
}
function volumeDay(source, ymd) {
  const s = VOLUME_SOURCES[source];
  let f = wobble(ymd, source);
  if (source === 'acme' && ymd === ymdUtc(1)) f *= 1.6;
  if (ymd === ymdUtc(0)) f *= 0.35;
  return { pri: Math.round(s.bytes * f), docs: Math.round(s.docs * f) };
}
const VOLUME_INDICES = SCALE ? [] : Array.from({ length: VOLUME_DAYS }, (_, n) => ymdUtc(n)).flatMap((ymd) =>
  Object.keys(VOLUME_SOURCES).map((src) => {
    const { pri, docs } = volumeDay(src, ymd);
    const name = `logstash-${src}-${ymd.replace(/-/g, '.')}`;
    return { index: name, health: 'green', status: 'open', uuid: name, pri: '1', rep: '1',
      'docs.count': String(docs), 'docs.deleted': '0', 'store.size': String(pri * 2), 'pri.store.size': String(pri),
      'creation.date': String(Date.parse(`${ymd}T00:05:00Z`)) };
  }));

// MOCK_INDEX_COUNT more, for a _cat/indices answer the size a big cluster gives. Listed
// only by _cat/indices: the pages' other checks keep reading the five above.
const CAT_INDICES = [...INDICES, ...VOLUME_INDICES,
  ...(INDEX_COUNT ? Array.from({ length: INDEX_COUNT }, (_, i) => index(`bulk-${String(i).padStart(6, '0')}-2026.09.09`, 1e8 + i)) : [])];

/** `logstash-*-2026.10.20` or `a,b*` → a test on an index name, as Elasticsearch reads a target. */
function globTest(target) {
  const parts = String(target || '*').split(',').map((g) => g.trim()).filter(Boolean);
  const res = parts.map((g) => new RegExp('^' + g.split('*').map((x) => x.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*') + '$'));
  return (name) => res.some((re) => re.test(name));
}

// Enough snapshots that the snapshot list has more than one page to move through.
const SNAPSHOTS = Array.from({ length: SCALE ? (Number(process.env.MOCK_SNAPSHOTS) || 1000) : 23 }, (_, i) => {
  const start = Math.floor((Date.now() - i * DAY) / 1000);
  return {
    id: `daily-${new Date((start * 1000)).toISOString().slice(0, 10).replace(/-/g, '.')}-${i}`,
    status: i === 3 ? 'PARTIAL' : 'SUCCESS',
    start_epoch: String(start), end_epoch: String(start + 300), duration: '5m',
    indices: '5', successful_shards: '10', failed_shards: i === 3 ? '1' : '0', total_shards: '10',
  };
});

/**
 * GET /_snapshot/<repo>/<snapshot>/_status: what one snapshot added to the repository
 * (stats.incremental) and everything it needs to restore (stats.total), the two sizes the
 * core's Measure (repo.size) reads. Fixed per name, so every run agrees: incremental 1–4 GiB,
 * total 40–60 GiB. A name ending in "-nosize" answers without stats. No per-shard `indices`:
 * the core's figure for this fixture is "at least", with "no per-shard figures" as the reason.
 */
const SNAPSHOT_STATUS = /^\/_snapshot\/[^/]+\/[^/?]+\/_status/;
function snapshotStatus(url) {
  const m = /^\/_snapshot\/([^/]+)\/([^/?]+)\/_status/.exec(url);
  const repo = decodeURIComponent(m[1]), snap = decodeURIComponent(m[2]);
  let h = 0;
  for (const ch of snap) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  const GiB = 1024 ** 3;
  const inc = GiB + (h % (3 * 1024)) * 1024 * 1024;
  const total = 40 * GiB + (h % (20 * 1024)) * 1024 * 1024;
  if (snap.endsWith('-nosize')) return { snapshots: [{ snapshot: snap, repository: repo, state: 'SUCCESS' }] };
  return { snapshots: [{ snapshot: snap, repository: repo, uuid: `u-${h}`, state: 'SUCCESS', include_global_state: false,
    shards_stats: { initializing: 0, started: 0, finalizing: 0, done: 10, failed: 0, total: 10 },
    stats: { incremental: { file_count: 12, size_in_bytes: inc }, total: { file_count: 240, size_in_bytes: total },
      start_time_in_millis: Date.now() - 3600000, time_in_millis: 300000 } }] };
}

/**
 * The fixture's devices: one per status the classifier can produce, including the two
 * that are easy to get wrong — a negative delay (the device's clock is ahead) and a
 * delay sitting exactly on a whole hour, which is what a timezone misconfiguration
 * looks like.
 *
 * [device, delayMinutes, logType, tag]
 */
const DEVICES = [
  ['fw-edge-01',     2,    'firewall', 'acme'],
  ['fw-core-02',     41,   'firewall', 'acme'],
  ['proxy-03',       95,   'proxy',    'acme'],
  ['vpn-04',         -37,  'vpn',      'beta'],
  ['switch-05',      330,  'syslog',   'beta'],   // 5h30 — not a whole hour
  ['router-06',      300,  'syslog',   'beta'],   // exactly 5h — timezone shape
];

/**
 * The field/value pairs a single-device query is looking for, or null if this is not
 * one.
 *
 * The field matters. A real cluster searching `src_ip` for a hostname finds nothing, so
 * a fixture that matches on the value alone would let a page look a device up in the
 * wrong field and still look correct here — which is the class of bug this fixture has
 * had before.
 */
function termClauses(body) {
  const must = (((body.query || {}).bool || {}).must) || [];
  const out = [];
  for (const m of must) {
    for (const c of ((m.bool || {}).should) || []) {
      const [field, value] = Object.entries(c.term || {})[0] || [];
      if (typeof value === 'string' && value) out.push({ field: String(field).replace(/\.keyword$/, ''), value });
    }
  }
  return out.length ? out : null;
}

/**
 * A `_cat` answer carries only the columns that were asked for.
 *
 * The fixture used to hand back every field it knew regardless of `h=`, which let a page
 * read a column it had never requested and still look correct here. A real cluster
 * returns the projection, so this does too.
 */
function catProject(url, rows) {
  const q = url.split('?')[1] || '';
  const h = new URLSearchParams(q).get('h');
  if (!h) return rows;
  const want = h.split(',').map((x) => x.trim()).filter(Boolean);
  return rows.map((r) => Object.fromEntries(want.filter((k) => k in r).map((k) => [k, r[k]])));
}

// Snapshots deleted during this run. Writes are no-ops here (see the handler below), which
// is fine for most of them — but a delete that answers 200 and changes nothing makes the app
// look broken: the page re-reads after the write, the cluster still lists the snapshot, and
// the operator deletes it again. That has been reported as a product bug. Deleting is the one
// write this fixture honours. In memory only: restarting the mock brings both snapshots back,
// which the index checks below rely on.
/* PUT /_cluster/settings is remembered (flat keys, a null clears one, as Elasticsearch does), so the
 * Nodes & shards allocation switch reads back what it wrote and a watermark set in REST shows on the
 * Disk watermark card. GET answers as a real cluster does (tools/lib/mock-settings.mjs): nested
 * unless flat_settings=true, filter_path applied — the old flat filter is `{}` there too. */
const clusterSettings = { persistent: {}, transient: {} };
function putClusterSettings(body) {
  let b = null;
  try { b = JSON.parse(body || 'null'); } catch { return; }
  for (const scope of ['persistent', 'transient']) {
    for (const [k, v] of Object.entries(flattenSettings(b && b[scope]))) {
      if (v === null) delete clusterSettings[scope][k];
      else clusterSettings[scope][k] = v;
    }
  }
}
const deletedSnapshots = new Set();
const snapshotsLeft = (list) => list.filter((s) => !deletedSnapshots.has(s.snapshot));

// SLM policies, held in memory so the Snapshots page's Edit… and Delete… are seen to take:
// GET /_slm/policy[/<id>] reads them, PUT /_slm/policy/<id> replaces one, DELETE removes it.
// The run statistics are worked out at answer time, as they always were.
const slmPolicies = new Map([['nightly', { version: 1, policy: {
  name: '<daily-{now/d}>', schedule: '0 30 1 * * ?', repository: 'daily',
  config: { indices: ['logstash-*'] }, retention: { expire_after: '30d', min_count: 7, max_count: 60 } } }]]);
function slmAnswer(id) {
  const out = {};
  for (const [k, v] of slmPolicies) {
    if (id && k !== id) continue;
    out[k] = { ...(v.version > 1 ? { version: v.version } : {}), policy: v.policy,
      ...(k === 'nightly' ? { last_success: { time: Date.now() - 7200000, snapshot_name: 'daily-1' } } : {}),
      next_execution_millis: Date.now() + 3600000 };
  }
  return out;
}

/* ------------------------- documents (Indices › Documents) -------------------------
 * What an open index holds, for the documents view (ui/js/ui/documents-view.js): 60 documents
 * a piece, generated on the first request for that index (deterministic by name) and then held
 * in memory; the view only reads them (GET `<index>/_doc/<id>` for Open in REST). Timestamps run back from
 * when the index was first asked for, three minutes apart over three hours, so "24h" and "7d"
 * hold them all at any hour and the table has pages at every size. */
const DOC_PROPS = {
  '@timestamp': { type: 'date' },
  message: { type: 'text', fields: { keyword: { type: 'keyword', ignore_above: 256 } } },
  level: { type: 'keyword' }, src_hostname: { type: 'keyword' }, src_ip: { type: 'ip' }, event_logsize: { type: 'long' },
  tag1: { type: 'text', fields: { keyword: { type: 'keyword' } } }, ingested_time: { type: 'date' },
  note: { type: 'text' },                                    // text without a keyword: not aggregatable
  host: { properties: { name: { type: 'keyword' } } },
};
const DOCS_PER_INDEX = 60;
const LEVELS = ['info', 'info', 'warn', 'error', 'info'];
const docStore = new Map();
function docsOf(name) {
  if (docStore.has(name)) return docStore.get(name);
  const t0 = Math.floor(Date.now() / 60000) * 60000;
  let x = 7; for (const ch of name) x = (x * 31 + ch.charCodeAt(0)) >>> 0;
  const docs = Array.from({ length: DOCS_PER_INDEX }, (_, k) => {
    const n = (k + x) % DEVICES.length;
    const [device, mins, logType, tag] = DEVICES[n];
    const at = t0 - k * 180000;
    return { _id: `doc-${k + 1}`, _seq_no: k, _primary_term: 1, _source: {
      '@timestamp': new Date(at).toISOString(), ingested_time: new Date(at - Math.max(0, mins) * 60000).toISOString(),
      message: `${device}: ${logType} event ${k + 1}`, level: LEVELS[(k + x) % LEVELS.length], src_hostname: device,
      src_ip: `10.0.0.${n + 1}`, event_logsize: 400 + ((k * 37 + x) % 900), tag1: tag, host: { name: device } } };
  });
  docStore.set(name, docs);
  return docs;
}
/** The open indices a target names (as expand_wildcards=open reads it). */
const openTargets = (target) => { const keep = globTest(target); return CAT_INDICES.filter((i) => i.status === 'open' && keep(i.index)).map((i) => i.index); };
const targetOf = (url) => decodeURIComponent(url.split('?')[0].split('/')[1] || '*');
const pick = (o, p) => String(p).split('.').reduce((v, k) => (v && typeof v === 'object' ? v[k] : undefined), o);
/** A query_string of `field:"value"` / `field:value` terms and bare words, AND-ed; `*` or nothing is everything. */
function queryTest(qs) {
  const q = String(qs || '').trim();
  if (!q || q === '*') return () => true;
  const terms = [];
  const re = /(\S+?):"([^"]*)"|(\S+?):(\S+)|"([^"]*)"|(\S+)/g;
  let m;
  while ((m = re.exec(q))) {
    if (m[1] !== undefined) terms.push({ f: m[1], v: m[2] });
    else if (m[3] !== undefined) terms.push({ f: m[3], v: m[4] });
    else { const w = m[5] !== undefined ? m[5] : m[6]; if (!/^(AND|OR|NOT)$/.test(w)) terms.push({ f: null, v: w }); }
  }
  return (src) => terms.every(({ f, v }) => {
    if (f) { const val = pick(src, f.replace(/\.keyword$/, '')); return val !== undefined && String(val) === v; }
    return JSON.stringify(src).includes(v);
  });
}
/** The documents view's two searches: a page of hits, or a field's top values. */
function docsSearch(url, body) {
  const names = openTargets(targetOf(url));
  const filter = (((body.query || {}).bool || {}).filter) || [];
  const qs = filter.find((f) => f.query_string);
  const range = filter.find((f) => f.range);
  const test = queryTest(qs ? qs.query_string.query : '');
  let all = names.flatMap((n) => docsOf(n).map((d) => ({ _index: n, ...d }))).filter((d) => test(d._source));
  if (range) {
    const [field, r] = Object.entries(range.range)[0];
    all = all.filter((d) => { const t = Date.parse(pick(d._source, field)); return !isNaN(t) && (r.gte == null || t >= r.gte) && (r.lte == null || t <= r.lte); });
  }
  if (body.aggs && body.aggs.top_values) {
    const field = String(body.aggs.top_values.terms.field).replace(/\.keyword$/, '');
    const size = Number(body.aggs.top_values.terms.size) || 10;
    const counts = new Map();
    for (const d of all) { const v = pick(d._source, field); if (v !== undefined && v !== null) counts.set(String(v), (counts.get(String(v)) || 0) + 1); }
    const sorted = [...counts.entries()].sort((a, b) => b[1] - a[1] || (a[0] < b[0] ? -1 : 1));
    return { took: 2, timed_out: false, hits: { total: { value: all.length, relation: 'eq' }, hits: [] },
      aggregations: { top_values: { doc_count_error_upper_bound: 0, sum_other_doc_count: sorted.slice(size).reduce((s, [, n]) => s + n, 0),
        buckets: sorted.slice(0, size).map(([key, doc_count]) => ({ key, doc_count })) } } };
  }
  const sort = Array.isArray(body.sort) && body.sort[0] && typeof body.sort[0] === 'object' ? Object.entries(body.sort[0])[0] : null;
  if (sort) {
    const [f, dir] = sort;
    const o = (typeof dir === 'object' ? dir.order : dir) === 'asc' ? 1 : -1;
    all.sort((a, b) => { const x = String(pick(a._source, f)), y = String(pick(b._source, f)); return x < y ? -o : x > y ? o : 0; });
  }
  const from = Math.max(0, Number(body.from) || 0), size = Math.max(0, Number(body.size) || 10);
  return { took: 3, timed_out: false, _shards: { total: names.length, successful: names.length, failed: 0 },
    hits: { total: (() => { const cap = body.track_total_hits === true ? Infinity : Number.isFinite(body.track_total_hits) ? body.track_total_hits : 10000; return all.length > cap ? { value: cap, relation: 'gte' } : { value: all.length, relation: 'eq' }; })(), max_score: null,
      hits: all.slice(from, from + size).map((d) => ({ _index: d._index, _id: d._id, _source: d._source })) } };
}
/** GET `<index>/_doc/<id>` as `{status, body}`, or null when the path is not one. */
function docRequest(url) {
  const m = /^\/([^/]+)\/_doc\/([^/]+)$/.exec(url.split('?')[0]);
  if (!m) return null;
  const index = decodeURIComponent(m[1]), id = decodeURIComponent(m[2]);
  const d = CAT_INDICES.some((i) => i.index === index) ? docsOf(index).find((x) => x._id === id) : null;
  if (!d) return { status: 404, body: { _index: index, _id: id, found: false } };
  return { status: 200, body: { _index: index, _id: id, _version: d._seq_no + 1, _seq_no: d._seq_no, _primary_term: d._primary_term, found: true, _source: d._source } };
}

const routes = [
  [(u) => u === '/', ({ port }) => ({ cluster_name: nameFor(port), cluster_uuid: uuidFor(port),
    version: { number: '8.13.4', lucene_version: '9.10.0' } })],
  [(u) => u.startsWith('/_cluster/health'), () => ({ status: 'yellow', number_of_nodes: 3,
    number_of_data_nodes: 3, active_shards: 40, active_primary_shards: 20, unassigned_shards: 2,
    relocating_shards: 0, initializing_shards: 0, delayed_unassigned_shards: 0, number_of_pending_tasks: 0, number_of_in_flight_fetch: 0,
    task_max_waiting_in_queue_millis: 0, active_shards_percent_as_number: 95 })],
  // Deliberately skewed: node-1 heavy, node-3 nearly idle, so the disk-balance panel
  // has a real case to describe rather than a flat one.
  [(u) => u.startsWith('/_cat/allocation'), () => ([
    { node: 'node-1', shards: '38', 'disk.used': '91000000000', 'disk.avail': '9000000000',
      'disk.total': '100000000000', 'disk.percent': '91', 'disk.indices': '86000000000' },
    { node: 'node-2', shards: '22', 'disk.used': '55000000000', 'disk.avail': '45000000000',
      'disk.total': '100000000000', 'disk.percent': '55', 'disk.indices': '50000000000' },
    { node: 'node-3', shards: '9', 'disk.used': '21000000000', 'disk.avail': '79000000000',
      'disk.total': '100000000000', 'disk.percent': '21', 'disk.indices': '18000000000' },
    { node: 'UNASSIGNED', shards: '2' },
  ])],
  // As a real cluster answers (tools/lib/mock-settings.mjs). PUT cluster.routing.allocation.enable or
  // cluster.routing.rebalance.enable "none" to see the "left switched off" path.
  [(u) => u.startsWith('/_cluster/settings'), ({ url }) => clusterSettingsAnswer(url, clusterSettings)],
  // Must agree with _cat/allocation above and with _cluster/health below: three nodes,
  // all data-bearing, and the same disk figures. They disagreed before — allocation said
  // three nodes at 91/55/21%, nodes said two at 80/70% — so the Nodes page contradicted
  // itself on one screen and every QA run had to re-establish that the fixture, not the
  // app, was wrong.
  [(u) => u.startsWith('/_cat/nodes'), (hit) => catProject(hit.url, [
    { id: 'Xk3pQ9aTn1', name: 'node-1', ip: '10.0.0.1', version: '8.13.4', jdk: '17.0.9', 'node.role': 'dim', master: '*',
      'heap.percent': '61', 'ram.percent': '70', cpu: '12', load_1m: '3.55', load_5m: '2.10',
      'disk.used': '91000000000', 'disk.avail': '9000000000', 'disk.total': '100000000000',
      'disk.used_percent': '91', uptime: '10d' },
    { id: 'b7Lm2RfEn2', name: 'node-2', ip: '10.0.0.2', version: '8.13.4', jdk: '17.0.9', 'node.role': 'dim', master: '-',
      'heap.percent': '55', 'ram.percent': '66', cpu: '9', load_1m: '0.80', load_5m: '0.70',
      'disk.used': '55000000000', 'disk.avail': '45000000000', 'disk.total': '100000000000',
      'disk.used_percent': '55', uptime: '10d' },
    { id: 'Qw8nZc4Hn3', name: 'node-3', ip: '10.0.0.3', version: '8.13.4', jdk: '21.0.2', 'node.role': 'dim', master: '-',
      'heap.percent': '38', 'ram.percent': '52', cpu: '4', load_1m: '0.30', load_5m: '0.40',
      'disk.used': '21000000000', 'disk.avail': '79000000000', 'disk.total': '100000000000',
      'disk.used_percent': '21', uptime: '10d' }])],
  // The processor count behind the Load column's bar (Nodes & shards). node-3 reports none,
  // so its load is shown as text alone — the "unknown is not zero" path is on screen too.
  // The same call brings the search and write pools' queue sizes (the Query pressure card's scale).
  [(u) => u.startsWith('/_nodes/_all/os'), () => ({ nodes: {
    Xk3pQ9aTn1: { name: 'node-1', os: { allocated_processors: 4 }, thread_pool: { search: { queue_size: 1000 }, write: { queue_size: 10000 } } },
    b7Lm2RfEn2: { name: 'node-2', os: { allocated_processors: 4 }, thread_pool: { search: { queue_size: 1000 }, write: { queue_size: 10000 } } },
    Qw8nZc4Hn3: { name: 'node-3', thread_pool: { search: { queue_size: 1000 }, write: { queue_size: 10000 } } } } })],
  // _field_caps: the log-delay preflight asks this before it aggregates. Only the names
  // it was asked about AND that this fixture "has" come back — real _field_caps omits
  // what it cannot find rather than returning it empty, and the preflight reads absence
  // from the map, so a fixture that echoed every requested name would make the refusal
  // path untestable.
  [(u) => u.includes('/_field_caps'), ({ url }) => {
    const asked = new URLSearchParams(url.split('?')[1] || '').get('fields') || '';
    const fields = {};
    for (const name of asked.split(',').map((x) => x.trim()).filter(Boolean)) {
      const type = FIELD_TYPES[name];
      if (type) fields[name] = { [type]: { type, searchable: true, aggregatable: type !== 'text' } };
    }
    return { indices: ['logstash-acme-2026.09.09'], fields };
  }],
  // Narrowed to the target a real cluster would be asked for (`/_cat/indices/logstash-*-*`
  // from the volume collector); a bare `/_cat/indices` or `*` lists everything.
  [(u) => u.startsWith('/_cat/indices'), ({ url }) => {
    const target = decodeURIComponent((url.split('?')[0].split('/_cat/indices/')[1] || '*'));
    const keep = globTest(target);
    // `?health=yellow` (the Clusters row's health list) narrows the answer, as Elasticsearch does.
    const only = new URL(url, 'http://x').searchParams.get('health');
    return CAT_INDICES.filter((i) => keep(i.index) && (!only || i.health === only));
  }],
  // The no-body form explains the first unassigned shard it finds (the one the fixture's _cat/shards lists).
  [(u) => u.startsWith('/_cluster/allocation/explain'), () => ({ index: 'logstash-beta-2026.09.09', shard: 0, primary: false, current_state: 'unassigned',
    unassigned_info: { reason: 'NODE_LEFT', details: 'node_left' }, can_allocate: 'no',
    allocate_explanation: 'Elasticsearch isn\'t allowed to allocate this shard to any of the nodes in the cluster.',
    node_allocation_decisions: [{ node_name: 'node-1', node_decision: 'no', deciders: [
      { decider: 'disk_threshold', decision: 'NO', explanation: 'the node is above the high watermark' }] }] })],
  // /_cat/recovery, which restorePoll watches after a restore. Without a route here the
  // catch-all answered {acknowledged:true} — an object, not a list of shards — and the
  // poller died with "rows.map is not a function" after five tries. Every shard reports
  // done, so a restore watched against this fixture completes rather than hanging.
  [(u) => u.startsWith('/_cat/recovery'), ({ url }) => {
    const names = decodeURIComponent((url.split('?')[0].split('/_cat/recovery/')[1] || '')).split(',').filter(Boolean);
    return names.flatMap((index) => [0, 1].map((shard) => ({
      index, shard: String(shard), stage: 'done', type: 'snapshot' })));
  }],
  // The search thread pool, which the report collector looks at before a cluster starts and
  // every 50 pages (docs/REPORT-TYPES.md "Concurrency"): calm, nothing rejected.
  [(u) => u.startsWith('/_cat/thread_pool'), () => ([
    { node_name: 'node-1', active: '1', queue: '0', queue_size: '1000', rejected: '0' },
    { node_name: 'node-2', active: '0', queue: '0', queue_size: '1000', rejected: '0' }])],
  [(u) => u.startsWith('/_cat/shards'), () => ([
    { index: 'logstash-acme-2026.09.09', shard: '0', prirep: 'p', state: 'STARTED', node: 'node-1', store: '2500000000' },
    { index: 'logstash-acme-2026.09.09', shard: '0', prirep: 'r', state: 'STARTED', node: 'node-2', store: '2500000000' },
    { index: 'logstash-beta-2026.09.09', shard: '0', prirep: 'r', state: 'UNASSIGNED',
      'unassigned.reason': 'NODE_LEFT', node: null, store: '0' },
    // A hidden (".") index: left out of the shard table until asked for, and counted as hidden.
    { index: '.kibana_1', shard: '0', prirep: 'p', state: 'STARTED', node: 'node-3', store: '120000', docs: '41' }])],
  [(u) => u.startsWith('/_cat/snapshots'), () => SNAPSHOTS.filter((s) => !deletedSnapshots.has(s.id))],
  [(u) => u.startsWith('/_cat/aliases'), () => ([{ alias: 'logstash', index: 'logstash-acme-2026.09.09', is_write_index: 'true' }])],
  [(u) => SNAPSHOT_STATUS.test(u), ({ url }) => snapshotStatus(url)],
  [(u) => /^\/_snapshot\/[^/]+\//.test(u), () => ({ snapshots: snapshotsLeft([
    // A good copy of every logstash index — but NOT of metrics-2026.09, which is therefore
    // "not in any snapshot" and must be ticked on purpose before it can be deleted.
    { snapshot: 'daily-1', state: 'SUCCESS',
      indices: INDICES.map((i) => i.index).filter((n) => n.startsWith('logstash-')),
      shards: { total: 10, successful: 10, failed: 0 }, failures: [],
      start_time_in_millis: Date.now() - 3600000, end_time_in_millis: Date.now() - 3300000,
      start_time: new Date(Date.now() - 3600000).toISOString(), end_time: new Date(Date.now() - 3300000).toISOString(),
      duration_in_millis: 300000, version: '8.13.4', include_global_state: false },
    // A PARTIAL snapshot that does list metrics-2026.09 — which must NOT count as a copy.
    { snapshot: 'daily-0', state: 'PARTIAL',
      indices: ['metrics-2026.09', 'logstash-acme-2026.09.09'],
      shards: { total: 10, successful: 8, failed: 2 },
      failures: [{ index: 'metrics-2026.09', shard_id: 0, reason: 'node left' }],
      start_time_in_millis: Date.now() - 90000000, end_time_in_millis: Date.now() - 89700000,
      start_time: new Date(Date.now() - 90000000).toISOString(), end_time: new Date(Date.now() - 89700000).toISOString(),
      duration_in_millis: 300000, version: '8.13.4', include_global_state: false },
  ]) })],
  [(u) => u === '/_snapshot' || u.startsWith('/_snapshot?'), () => ({
    daily: { type: 'fs', settings: { location: '/mnt/backups', compress: true } } })],
  [(u) => u.startsWith('/_slm/status'), () => ({ operation_mode: 'RUNNING' })],
  [(u) => u.startsWith('/_slm/stats'), () => ({ retention_runs: 3, retention_failed: 0 })],
  [(u) => u.startsWith('/_slm/policy'), ({ url }) => {
    const id = /^\/_slm\/policy\/([^/?]+)/.exec(url);
    const name = id ? decodeURIComponent(id[1]) : null;
    if (name && !slmPolicies.has(name)) return { error: { type: 'resource_not_found_exception', reason: `snapshot lifecycle policy or policies [${name}] not found` }, status: 404 };
    return slmAnswer(name);
  }],
  [(u) => u.startsWith('/_ilm/status'), () => ({ operation_mode: 'RUNNING' })],
  [(u) => u.startsWith('/_ilm/policy'), () => ({
    'logs-retention': {
      version: 3, modified_date_string: '2026-08-01T00:00:00Z',
      policy: { phases: {
        hot: { min_age: '0ms', actions: { rollover: { max_age: '1d' } } },
        warm: { min_age: '7d', actions: { forcemerge: { max_num_segments: 1 } } },
        delete: { min_age: '30d', actions: { delete: {} } },
      } },
    },
  })],
  // As ES answers it: the open indices the pattern matches, each with its uuid, and the
  // policy where it has one — an index without one keeps only its uuid.
  [(u) => /_settings\?filter_path=\*\.settings\.index\.lifecycle\.name/.test(u), ({ url: u }) => {
    const glob = decodeURIComponent(u.split('/')[1]);
    const re = new RegExp('^' + glob.split('*').map((x) => x.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*') + '$');
    const unmanaged = new Set((process.env.MOCK_ILM_UNMANAGED || '').split(',').filter(Boolean));
    return Object.fromEntries(INDICES.filter((i) => i.status === 'open' && re.test(i.index)).map((i) => [i.index,
      { settings: { index: { uuid: i.uuid, ...(unmanaged.has(i.index) ? {} : { lifecycle: { name: 'logs-retention' } }) } } }]));
  }],
  [(u) => u.includes('_ilm/explain'), () => ({ indices: { 'logstash-beta-2026.09.09': { step: 'ERROR' } } })],
  [(u) => u.startsWith('/_nodes/settings'), () => ({ nodes: { n1: { name: 'node-1',
    settings: { path: { repo: ['/mnt/backups'] } } } } })],
  // Three nodes, with what the Zabbix jump-host template reads: heap, uptime, CPU, disk, the
  // thread pools that reject work. node-3 is the busy one.
  // One dangling index, on node-3 (MOCK_DANGLING=33: that many, for the card's cap and its Show all dialog).
  [(u) => u.startsWith('/_dangling'), () => ({ _nodes: { total: 3, successful: 3, failed: 0 }, cluster_name: 'mock',
    dangling_indices: [{ index_name: 'logstash-old-2025.01.02', index_uuid: 'zmM4e0JtBkeUjiHD-MihPQ', creation_date_millis: 1735776000000, node_ids: ['Qw8nZc4Hn3fullNodeId00'] },
      ...Array.from({ length: Math.max(0, DANGLING - 1) }, (_, i) => ({ index_name: `logstash-lost-2025.02.${String(i + 1).padStart(2, '0')}`,
        index_uuid: `dangl${String(i).padStart(4, '0')}HD-MihPQxyz`, creation_date_millis: 1738368000000 + i * 86400000,
        node_ids: [i % 2 ? 'Qw8nZc4Hn3fullNodeId00' : 'unknownNodeId9999'] }))] })],
  [(u) => u.startsWith('/_nodes/stats'), () => ({ nodes: Object.fromEntries([['n1', 'node-1', 41, 22], ['n2', 'node-2', 57, 35], ['n3', 'node-3', 88, 71]]
    .map(([id, name, heap, cpu]) => [id, { name, jvm: { mem: { heap_used_percent: heap }, uptime_in_millis: 864e6 },
      os: { cpu: { percent: cpu } }, fs: { total: { total_in_bytes: 1e12, available_in_bytes: 4e11 } },
      // Counters that climb with the clock (42 searches and 300 documents a second across the
      // three nodes), so two readings make the rate the Clusters page's open row shows.
      // Searches take 40 ms each and 2 documents a second are deleted; the request breaker
      // trips once an hour on node-3 — so the Query pressure card has non-zero deltas too.
      indices: { search: { query_total: 1e6 + Math.floor(Date.now() / 1000) * 14, query_time_in_millis: 4e7 + Math.floor(Date.now() / 1000) * 14 * 40 },
                 indexing: { index_total: 5e7 + Math.floor(Date.now() / 1000) * 100, delete_total: 1e4 + Math.floor(Date.now() / 1000) * 2 } },
      // node-3's write queue stands at 5 on every reading: the "under pressure" rule has a case.
      thread_pool: { search: { queue: 0, rejected: 2 }, write: { queue: id === 'n3' ? 5 : 0, rejected: 7 }, get: { queue: 0, rejected: 0 } },
      breakers: { parent: { tripped: 0 }, request: { tripped: id === 'n3' ? Math.floor(Date.now() / 3600e3) : 0 }, fielddata: { tripped: 0 }, inflight_requests: { tripped: 0 } } }])) })],
  [(u) => u.startsWith('/_cluster/stats'), () => ({ indices: { count: INDICES.length, docs: { count: 5000 }, store: { size_in_bytes: 16e9 } },
    nodes: { count: { total: 3 }, versions: ['8.13.4'], jvm: { versions: [{ version: '21.0.2' }], max_uptime_in_millis: 864e6 },
      fs: { total_in_bytes: 3e12, available_in_bytes: 1.2e12 } } })],
  [(u) => u.startsWith('/_resolve/index'), () => ({ indices: INDICES.map((i) => ({ name: i.index })) })],
  [(u) => u.includes('/_settings'), () => ({ 'logstash-acme-2026.09.09': {
    settings: { 'index.number_of_replicas': '1', 'index.refresh_interval': '1s' } } })],
  // Field-volume aggregation: terms split by day, plus the day totals. One value spikes
  // on the latest complete day so the 40% rule has something to catch.
  // _bulk: echo back the shape the sink checks — item count and an errors flag.
  [(u) => u.includes('/_bulk'), ({ body }) => {
    const lines = String(body || '').split('\n').filter(Boolean);
    const n = Math.floor(lines.length / 2);
    return { took: 4, errors: false,
             items: Array.from({ length: n }, () => ({ index: { status: 201, result: 'created' } })) };
  }],
  [(u) => u.includes('/_search'), (hit) => {
    let body = {};
    try { body = JSON.parse(hit.body || '{}'); } catch { /* fall through to the hit list */ }

    // Indices › Documents (core/documents.js SEARCH_FLAGS): its address alone carries
    // allow_no_indices=true&expand_wildcards=open — a page of hits, or a field's top values.
    if (/[?&]allow_no_indices=true&expand_wildcards=open/.test(hit.url) || (body.aggs && body.aggs.top_values)) return docsSearch(hit.url, body);
    // The volume collector's one search per day (docs/VOLUME.md, "Collection" step 3).
    if (body.aggs && body.aggs.by_index) return volumeSearch(hit.url, body);
    // Volume by host: one composite page (docs/REPORT-TYPES.md "Collection").
    if (body.aggs && body.aggs.h && body.aggs.h.composite) return hostsComposite(body);
    // Log delay, the core's measurement: one composite page of devices.
    if (body.aggs && body.aggs.devices && body.aggs.devices.composite) return delayComposite(body);
    // Log delay, the browser's live check, against a large generated fleet.
    if (LD_DEVICES && body.aggs && body.aggs.devices && body.aggs.devices.terms) return delayTerms(body);

    // The close-up: the newest documents for one device, looked up by hostname or by
    // address. Answered from the same DEVICES table the aggregation uses, so the fixture
    // cannot tell one story per device in the fleet table and a different one here.
    const clauses = termClauses(body);
    if (clauses) {
      // src_hostname holds the name; src_ip holds the address. Asking the wrong field
      // for the wrong kind of value matches nothing, exactly as a real cluster would.
      const idx = DEVICES.findIndex(([name], i) => clauses.some(({ field, value }) =>
        (field === 'src_hostname' && value === name) || (field === 'src_ip' && value === `10.0.0.${i + 1}`)));
      if (idx < 0) {
        return { took: 2, timed_out: false, hits: { total: { value: 0, relation: 'eq' }, hits: [] } };
      }
      const [device, mins, logType, tag] = DEVICES[idx];
      const size = Math.min(Number(body.size) || 15, 50);
      const now = Date.now();
      const hits = Array.from({ length: size }, (_, n) => {
        const arrival = now - 60000 - n * 60000;
        // A little wobble, deterministic so a re-run says the same thing. The newest
        // document keeps the exact delay the fleet table reported for this device.
        const wobble = n === 0 ? 0 : ((n * 7) % 5) - 2;
        const event = arrival - (mins + wobble) * 60000;
        const src = {
          '@timestamp': new Date(arrival).toISOString(),
          ingested_time: new Date(event).toISOString(),
          src_hostname: device,
          src_ip: `10.0.0.${idx + 1}`,
          tag1: tag, fwdtag: `fwd-${tag}`, ClientID: tag.toUpperCase(),
          branch: tag === 'acme' ? 'HQ' : 'DR', log_type: logType, zone: tag === 'acme' ? 'dc1' : 'dc2',
        };
        // One parser miss, on the oldest document of one device: the UI must list it
        // rather than drop it, and must not count it as a zero delay.
        if (device === 'proxy-03' && n === size - 1) delete src.ingested_time;
        return { _index: `logstash-${tag}-2026.09.09`, _id: `${device}-${n}`, _source: src };
      });
      return { took: 4, timed_out: false,
               hits: { total: { value: 100 + Math.round(Math.abs(mins)), relation: 'eq' }, hits } };
    }
    // Log delay: terms on the device field with a top_hits sub-agg per bucket. Devices
    // are shaped to cover every status the classifier can produce, including the two that
    // are easy to get wrong — a negative delay (device clock ahead) and a delay sitting
    // exactly on a whole-hour boundary, which is what timezone misconfiguration looks like.
    // The log archive check's two searches (Zabbix ULM template): tag1 values, and which
    // tag x branch x day has logs — yesterday and the day before, for two tags.
    if (body.aggs && body.aggs.tags && body.aggs.tags.terms) {
      const day = (n) => { const d = new Date(Date.now() - n * 86400000); return `${d.getUTCFullYear()}.${d.getUTCMonth() + 1}.${d.getUTCDate()}`; };
      const days = { buckets: [1, 2].map((n) => ({ key_as_string: day(n), doc_count: 10 })) };
      const tags = [['acme', 'HQ'], ['beta', 'DR']].map(([key, branch]) => (body.aggs.tags.aggs
        ? { key, doc_count: 20, branches: { buckets: [{ key: branch, doc_count: 20, days }] } } : { key, doc_count: 20 }));
      return { took: 2, timed_out: false, hits: { total: { value: 0 }, hits: [] }, aggregations: { tags: { buckets: tags } } };
    }
    // Device count (the Zabbix devices templates): a cardinality on the same field.
    if (body.aggs && body.aggs.devices && body.aggs.devices.cardinality) {
      return { took: 3, timed_out: false, hits: { total: { value: 0 }, hits: [] },
               aggregations: { devices: { value: DEVICES.length } } };
    }
    // Log Delay › Live, "Fetch all devices in cluster": the devices seen in the 7 days before the
    // range, each with its newest arrival — every device of the range, and one silent for two days.
    if (body.aggs && body.aggs.devices && body.aggs.devices.aggs && body.aggs.devices.aggs.last) {
      const now = Date.now();
      const buckets = [...DEVICES.map(([device]) => ({ key: device, doc_count: 50, last: { value: now - 60000 } })),
        { key: 'old-sw-09', doc_count: 12, last: { value: now - 2 * 86400000 } }];
      return { took: 5, timed_out: false, hits: { total: { value: 0 }, hits: [] }, aggregations: { devices: { buckets, sum_other_doc_count: 0 } } };
    }
    if (body.aggs && body.aggs.devices) {
      const now = Date.now();
      const iso = (ms) => new Date(ms).toISOString();
      const buckets = DEVICES.map(([device, mins, logType, tag]) => {
        const arrival = now - 60000;
        const event = arrival - mins * 60000;
        return {
          key: device,
          doc_count: 100 + Math.round(Math.abs(mins)),
          latest: { hits: { total: { value: 1 }, hits: [{
            _index: 'logstash-acme-2026.09.09',
            _source: {
              '@timestamp': iso(arrival),
              ingested_time: iso(event),
              src_hostname: device,
              src_ip: `10.0.0.${DEVICES.findIndex((d) => d[0] === device) + 1}`,
              tag1: tag,
              fwdtag: `fwd-${tag}`,
              ClientID: tag.toUpperCase(),
              branch: tag === 'acme' ? 'HQ' : 'DR',
              log_type: logType,
              zone: tag === 'acme' ? 'dc1' : 'dc2',
            },
          }] } },
        };
      });
      return { took: 12, timed_out: false, hits: { total: { value: 0 }, hits: [] },
               aggregations: { devices: { buckets, sum_other_doc_count: 0 } } };
    }

    if (body.aggs && body.aggs.terms) {
      const DAYS = 14;
      // UTC midnight, as a real date_histogram buckets by default.
      const midnight = new Date(); midnight.setUTCHours(0, 0, 0, 0);
      const dayMs = (n) => midnight.getTime() - n * 86400000;
      // oldest -> newest, ending today
      const keys = Array.from({ length: DAYS + 1 }, (_, i) => dayMs(DAYS - i));
      const shape = { 'fw-edge-01': 1000, 'fw-core-02': 600, 'proxy-03': 300, 'vpn-04': 120 };
      const spikeOn = dayMs(1);          // yesterday: the latest complete day
      const buckets = Object.entries(shape).map(([key, base]) => ({
        key,
        doc_count: base * DAYS,
        per_day: { buckets: keys.map((k) => ({
          key: k,
          // fw-edge-01 triples yesterday; everything else stays flat.
          doc_count: k === spikeOn && key === 'fw-edge-01' ? base * 3
                   : k === midnight.getTime() ? Math.round(base / 4)   // today is partial
                   : base,
        })) },
      }));
      const totalPerDay = keys.map((k) => ({
        key: k,
        doc_count: buckets.reduce((s, b) => s + (b.per_day.buckets.find((x) => x.key === k) || {}).doc_count, 0),
      }));
      return { took: 5, timed_out: false, hits: { total: { value: 0 }, hits: [] },
               aggregations: { terms: { buckets }, per_day_total: { buckets: totalPerDay } } };
    }
    // Live logs: the newest documents, one per device, with the fields a delay is read from (the
    // Log Delay page's columns) — and one plain document that carries none of them.
    const now = Math.floor(Date.now() / 1000) * 1000;
    const docs = DEVICES.map(([device, mins, logType, tag], i) => ({
      _index: `logstash-${tag}-2026.09.09`, _id: `live-${i}`,
      _source: { '@timestamp': new Date(now - i * 1000).toISOString(), ingested_time: new Date(now - i * 1000 - mins * 60000).toISOString(),
        src_hostname: device, src_ip: `10.0.0.${i + 1}`, ClientID: tag.toUpperCase(), zone: tag === 'acme' ? 'dc1' : 'dc2', tag1: tag,
        parser_tag: `${logType}-grok`, fwd_tag: `fwd-${tag}`, log_type: logType, message: `${device}: ${logType} event ${i + 1}` },
    }));
    docs.push({ _index: 'logstash-acme-2026.09.09', _id: 'plain', _source: { '@timestamp': new Date(now - 9000).toISOString(), message: 'hello' } });
    const size = Math.min(Number(body.size) || 10, docs.length);
    return { took: 3, hits: { total: { value: docs.length }, hits: docs.slice(0, size) }, aggregations: { over_time: { buckets: [
      // Real Elasticsearch always buckets the range (min_doc_count 0 + extended_bounds); the
      // hits above are within the last few seconds, so one bucket at the current minute holds them.
      { key: Math.floor(Date.now() / 60000) * 60000, doc_count: docs.length },
    ] } } };
  }],
];

/**
 * What this fixture pretends to have mapped.
 *
 * Deliberately a parsed-log shape rather than the Filebeat ECS the dev cluster ships, so
 * the delay preflight has something it can say yes to. `parser_tag` is left out on
 * purpose: a metadata field that is absent is a real case and the page reports it
 * without refusing the whole analysis.
 */
const FIELD_TYPES = {
  '@timestamp': 'date',
  ingested_time: 'date',
  'src_hostname.keyword': 'keyword',
  src_ip: 'ip',
  'tag1.keyword': 'keyword',
  'fwdtag.keyword': 'keyword',
  ClientID: 'keyword',
  'branch.keyword': 'keyword',
  'log_type.keyword': 'keyword',
  // What the volume collector resolves (docs/VOLUME.md, "Settings"): tag1 is text with a
  // keyword under it, so the core must pick tag1.keyword; the forwarder is fwdtag (fwd_tag
  // is absent, so the row's first name misses); event_logsize is the numeric Event size.
  // sub_size is left out on purpose: Sub size stays "not measured", never 0.
  tag1: 'text',
  fwdtag: 'keyword',
  src_hostname: 'keyword',
  event_logsize: 'long',
  log_type: 'keyword',
  // Volume by host's metadata (docs/REPORT-TYPES.md): branch is text with a keyword under
  // it; zone and ClientName are keywords; the rest of the script's list is absent, so the
  // sheet names them once as "not in the mapping". fwd_log_size is the forwarded size.
  branch: 'text',
  zone: 'keyword',
  ClientName: 'keyword',
  fwd_log_size: 'long',
};

/** The log delay fleet, sorted by name: the generated one (MOCK_LD_DEVICES) or the six DEVICES. */
let ldFleet = null;
function delayFleet() {
  if (ldFleet) return ldFleet;
  if (!LD_DEVICES) {
    ldFleet = DEVICES.map(([device, mins, logType, tag], i) => ({ device, mins, eventField: 'ingested_time', zone: tag === 'acme' ? 'dc1' : 'dc2', tag1: logType, docs: 100 + Math.round(Math.abs(mins)), i }));
  } else {
    const tags = ['firewall', 'proxy', 'switch'];
    ldFleet = Array.from({ length: LD_DEVICES }, (_, k) => {
      const i = k + 1;
      const mins = i % 97 === 0 ? -37 : i % 50 === 0 ? 95 : i % 20 === 0 ? 41 : i % 33 === 0 ? null : (i % 7);
      return { device: `dev-${String(i).padStart(6, '0')}`, mins, eventField: i % 2 ? 'event_created' : 'ingested_time',
               zone: `dc${(i % 4) + 1}`, tag1: tags[i % 3], docs: 10 + (i % 90), i };
    });
  }
  ldFleet.sort((a, b) => (a.device < b.device ? -1 : a.device > b.device ? 1 : 0));
  return ldFleet;
}

/** The newest document of one device, as top_hits returns it. */
function delayHit(d, now) {
  const arrival = now - 60000;
  const src = { '@timestamp': new Date(arrival).toISOString(), src_hostname: d.device, src_ip: `10.0.${Math.floor(d.i / 250)}.${d.i % 250}`,
                tag1: d.tag1, Zone: d.zone, fwd_tag: `fwd-${d.zone}`, parser_tag: `parser-${d.tag1}`, fwdtag: `fwd-${d.zone}`, ClientID: 'ACME', branch: 'HQ', log_type: d.tag1 };
  if (d.mins !== null) src[d.eventField] = new Date(arrival - (d.mins + LD_TZ_OFFSET_MIN) * 60000).toISOString();
  return { hits: { total: { value: 1 }, hits: [{ _index: 'logstash-acme-2026.09.09', _source: src }] } };
}

/** A `term` on the device field in the query's filters (a run scoped to one device). */
function deviceTerm(body) {
  for (const f of (((body.query || {}).bool || {}).filter) || []) {
    if (f.term) return String(Object.values(f.term)[0]);
  }
  return null;
}

/** The core's page: `size` devices after `after.d`, `after_key` the last one's. */
function delayComposite(body) {
  const comp = body.aggs.devices.composite;
  const size = Math.max(1, Math.min(10000, Number(comp.size) || 10));
  const after = comp.after && comp.after.d;
  const only = deviceTerm(body);
  const now = Date.now();
  const fleet = delayFleet().filter((d) => (only === null || d.device === only) && (after == null || d.device > after));
  const page = fleet.slice(0, size);
  const buckets = page.map((d) => ({ key: { d: d.device }, doc_count: d.docs, latest: delayHit(d, now) }));
  const devices = { buckets };
  if (page.length) devices.after_key = { d: page[page.length - 1].device };
  const aggregations = { devices };
  if (body.aggs.no_device) aggregations.no_device = { doc_count: LD_DEVICES ? 3 : 0 };
  return { took: 9, timed_out: false, _shards: { total: 1, successful: 1, failed: 0 }, hits: { total: { value: 0 }, hits: [] }, aggregations };
}

/** The browser's live check: the most documents first, cut at `size` (its 500). */
function delayTerms(body) {
  const size = Math.max(1, Math.min(10000, Number(body.aggs.devices.terms.size) || 10));
  const now = Date.now();
  const all = [...delayFleet()].sort((a, b) => b.docs - a.docs || (a.device < b.device ? -1 : 1));
  const top = all.slice(0, size);
  return { took: 12, timed_out: false, hits: { total: { value: 0 }, hits: [] },
           aggregations: { devices: { buckets: top.map((d) => ({ key: d.device, doc_count: d.docs, latest: delayHit(d, now) })),
                                      sum_other_doc_count: all.slice(size).reduce((n, d) => n + d.docs, 0) } } };
}

/**
 * Volume by host (docs/REPORT-TYPES.md "Collection"): the composite aggregation over
 * `_index` × source host, paged by `after_key`, for the volume indices the query names.
 * Each index's documents are spread over the DEVICES, plus a missing-host bucket; ClientID
 * is the device's tag upper-cased except on one device (`__missing__`, so the report's fill
 * has a case), branch HQ/DR with one device missing (so `DC` shows).
 */
function hostsComposite(body) {
  const q = body.query || {};
  const named = (q.terms && q.terms._index) || (q.bool && q.bool.should && q.bool.should[0] && q.bool.should[0].terms
    && q.bool.should[0].terms._index) || [];
  const comp = body.aggs.h.composite;
  const size = Number(comp.size) || 1000;
  const after = comp.after || null;
  const aggs = body.aggs.h.aggs || {};
  const rows = [];
  for (const i of VOLUME_INDICES.filter((x) => named.includes(x.index))) {
    const docs = Number(i['docs.count']) || 0;
    const day = (/(\d{4})\.(\d{2})\.(\d{2})/.exec(i.index) || []).slice(1).join('-');
    const per = eventBytesPer(day);
    const hosts = [[null, 0.02, 'none'], ...DEVICES.map(([name, , , tag], k) => [name, (6 - k) / 21 * 0.98, tag])];
    for (const [host, share, tag] of hosts) {
      const n = Math.round(docs * share);
      const meta = {
        ClientID: host === 'vpn-04' || host === null ? '__missing__' : String(tag).toUpperCase(),
        'branch.keyword': host === 'switch-05' || host === null ? null : (tag === 'acme' ? 'HQ' : 'DR'),
        zone: 'z1', ClientName: host === null ? null : `${tag} ltd`,
      };
      rows.push({ i: i.index, h: host, n, ev: n * per, sub: Math.round(n * per * 0.9), meta });
    }
  }
  const cmp = (a, b) => (a.i < b.i ? -1 : a.i > b.i ? 1 : (a.h === b.h ? 0 : a.h === null ? -1 : b.h === null ? 1 : a.h < b.h ? -1 : 1));
  rows.sort(cmp);
  const start = after ? rows.findIndex((r) => cmp(r, { i: after.i, h: after.h === undefined ? null : after.h }) > 0) : 0;
  const page = (start < 0 ? [] : rows.slice(start)).slice(0, size).map((r) => {
    const b = { key: { i: r.i, h: r.h }, doc_count: r.n };
    if (aggs.ev) b.ev = { value: r.ev };
    if (aggs.m_ev) b.m_ev = { doc_count: 0 };
    if (aggs.sub) b.sub = { value: aggs.sub.sum && aggs.sub.sum.field === 'fwd_log_size' ? r.sub : 0 };
    for (const [name, a] of Object.entries(aggs)) {
      if (!name.startsWith('md') || !a.terms) continue;
      const v = r.meta[a.terms.field];
      b[name] = { buckets: v ? [{ key: v, doc_count: r.n }] : [] };
    }
    return b;
  });
  const h = { buckets: page };
  if (page.length) h.after_key = page[page.length - 1].key;
  return { took: 3, timed_out: false, _shards: { total: 1, successful: 1, failed: 0 }, hits: { total: { value: 0 }, hits: [] },
           aggregations: { h } };
}

/**
 * The values each volume field holds, with their weights. Shares are the same every day
 * apart from a per-date wobble, so the breakdown and the "top" columns are stable.
 */
const VOLUME_VALUES = {
  tag1: [['acme', 5], ['beta', 3], ['gamma', 1]],
  fwdtag: [['fwd-acme', 6], ['fwd-beta', 3]],
  src_hostname: DEVICES.map(([name], i) => [name, 6 - i]),
  src_ip: DEVICES.map((_, i) => [`10.0.0.${i + 1}`, 6 - i]),
  log_type: [['firewall', 5], ['proxy', 2], ['vpn', 1], ['syslog', 2]],
  event_logsize: [],
};
/** Bytes per event, per day: what `sum(event_logsize)` adds up to. */
const eventBytesPer = (ymd) => Math.round(560 * wobble(ymd, 'ev'));

/**
 * One day's volume search, answered as Elasticsearch would: the total, the sums, a bucket
 * per index, and for each `f_<row>` terms agg the top values with `ev`/`sub` sums, and for
 * each `m_<row>` the documents without the field. Sums are asked only for resolved fields,
 * and a sum on an unmapped field is 0 in a real cluster, so that is what comes back here.
 */
function volumeSearch(url, body) {
  const target = decodeURIComponent(url.split('?')[0].split('/')[1] || '');
  const keep = globTest(target);
  const day = (/(\d{4})\.(\d{2})\.(\d{2})/.exec(target) || []).slice(1).join('-');
  const idx = [...INDICES, ...VOLUME_INDICES].filter((i) => i.status === 'open' && keep(i.index));
  const per = eventBytesPer(day);
  const docsOf = (i) => Number(i['docs.count']) || 0;
  const total = idx.reduce((s, i) => s + docsOf(i), 0);
  const subs = (aggs, docs) => {
    const out = {};
    if (aggs && aggs.ev) out.ev = { value: aggs.ev.sum && aggs.ev.sum.field === 'event_logsize' ? docs * per : 0 };
    if (aggs && aggs.sub) out.sub = { value: 0 };
    return out;
  };
  const aggregations = { ...subs(body.aggs, total) };
  aggregations.by_index = { doc_count_error_upper_bound: 0, sum_other_doc_count: 0,
    buckets: idx.map((i) => ({ key: i.index, doc_count: docsOf(i), ...subs(body.aggs.by_index.aggs, docsOf(i)) })) };
  for (const [name, agg] of Object.entries(body.aggs)) {
    if (name.startsWith('f_') && agg.terms) {
      const field = String(agg.terms.field || '').replace(/\.keyword$/, '');
      const values = VOLUME_VALUES[field] || [];
      const weights = values.map(([v, w]) => [v, w * wobble(day, `${field}|${v}`)]);
      const sumW = weights.reduce((s, [, w]) => s + w, 0) || 1;
      const present = Math.round(total * 0.97);
      let left = present;
      const all = weights.map(([v, w], k) => {
        const n = k === weights.length - 1 ? left : Math.round((present * w) / sumW);
        left -= n;
        return { key: v, doc_count: Math.max(0, n) };
      }).sort((a, b) => b.doc_count - a.doc_count);
      const size = Number(agg.terms.size) || 10;
      const top = all.slice(0, size);
      aggregations[name] = { doc_count_error_upper_bound: 0,
        sum_other_doc_count: all.slice(size).reduce((s, b) => s + b.doc_count, 0),
        buckets: top.map((b) => ({ ...b, ...subs(agg.aggs, b.doc_count) })) };
    } else if (name.startsWith('m_') && agg.missing) {
      const field = String(agg.missing.field || '').replace(/\.keyword$/, '');
      const missing = VOLUME_VALUES[field] && VOLUME_VALUES[field].length ? total - Math.round(total * 0.97) : total;
      aggregations[name] = { doc_count: missing, ...subs(agg.aggs, missing) };
    }
  }
  return { took: 9, timed_out: false, _shards: { total: idx.length, successful: idx.length, skipped: 0, failed: 0 },
    hits: { total: { value: total, relation: 'eq' }, max_score: null, hits: [] }, aggregations };
}

// The task list. Two long searches are always "running": one is ours — it carries the last
// X-Opaque-Id this fixture was sent, so the Tasks panel can tell our query from a stranger's
// — and one is somebody else's. `detailed` gives each its description with the query
// (`source[...]`), as Elasticsearch does: Jobs › Slow searches now shows it (SLOW_SEARCHES). POST /_tasks/<id>/_cancel removes it from the listing, so
// "cancelled and still there" means the app, not the fixture.
const seenOpaqueIds = [];
const cancelledTasks = new Set();
/** `DELETE /<index>` that ran to its answer, in order (GET /_mock/index-deletes). */
const indexDeletes = [];
function tasksListing() {
  const ours = seenOpaqueIds.length ? seenOpaqueIds[seenOpaqueIds.length - 1] : 'elasticpro/mock/page:indices/mock-prod/1';
  const all = {
    'node-1:4711': { node: 'node-1', id: 4711, type: 'transport', action: 'indices:data/read/search', description: 'indices[logstash-*], search_type[QUERY_THEN_FETCH], source[{"size":0,"aggs":{"by_host":{"terms":{"field":"host.keyword","size":50000}}}}]',
      start_time_in_millis: Date.now() - 95_000, running_time_in_nanos: 95_000_000_000, cancellable: true, headers: { 'X-Opaque-Id': ours } },
    'node-1:4712': { node: 'node-1', id: 4712, type: 'transport', action: 'indices:data/read/search', description: 'indices[metrics-*], search_type[QUERY_THEN_FETCH], source[{"query":{"query_string":{"query":"*error*"}},"sort":[{"@timestamp":"desc"}]}]',
      start_time_in_millis: Date.now() - 42_000, running_time_in_nanos: 42_000_000_000, cancellable: true, headers: { 'X-Opaque-Id': 'kibana-reporting-7f3a' } },
  };
  const tasks = Object.fromEntries(Object.entries(all).filter(([id]) => !cancelledTasks.has(id)));
  return { nodes: { 'node-1': { name: 'node-1', transport_address: '127.0.0.1:9300', tasks } } };
}
routes.unshift([(u) => u.startsWith('/_tasks?') || u === '/_tasks', () => tasksListing()]);
// `<target>/_mapping`: the one shape above for every open index the target names (the documents
// view merges them), so a pattern over a hundred daily indices answers as a cluster would.
routes.unshift([(u) => /^\/[^/]+\/_mapping(\?|$)/.test(u), ({ url }) =>
  Object.fromEntries(openTargets(targetOf(url)).map((n) => [n, { mappings: { properties: DOC_PROPS } }]))]);

// The listings that grow with the index count, at MOCK_INDICES. Generated once: the shapes
// are Elasticsearch's, the sizes are a large production cluster's.
if (SCALE) {
  const names = INDICES.map((i) => i.index);
  const SNAP_INDICES = Number(process.env.MOCK_SNAP_INDICES) || 200;
  const shards = names.flatMap((n, i) => ['p', 'r'].map((prirep) => ({
    index: n, shard: '0', prirep, state: 'STARTED', node: `node-${(i + (prirep === 'r' ? 1 : 0)) % 3 + 1}`,
    store: String(5e7 + i * 999), docs: String(100000 + i), 'unassigned.reason': null })));
  const verbose = SNAPSHOTS.slice(0, 500).map((s, k) => ({
    snapshot: s.id, uuid: `snap-uuid-${k}`, repository: 'daily', state: s.status,
    indices: names.slice((k * 7) % Math.max(1, names.length - SNAP_INDICES), (k * 7) % Math.max(1, names.length - SNAP_INDICES) + SNAP_INDICES),
    data_streams: [], include_global_state: false,
    shards: { total: SNAP_INDICES, successful: SNAP_INDICES, failed: 0 }, failures: [],
    start_time_in_millis: Number(s.start_epoch) * 1000, end_time_in_millis: Number(s.end_epoch) * 1000,
    start_time: new Date(Number(s.start_epoch) * 1000).toISOString(), end_time: new Date(Number(s.end_epoch) * 1000).toISOString(),
    duration_in_millis: 300000, version: '8.13.4', version_id: 8130499 }));
  const policies = Object.fromEntries(TENANTS.map((t) => [`logs-${t}`, {
    version: 3, modified_date: '2026-08-01T00:00:00Z',
    policy: { phases: { hot: { min_age: '0ms', actions: { rollover: { max_age: '1d', max_primary_shard_size: '50gb' } } },
      warm: { min_age: '7d', actions: { forcemerge: { max_num_segments: 1 }, shrink: { number_of_shards: 1 } } },
      delete: { min_age: '30d', actions: { delete: { delete_searchable_snapshot: true } } } } },
    in_use_by: { indices: names.filter((n) => n.includes(`-${t}-`)), data_streams: [], composable_templates: [`logs-${t}`] } }]));
  const errors = Object.fromEntries(names.filter((_, i) => i % 20 === 0).map((n) => [n, {
    index: n, managed: true, policy: 'logs-acme', lifecycle_date_millis: Date.now() - DAY, age: '1d',
    phase: 'warm', action: 'shrink', step: 'ERROR', failed_step: 'shrink',
    step_info: { type: 'illegal_argument_exception', reason: `index [${n}] cannot be shrunk: not enough nodes with the required attributes` },
    phase_execution: { policy: 'logs-acme', version: 3, modified_date_in_millis: Date.now() - 30 * DAY } }]));
  routes.unshift(
    [(u) => u.startsWith('/_cat/shards'), ({ url }) => catProject(url, shards)],
    [(u) => SNAPSHOT_STATUS.test(u), ({ url }) => snapshotStatus(url)],
    [(u) => /^\/_snapshot\/[^/]+\//.test(u), () => { const left = snapshotsLeft(verbose); return { snapshots: left, total: left.length, remaining: 0 }; }],
    [(u) => u.startsWith('/_ilm/policy'), () => policies],
    [(u) => u.includes('_ilm/explain'), () => ({ indices: errors })],
  );
}
// Scaled bodies are the same every time, and big: serialised once each.
const memo = new Map();
const memoable = (u) => SCALE && u !== '/' && !u.startsWith('/_tasks') && !u.startsWith('/_cluster/settings') && !u.includes('_template') && !u.includes('_search') && !u.includes('_bulk')
  // Answers a write can change are worked out each time: the SLM policies, and the snapshot listings once one was deleted.
  && !u.startsWith('/_slm/policy') && !(deletedSnapshots.size && (u.startsWith('/_cat/snapshots') || u.startsWith('/_snapshot/')));
// The native realm, as Elasticsearch answers it: a map of username → user. (Without this the
// fixture's generic acknowledgement stood in for it, which is not a shape a cluster sends.)
routes.unshift([(u) => u.split('?')[0] === '/_security/user', () => ({
  elastic: { username: 'elastic', roles: ['superuser'], full_name: null, email: null, metadata: { _reserved: true }, enabled: true },
  kibana_system: { username: 'kibana_system', roles: ['kibana_system'], metadata: { _reserved: true }, enabled: true },
  'log-reader': { username: 'log-reader', roles: ['viewer'], full_name: 'Log reader', email: 'logs@example.test', metadata: {}, enabled: true },
})]);

routes.unshift([(u) => u.split('?')[0] === '/_security/role', () => ({
  superuser: { cluster: ['all'], indices: [{ names: ['*'], privileges: ['all'], allow_restricted_indices: false }], run_as: ['*'], metadata: { _reserved: true }, transient_metadata: { enabled: true } },
  viewer: { cluster: ['monitor'], indices: [{ names: ['logs-*', 'metrics-*'], privileges: ['read', 'view_index_metadata'] }], run_as: [], metadata: { description: 'Read logs and metrics' } },
  'ingest-writer': { cluster: ['monitor', 'manage_ingest_pipelines'], indices: [{ names: ['logs-app-*'], privileges: ['create_index', 'write'] }], run_as: ['log-reader'], metadata: {} },
})]);

// Templates. Index templates are the one kind whose writes this fixture honours: a saved
// template that does not show up when the list is read again looks exactly like a page
// that forgot to save, and that is the confusion the snapshot deletes above already cost.
// In memory only — restarting the mock puts the starting four back.
const indexTemplates = new Map([
  ['logs-app', { index_patterns: ['logs-app-*'], priority: 200, composed_of: ['base-settings'],
    template: { settings: { index: { number_of_replicas: '1', refresh_interval: '5s' } },
      mappings: { properties: { message: { type: 'text' }, level: { type: 'keyword' } } },
      aliases: { 'logs-app': {} } },
    version: 3, _meta: { description: 'application logs' } }],
  ['logstash', { index_patterns: ['logstash-*'], priority: 100, composed_of: ['base-settings', 'base-mappings'],
    template: { settings: { index: { number_of_shards: '1' } } }, version: 1 }],
  ['.ilm-history-7', { index_patterns: ['ilm-history-7*'], priority: 2147483647, composed_of: [],
    template: { settings: { index: { hidden: 'true', lifecycle: { name: 'ilm-history-ilm-policy' } } } },
    data_stream: { hidden: true, allow_custom_routing: false }, version: 7,
    _meta: { description: 'index template for ILM history indices', managed: true } }],
  // A data stream catch-all under logs-app, so simulating a logs-app index has something
  // in `overlapping`.
  ['logs-default', { index_patterns: ['logs-*'], priority: 50, composed_of: ['base-mappings'],
    template: { mappings: { properties: { '@timestamp': { type: 'date' } } } },
    data_stream: { hidden: false, allow_custom_routing: false } }],
]);
const COMPONENT_TEMPLATES = {
  'base-settings': { template: { settings: { index: { number_of_replicas: '1', codec: 'best_compression' } } }, version: 2 },
  'base-mappings': { template: { mappings: { properties: { '@timestamp': { type: 'date' }, host: { properties: { name: { type: 'keyword' } } } } } }, version: 1 },
};
const LEGACY_TEMPLATES = {
  'old-logstash': { order: 0, index_patterns: ['logstash-*'], settings: { index: { number_of_shards: '1' } },
    mappings: { properties: { message: { type: 'text' } } }, aliases: {}, version: 1 },
};
const tplPath = (u) => decodeURIComponent(u.split('?')[0].split('/')[2] || '');
const listIndexTemplates = (only) => ({ index_templates: [...indexTemplates.entries()]
  .filter(([name]) => !only || only.split(',').some((p) => new RegExp(`^${p.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*')}$`).test(name)))
  .map(([name, index_template]) => ({ name, index_template })) });
const wild = (p, n) => new RegExp(`^${String(p).replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*')}$`).test(n);
/** What _simulate_index answers: the winner's resolved template, and the rest that match. */
function simulateIndex(indexName) {
  const matching = [...indexTemplates.entries()].filter(([, t]) => [].concat(t.index_patterns).some((p) => wild(p, indexName)))
    .sort(([, a], [, b]) => (b.priority || 0) - (a.priority || 0));
  if (!matching.length) return { template: { settings: {}, mappings: {}, aliases: {} }, overlapping: [] };
  const [, win] = matching[0];
  const settings = {}; let mappings = { properties: {} };
  for (const c of win.composed_of || []) {
    const ct = (COMPONENT_TEMPLATES[c] || {}).template || {};
    Object.assign(settings, ((ct.settings || {}).index) || {});
    Object.assign(mappings.properties, ((ct.mappings || {}).properties) || {});
  }
  Object.assign(settings, (((win.template || {}).settings || {}).index) || {});
  Object.assign(mappings.properties, (((win.template || {}).mappings || {}).properties) || {});
  return { template: { settings: { index: settings }, mappings, aliases: (win.template || {}).aliases || {} },
    overlapping: matching.slice(1).map(([name, t]) => ({ name, index_patterns: [].concat(t.index_patterns) })) };
}
routes.unshift(
  [(u) => u === '/_index_template' || u.startsWith('/_index_template?'), () => listIndexTemplates()],
  [(u) => /^\/_index_template\/[^_/?][^/?]*/.test(u), ({ url }) => {
    const name = tplPath(url);
    const out = listIndexTemplates(name);
    return out.index_templates.length ? out : { error: { type: 'resource_not_found_exception', reason: `index template matching [${name}] not found` }, status: 404 };
  }],
  [(u) => u === '/_component_template' || u.startsWith('/_component_template?'), () => ({
    component_templates: Object.entries(COMPONENT_TEMPLATES).map(([name, component_template]) => ({ name, component_template })) })],
  [(u) => u === '/_template' || u.startsWith('/_template?'), () => LEGACY_TEMPLATES],
);

// Across every port this process serves: what a whole fleet is holding at once.
const all = { now: 0, peak: 0 };
function serve(port) {
const gauge = { port, now: 0, peak: 0, total: 0, rejected429: 0 };
http.createServer((req, res) => {
  let body = '';
  req.on('data', (d) => (body += d));
  req.on('end', () => {
    const url = req.url;
    res.setHeader('content-type', 'application/json');
    if (url === '/_mock/stats') return res.end(JSON.stringify({ ...gauge, fleetNow: all.now, fleetPeak: all.peak }));
    if (url === '/_mock/index-deletes') return res.end(JSON.stringify(indexDeletes));
    if (url === '/_mock/reset' && req.method === 'POST') {
      Object.assign(gauge, { peak: gauge.now, total: 0, rejected429: 0 });
      all.peak = all.now;
      return res.end(JSON.stringify(gauge));
    }
    // Held from here until the answer is written or the client lets go.
    gauge.now++; gauge.total++; all.now++;
    if (gauge.now > gauge.peak) gauge.peak = gauge.now;
    if (all.now > all.peak) all.peak = all.now;
    let held = true;
    const release = () => { if (held) { held = false; gauge.now--; all.now--; } };
    res.on('finish', release);
    res.on('close', release);
    const slowSearch = SEARCH_DELAY && /\/_search(\?|$)/.test(url) ? SEARCH_DELAY.lo + Math.random() * (SEARCH_DELAY.hi - SEARCH_DELAY.lo) : 0;
    const slowDelete = req.method === 'DELETE' && /^\/slow-[^/?]*(\?|$)/.test(url) ? 600 : 0;
    const delay = LATENCY_MS + (JITTER_MS ? Math.random() * JITTER_MS : 0) + slowSearch + slowDelete;
    const answer = () => handle(req, res, url, body, port);
    if (RATE_429 && Math.random() < RATE_429) {
      gauge.rejected429++;
      res.statusCode = 429;
      return setTimeout(() => res.end(JSON.stringify({ error: { type: 'es_rejected_execution_exception', reason: 'rejected execution (mock)' }, status: 429 })), delay);
    }
    if (delay) setTimeout(answer, delay); else answer();
  });
// Loopback by default, and that default is deliberate: a fixture that answers anything
// on every interface is one an unrelated thing on the network can find and believe. Set
// MOCK_BIND=0.0.0.0 only to let a container reach it — which is what verifying the
// hosted stack against it needs, and nothing else should.
}).listen(port, bind, () => console.log(`mock elasticsearch on http://${bind}:${port}`));
}

function handle(req, res, url, body, port) {
    if (res.writableEnded || res.destroyed) return;
    const opaque = req.headers['x-opaque-id'];
    if (opaque) { seenOpaqueIds.push(opaque); if (seenOpaqueIds.length > 50) seenOpaqueIds.shift(); }
    const cancel = req.method === 'POST' && /^\/_tasks\/([^/?]+)\/_cancel/.exec(url);
    if (cancel) {
      const id = decodeURIComponent(cancel[1]);
      cancelledTasks.add(id);
      return res.end(JSON.stringify({ node_failures: [], nodes: { 'node-1': { name: 'node-1', tasks: { [id]: { cancelled: true } } } } }));
    }
    // POST _cluster/allocation/explain names the shard in its body and changes nothing: routed like a read.
    if (req.method !== 'GET' && req.method !== 'HEAD' && !url.includes('_search') && !url.includes('_bulk') && !url.startsWith('/_cluster/allocation/explain')) {
      // DELETE /_snapshot/<repo>/<name>[,<name>...] really removes them from the listing, so
      // "deleted it and it is still there" means the app, not the fixture. Everything else
      // stays a no-op.
      const bare = url.split('?')[0];
      if (req.method === 'PUT' && bare === '/_cluster/settings') { putClusterSettings(body); return res.end(JSON.stringify({ acknowledged: true, persistent: nestSettings(clusterSettings.persistent), transient: nestSettings(clusterSettings.transient) })); }
      const sim = req.method === 'POST' && /^\/_index_template\/_simulate_index\/([^/]+)$/.exec(bare);
      if (sim) return res.end(JSON.stringify(simulateIndex(decodeURIComponent(sim[1]))));
      const tpl = /^\/_index_template\/([^_/][^/]*)$/.exec(bare);
      if (tpl && req.method === 'PUT') {
        let parsed = null;
        try { parsed = JSON.parse(body || 'null'); } catch { /* answered below */ }
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
          res.statusCode = 400;
          return res.end(JSON.stringify({ error: { type: 'parse_exception', reason: 'request body is required' }, status: 400 }));
        }
        indexTemplates.set(decodeURIComponent(tpl[1]), parsed);
        return res.end(JSON.stringify({ acknowledged: true }));
      }
      if (tpl && req.method === 'DELETE') {
        const name = decodeURIComponent(tpl[1]);
        if (!indexTemplates.has(name)) {
          res.statusCode = 404;
          return res.end(JSON.stringify({ error: { type: 'resource_not_found_exception', reason: `index_template [${name}] missing` }, status: 404 }));
        }
        indexTemplates.delete(name);
        return res.end(JSON.stringify({ acknowledged: true }));
      }
      // An SLM policy: PUT replaces it (a body with a schedule and a repository), DELETE removes it.
      const slm = /^\/_slm\/policy\/([^/_][^/]*)$/.exec(bare);
      if (slm && (req.method === 'PUT' || req.method === 'DELETE')) {
        const id = decodeURIComponent(slm[1]);
        if (req.method === 'DELETE') {
          if (!slmPolicies.has(id)) {
            res.statusCode = 404;
            return res.end(JSON.stringify({ error: { type: 'resource_not_found_exception', reason: `snapshot lifecycle policy not found: ${id}` }, status: 404 }));
          }
          slmPolicies.delete(id);
          return res.end(JSON.stringify({ acknowledged: true }));
        }
        let parsed = null;
        try { parsed = JSON.parse(body || 'null'); } catch { /* answered below */ }
        if (!parsed || typeof parsed !== 'object' || !parsed.schedule || !parsed.repository) {
          res.statusCode = 400;
          return res.end(JSON.stringify({ error: { type: 'action_request_validation_exception', reason: 'Validation Failed: schedule and repository are required' }, status: 400 }));
        }
        slmPolicies.set(id, { version: ((slmPolicies.get(id) || {}).version || 0) + 1, policy: parsed });
        return res.end(JSON.stringify({ acknowledged: true }));
      }
      // An index (or several, `a,b`): recorded, so a check can tell what reached the cluster.
      const idxDel = req.method === 'DELETE' && /^\/([^_/][^/]*)$/.exec(bare);
      if (idxDel) indexDeletes.push(...decodeURIComponent(idxDel[1]).split(',').filter(Boolean));
      // Several at once (`a,b,c`, or `a%2Cb`), as Elasticsearch takes them.
      const del = req.method === 'DELETE' && /^\/_snapshot\/[^/]+\/[^/?]+/.exec(bare);
      if (del) {
        for (const name of decodeURIComponent(del[0].split('/')[3]).split(',')) {
          if (name && name !== '_all') { deletedSnapshots.add(name); }
        }
      }
      return res.end(JSON.stringify({ acknowledged: true }));   // fixture: other writes are no-ops
    }
    // GET `<index>/_doc/<id>` (the REST console's Open in REST): the document as it is now, or a 404.
    if (req.method === 'GET') {
      const dg = docRequest(url);
      if (dg) { res.statusCode = dg.status; return res.end(JSON.stringify(dg.body)); }
    }
    if (memoable(url) && memo.has(url)) return res.end(memo.get(url));
    const hit = routes.find(([match]) => match(url));
    const out = hit ? hit[1]({ body, url, port }) : { acknowledged: true, url };
    // A route answering an Elasticsearch error shape gets that error's HTTP status too.
    if (out && out.error && typeof out.status === 'number') res.statusCode = out.status;
    const text = JSON.stringify(out);
    if (memoable(url) && res.statusCode === 200) memo.set(url, text);
    res.end(text);
}

for (const p of ports) serve(p);
