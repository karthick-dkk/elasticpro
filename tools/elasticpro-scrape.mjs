#!/usr/bin/env node
/**
 * Evaluate the automation rules with no browser and print a document Zabbix can poll.
 *
 * The rules only ever ran when someone had the Automation page open, which makes a
 * notification close to useless: it arrives when you have already found the problem
 * yourself. This runs the same rules on a schedule and leaves the answer somewhere a
 * monitoring system can fetch it.
 *
 * It imports ui/js/core/automation.js rather than restating any of the rules, so there is
 * one definition of "safe to delete" and the scrape cannot drift away from the page. The
 * core modules touch no DOM, so this needs no jsdom — only a base URL for the relative
 * /bridge path the UI's transport posts to.
 *
 *   node tools/elasticpro-scrape.mjs --config clusters.yaml
 *   node tools/elasticpro-scrape.mjs --config clusters.yaml --out /var/lib/elasticpro/state.json
 *   node tools/elasticpro-scrape.mjs --config clusters.yaml --format sender | zabbix_sender -z zbx -i -
 *
 * Options:
 *   --config PATH     the same clusters.yaml the app loads          (required)
 *   --bridge URL      elasticpro-bridge base URL       (default http://127.0.0.1:8765)
 *   --out PATH        write here instead of stdout, atomically
 *   --format json     one JSON document, shaped for a Zabbix HTTP agent item  (default)
 *   --format sender   the same document as one zabbix_sender line, to the template's master
 *                     item elasticpro.state (an HTTP agent item that also accepts trapped
 *                     values; set {$ELASTICPRO.POLL} to 0 on a host that is only pushed to)
 *   --host NAME       host name used by --format sender   (default elasticpro)
 *   --token SECRET    an API token (elasticpro_…) minted on the Accounts page; sent as
 *                     Authorization: Bearer. Prefer a file over the command line, where
 *                     the secret would be visible in ps output.
 *   --token-file PATH the same token, read from a file (a Docker secret). Also
 *                     $ELASTICPRO_TOKEN_FILE. Wins over $ELASTICPRO_TOKEN and --token; a file that
 *                     is named but missing or empty stops the run instead of scraping as
 *                     nobody.
 *   --auth-user NAME  sent as X-Auth-User. Only names the run in the audit log — the
 *                     hosted bridge trusts that header because nginx sets it, so it is
 *                     not authentication. Use --token where the core issues one.
 *   --send HOST:PORT  push each cluster's client storage plan to its own Zabbix host on the
 *                     server's trapper port (10051), for the "ElasticPro client plan"
 *                     template. Needs no zabbix_sender: see tools/zabbix-sender.mjs.
 *   --measure-repos   also send what the snapshot repositories hold — the plan's "backup
 *                     storage store upto" (elasticpro.plan[backup.days]) needs it. The scraper
 *                     measures nothing itself: it reads the figure the core kept from the last
 *                     time a person pressed Measure (REPO_SIZE_GET) and sends the values made
 *                     from it (REPO_SIZE_PLAN_KEYS) with that Measure's time as their Zabbix
 *                     clock, once per Measure: the Measure's time last sent is kept in the
 *                     --memory file (clusters.<id>.repoSentAt, epoch ms), and only when Zabbix
 *                     took every value of the send (else they go again); without --memory they
 *                     are sent every run, still with the Measure's clock. A size not measured
 *                     yet, or only "at least", is not sent and is not a problem: nobody has
 *                     measured it whole, which is a fact, not a failure.
 *   --repo-cache PATH accepted and ignored since 0.3.104 (the core keeps the sizes), so an
 *                     older command line still runs.
 *   --memory PATH     what one run has to hand the next: who was master, how big the disk
 *                     was, and the last log-delay measurement. Without it every run starts
 *                     from nothing, and "master moved" or "capacity changed" can never fire
 *                     — there is no earlier reading to have changed from.
 *   --delay-every MIN measure log delay at most this often (default 15). One aggregation
 *                     per cluster; runs in between reuse the last measurement.
 *   --indices-every MIN  list a cluster's indices at most this often (default 30). This
 *                     script is normally run on a schedule (cron, a systemd timer) much
 *                     tighter than that, so without a limit every run would re-list every
 *                     index on every cluster — the same call the Indices page makes —
 *                     just to feed the retention rule and the volume report. Requires
 *                     --memory (below): with no memory file there is nowhere to remember
 *                     the last listing, so every run fetches fresh, same as before this
 *                     flag existed.
 *
 * Exit status is 0 whenever the scrape produced a document, even if clusters were
 * unreachable — an unreachable cluster is a fact to report, not a reason to report
 * nothing. Only a failure to produce a document at all exits non-zero.
 *
 * This reads. It never writes to Elasticsearch: rules return descriptions of work, and
 * running that work still needs a person in the app, behind the same two-gate write guard.
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { isFreshEnough } from './lib/refetch-interval.mjs';
import { senderLines } from './lib/scrape-sender.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const UI = path.join(ROOT, 'ui', 'js');

const arg = (name, fallback) => {
  const i = process.argv.indexOf(name);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
};
const bridgeUrl = arg('--bridge', 'http://127.0.0.1:8765').replace(/\/+$/, '');
const configPath = arg('--config', '');
const outPath = arg('--out', '');
const format = arg('--format', 'json');
const zbxHost = arg('--host', 'elasticpro');
const authUser = arg('--auth-user', '');
// A file first (a Docker secret, $ELASTICPRO_TOKEN_FILE or --token-file): not in `docker inspect`
// or /proc/<pid>/environ. Then the environment, then the command line, where the secret is
// visible to anyone who can run ps. A file named but unreadable is an error, not a silent
// fall back to no token — that would scrape as nobody and report every cluster forbidden.
const tokenFile = process.env.ELASTICPRO_TOKEN_FILE || arg('--token-file', '');
let token = '';
if (tokenFile) {
  try { token = fs.readFileSync(tokenFile, 'utf8').trim(); }
  catch (e) {
    console.error(`elasticpro-scrape: cannot read the API token file ${tokenFile}: ${e.message || e}`);
    process.exit(2);
  }
  if (!token) {
    console.error(`elasticpro-scrape: the API token file ${tokenFile} is empty`);
    process.exit(2);
  }
} else {
  token = process.env.ELASTICPRO_TOKEN || arg('--token', '');
}
const sendTo = arg('--send', '');
const measureRepos = process.argv.includes('--measure-repos');
arg('--repo-cache', '');   // ignored since 0.3.104: the core keeps the sizes
const memoryPath = arg('--memory', '');
const delayEveryMs = (Number(arg('--delay-every', '15')) || 15) * 60000;
const indicesEveryMs = (Number(arg('--indices-every', '30')) || 30) * 60000;

if (!configPath) {
  console.error('elasticpro-scrape: --config <clusters.yaml> is required');
  console.error('  see the header of this file for the full option list');
  process.exit(2);
}
if (format !== 'json' && format !== 'sender') {
  console.error(`elasticpro-scrape: --format must be json or sender, not ${format}`);
  process.exit(2);
}

/*
 * The whole of the browser shim.
 *
 * transport.js posts to the relative path /bridge, which is meaningless without a document
 * base, so relative URLs are resolved against the bridge. The hosted bridge also demands
 * X-Auth-User. Nothing else is needed: no jsdom, no DOM, no localStorage.
 */
const realFetch = globalThis.fetch;
globalThis.fetch = (input, init = {}) => {
  if (typeof input === 'string' && input.startsWith('/')) input = bridgeUrl + input;
  const headers = { ...(init.headers || {}) };
  // A token is an identity the core issued and can revoke; the user header is only a name
  // nginx vouched for. The bridge prefers the token when both are present.
  if (token) headers.Authorization = `Bearer ${token}`;
  if (authUser) headers['X-Auth-User'] = authUser;
  return realFetch(input, { ...init, headers });
};

const { parseConfigText } = await import(path.join(UI, 'core/config.js'));
const { state, setConfig, fetchOverview, fetchIndices, activeClusters } =
  await import(path.join(UI, 'core/state.js'));
const { runAutomation, resultsFor, activeRules } = await import(path.join(UI, 'core/automation.js'));
const { client, alerts, setDelaySummary, delaySummaryFor } = await import(path.join(UI, 'core/state.js'));
const { preflight, measureDelay, summarise, delayItemValues } = await import(path.join(UI, 'core/log-delay.js'));
const { loadLevels } = await import(path.join(UI, 'core/delay-levels.js'));
const { zabbixAlertsToSend, zabbixAlertsCleared, alertHostsToClear, ZABBIX_ALERT_RULES } = await import(path.join(UI, 'core/zabbix-alerts.js'));
const { volumeReport, clientPlanValues, repoSizeOf, REPO_SIZE_PLAN_KEYS } = await import(path.join(UI, 'core/volume.js'));
const { getRepoSizes } = await import(path.join(UI, 'core/repo-size.js'));

/* ---------------------------------- gather ---------------------------------- */

const started = Date.now();
const problems = [];

let config;
try {
  config = parseConfigText(fs.readFileSync(configPath, 'utf8'), path.basename(configPath));
} catch (e) {
  console.error(`elasticpro-scrape: cannot read ${configPath}: ${e.message || e}`);
  process.exit(2);
}

// A sealed secret needs a master password only a person can type. Saying so beats scraping
// every cluster as unreachable and letting the monitoring system infer an outage.
if (config.sealed) {
  problems.push('config holds sealed (enc:v1:) credentials, which a headless run cannot '
              + 'unlock — give this run a config whose secrets are readable to it');
}

await setConfig(config, null);

// The last run's readings, put back where the app keeps its own between refreshes, so the
// comparisons alerts() makes — master, capacity — have something to compare with.
const REMEMBERED = ['master', 'masterChangedFrom', 'masterChangedAt', 'capacity'];
let memory = { clusters: {} };
if (memoryPath) {
  try { memory = JSON.parse(fs.readFileSync(memoryPath, 'utf8')); memory.clusters ||= {}; }
  catch { /* first run: nothing to compare with yet */ }
}
for (const c of activeClusters()) {
  const m = memory.clusters[c.id];
  if (!m) continue;
  if (m.prev) state.data.set(c.id, { ...m.prev });
  if (m.delay) setDelaySummary(c.id, m.delay.summary, m.delay.at);
  // Seed last run's index list so a cluster whose interval has not elapsed yet (below)
  // still has one for the rest of this run — the retention rule and the volume report
  // both need it, and "not fetched this run" must not mean "no indices".
  if (m.indices && Array.isArray(m.indices.rows)) state.indices.set(c.id, m.indices.rows);
}

// Listing every index on every cluster is the same expensive call whether a person opens
// the Indices page or this runs on a five-minute cron — and unlike the page, this asks
// for every cluster every time it runs. --indices-every throttles that; --memory is what
// carries "when did we last ask" and the list itself across runs, the same way it already
// does for master/capacity and log delay above. No --memory: no way to remember, so this
// behaves exactly as it did before the flag existed and fetches every run.
const indicesFetchedNow = new Set();
for (const c of activeClusters()) {
  try { await fetchOverview(c.id); }
  catch (e) { problems.push(`${c.name}: overview failed — ${e.message || e}`); }

  const remembered = memory.clusters[c.id] && memory.clusters[c.id].indices;
  const usable = remembered && Array.isArray(remembered.rows);
  if (usable && isFreshEnough(remembered, started, indicesEveryMs)) continue;   // state.indices already holds `remembered.rows`, seeded above

  try {
    await fetchIndices(c.id, '*');
    indicesFetchedNow.add(c.id);
  } catch (e) { problems.push(`${c.name}: index list failed — ${e.message || e}`); }
}

// Log delay, when the last measurement is old enough. A cluster whose logs carry no event
// time cannot be measured; that is its answer, not a fault, and it is left unmeasured.
// Only a measurement taken in this run is sent to Zabbix — resending the last one every
// minute would put fifteen copies of one reading into its history.
const measuredNow = new Set();
// What late means is the core's levels (docs/LOGDELAY.md): asked once per run; unanswered, the
// late counts are not sent (unknown), never 0.
let levelsAsked = false;
for (const c of activeClusters()) {
  const data = state.data.get(c.id) || {};
  const last = delaySummaryFor(c.id);
  if (!data.reachable || (last && started - last.at < delayEveryMs)) continue;
  try {
    // By log type too (docs/LOGDELAY.md "Log types"): a cluster without the field sends those keys
    // not at all — unknown, not 0.
    const pre = await preflight(client(c.id), c, { logType: true });
    if (!pre.ok || pre.unknown) continue;
    if (!levelsAsked) { levelsAsked = true; await loadLevels(); }
    const r = await measureDelay(client(c.id), c, pre, 24);
    const sum = summarise(r.records);
    // Only what the alert reads is kept; the device list stays in the app.
    setDelaySummary(c.id, { devices: sum.devices, by: sum.by, median: sum.median,
      worst: sum.worst && { device: sum.worst.device, delayMinutes: sum.worst.delayMinutes },
      // Part delayed devices are `by.PART_DELAY`: not in the late counts, not on time.
      logTypes: sum.logTypes ?? null, partLate: sum.partLate ?? null, worstLogType: sum.worstLogType ?? null }, started);
    measuredNow.add(c.id);
  } catch (e) { problems.push(`${c.name}: log delay not measured — ${e.message || e}`); }
}

await runAutomation();

/* ------------------------------ the client plan ------------------------------ */

// The Volume report's Client plan, one row per client (cluster), from the same
// CLIENT_COLUMNS the page draws — a figure in Zabbix and on the page are one calculation.
const plan = [];
for (const c of activeClusters()) {
  const data = state.data.get(c.id) || {};
  let repoBytes = null, repoSize = null;
  if (measureRepos) {
    // The figure the core kept from the last Measure a person pressed, with when and by whom.
    const g = await getRepoSizes(c.id, { sizeOnly: true });
    if (!g.ok) problems.push(`${c.name}: repository size not read — ${g.why}`);
    else {
      const m = repoSizeOf(g.store);
      repoBytes = m.total;
      repoSize = { bytes: m.total, atLeast: m.atLeast, measuredAt: m.at, by: m.by, why: m.why };
      // "At least" is not the repository's size: the values made from it stay unknown (null,
      // not sent) until it is whole. Not a problem: the run did what it could.
    }
  }
  const r = volumeReport(c, data, state.indices.get(c.id) || [], repoBytes, { repoAt: repoSize ? repoSize.measuredAt : null });
  plan.push({ id: c.id, name: c.name, reachable: !!data.reachable, values: clientPlanValues(r), repoSize,
              zabbixHost: (c.zabbix && c.zabbix.host) || null,
              delay: measuredNow.has(c.id) ? delayItemValues((delaySummaryFor(c.id) || {}).summary) : [],
              // The same alerts() the Alerts page lists, as the rules Zabbix raises.
              alerts: zabbixAlertsToSend(!!data.reachable, alerts().filter((a) => a.cluster && a.cluster.id === c.id)) });
}
// The Zabbix hosts rule values went to, across runs: a cluster no longer configured is sent
// every rule clear once, then forgotten (alertHostsToClear). Needs --memory to remember.
const sentHosts = alertHostsToClear(memory.zabbixSent, activeClusters().map((c) => c.id));
if (sendTo) for (const p of plan) if (p.zabbixHost && p.alerts) sentHosts.keep[p.id] = p.zabbixHost;
let nextMemory = null;
const saveMemory = () => {
  const tmp = `${memoryPath}.tmp-${process.pid}`;
  try { fs.writeFileSync(tmp, JSON.stringify(nextMemory)); fs.renameSync(tmp, memoryPath); }
  catch (e) { problems.push(`cannot write ${memoryPath}: ${e.message || e}`); }
};
if (memoryPath) {
  const next = { clusters: {} };
  // The ones to clear stay remembered until the clear is delivered (below).
  next.zabbixSent = sendTo
    ? { ...sentHosts.keep, ...Object.fromEntries(sentHosts.clear.map((x) => [x.id, x.host])) }
    : (memory.zabbixSent || {});
  for (const c of activeClusters()) {
    const d = state.data.get(c.id) || {};
    const prevIndices = memory.clusters[c.id] && memory.clusters[c.id].indices;
    next.clusters[c.id] = {
      // The Measure whose size values Zabbix last took (push to Zabbix, below).
      repoSentAt: (memory.clusters[c.id] || {}).repoSentAt ?? null,
      prev: Object.fromEntries(REMEMBERED.filter((k) => d[k] != null).map((k) => [k, d[k]])),
      delay: delaySummaryFor(c.id),
      // Refetched this run: remember it with THIS run's time. Skipped as still fresh:
      // carry the earlier entry forward unchanged, so staleness is measured from when the
      // list was actually fetched, not from every run that merely reused it.
      indices: indicesFetchedNow.has(c.id)
        ? { at: started, rows: state.indices.get(c.id) || [] }
        : (prevIndices || null),
    };
  }
  nextMemory = next;
  saveMemory();
}

/* ----------------------------------- shape ----------------------------------- */

const clusters = [];
const ruleRows = [];

for (const c of activeClusters()) {
  const data = state.data.get(c.id) || {};
  const r = resultsFor(c.id);
  const rules = [];

  for (const item of (r && r.results) || []) {
    const p = item.proposal;
    const proposed = (p && p.targets && p.targets.length) || 0;
    const held = (p && p.blocked && p.blocked.length) || 0;
    const row = {
      id: item.rule.id,
      title: item.rule.title,
      action: item.rule.action,
      user: !!item.rule.user,
      state: item.error ? 'error' : item.skipped ? 'skipped' : proposed ? 'proposed' : 'clean',
      proposed,
      held,
      freedBytes: (p && p.freed) || 0,
      detail: item.error || item.skipped || (p && (p.evidence || p.note)) || '',
      targets: p ? (p.targets || []).map((t) => t.name) : [],
      // What the rule refused to propose is the point of the feature, not a footnote: an
      // index past retention with no good snapshot is the one you most need to hear about.
      heldBack: p ? (p.blocked || []).map((b) => ({ name: b.name, reason: b.reason })) : [],
    };
    rules.push(row);
    ruleRows.push({ clusterId: c.id, clusterName: c.name, ...row });
  }

  clusters.push({
    id: c.id,
    name: c.name,
    reachable: !!data.reachable,
    health: (data.health && data.health.status) || 'unknown',
    proposed: rules.reduce((s, x) => s + x.proposed, 0),
    held: rules.reduce((s, x) => s + x.held, 0),
    freedBytes: rules.reduce((s, x) => s + x.freedBytes, 0),
    errors: rules.filter((x) => x.state === 'error').length,
    rules,
  });
}

const totals = {
  clusters: clusters.length,
  unreachable: clusters.filter((c) => !c.reachable).length,
  proposed: clusters.reduce((s, c) => s + c.proposed, 0),
  held: clusters.reduce((s, c) => s + c.held, 0),
  freedBytes: clusters.reduce((s, c) => s + c.freedBytes, 0),
  errors: clusters.reduce((s, c) => s + c.errors, 0),
  rulesEvaluated: activeRules().length,
};

const doc = {
  ok: problems.length === 0 && totals.unreachable === 0 && totals.errors === 0,
  generated: new Date(started).toISOString(),
  // Epoch seconds so a trigger can fuzzytime() this and alert when the scrape itself stops
  // running. A scraper that has died looks exactly like a healthy fleet otherwise.
  generatedEpoch: Math.floor(started / 1000),
  durationMs: Date.now() - started,
  source: path.basename(configPath),
  problems,
  totals,
  clusters,
  // The client storage plan, per client: { key: value }, null where it is unknown.
  plan: Object.fromEntries(plan.map((p) => [p.id, {
    name: p.name, reachable: p.reachable,
    values: Object.fromEntries(p.values.map((v) => [v.key, v.value])),
    // The repository size the core kept (--measure-repos): bytes when whole, else atLeast and
    // why; measuredAt and by — the last Measure a person pressed. null: not asked or not read.
    repoSize: p.repoSize,
    alerts: p.alerts,
  }])),
  discovery: {
    clusters: clusters.map((c) => ({ '{#CLUSTER.ID}': c.id, '{#CLUSTER.NAME}': c.name })),
    rules: ruleRows.map((x) => ({
      '{#CLUSTER.ID}': x.clusterId,
      '{#CLUSTER.NAME}': x.clusterName,
      '{#RULE.ID}': x.id,
      '{#RULE.TITLE}': x.title,
      '{#RULE.ACTION}': x.action,
    })),
  },
};

/* ------------------------------------ emit ----------------------------------- */

let text;

if (format === 'sender') {
  // The whole document to the one master item, so every dependent fills as it does when the
  // HTTP agent polls. See tools/lib/scrape-sender.mjs.
  text = senderLines(doc, zbxHost);
} else {
  text = `${JSON.stringify(doc, null, 2)}\n`;
}

if (outPath) {
  // Written to a temporary file beside the target and renamed, because a web server or an
  // agent reading this path must never catch a half-written document.
  const tmp = `${outPath}.tmp-${process.pid}`;
  try {
    fs.writeFileSync(tmp, text);
    fs.renameSync(tmp, outPath);
  } catch (e) {
    try { fs.unlinkSync(tmp); } catch { /* it may never have been created */ }
    console.error(`elasticpro-scrape: cannot write ${outPath}: ${e.message || e}`);
    process.exit(2);
  }
  console.error(`elasticpro-scrape: wrote ${outPath} — ${totals.proposed} proposed, `
    + `${totals.held} held, ${totals.unreachable}/${totals.clusters} unreachable`);
} else {
  process.stdout.write(text);
}

/* ------------------------------ push to Zabbix ------------------------------ */

if (sendTo) {
  // Each cluster's plan goes to its own Zabbix host — the host that is that cluster — so
  // Zabbix's permissions on that host decide who sees it, the same way they decide who
  // sees the cluster in ElasticPro. A cluster with no Zabbix host has nowhere to go;
  // it is named rather than sent to some shared host where everybody could read it.
  // Unknown values are not sent: a gap in Zabbix is the truth, a zero would be a
  // measurement nobody took.
  const at = Math.floor(started / 1000);
  const values = [];
  const homeless = [];
  // The values made from the repository size go with the clock of the Measure they are from,
  // once per Measure (the --memory file keeps which one was last sent).
  const sizeSent = [];
  for (const p of plan) {
    if (!p.zabbixHost) { homeless.push(p.name); continue; }
    values.push({ host: p.zabbixHost, key: 'elasticpro.plan.epoch', value: at, clock: at });
    values.push({ host: p.zabbixHost, key: 'elasticpro.plan.reachable', value: p.reachable ? 1 : 0, clock: at });
    const sizeAt = p.repoSize && typeof p.repoSize.measuredAt === 'number' ? p.repoSize.measuredAt : null;
    const lastSent = (memory.clusters[p.id] || {}).repoSentAt;
    const sizeNew = sizeAt !== null && lastSent !== sizeAt;
    let sizeSends = false;
    for (const v of p.values) {
      if (v.value === null || v.key === 'name') continue;
      if (REPO_SIZE_PLAN_KEYS.includes(v.key)) {
        if (!sizeNew) continue;
        values.push({ host: p.zabbixHost, key: `elasticpro.plan[${v.key}]`, value: v.value, clock: Math.floor(sizeAt / 1000) });
        sizeSends = true;
        continue;
      }
      values.push({ host: p.zabbixHost, key: `elasticpro.plan[${v.key}]`, value: v.value, clock: at });
    }
    if (sizeSends) sizeSent.push([p.id, sizeAt]);
    // Log delay, when it was measured this run: template "ElasticPro log delay".
    for (const d of p.delay) values.push({ host: p.zabbixHost, key: `elasticpro.delay[${d.key}]`, value: d.value, clock: at });
    // Every rule, every run — 0 included — so a trigger resolves the run its condition does.
    // Not for a cluster that did not answer: its rules are unknown, so its problems stay as
    // they were rather than resolving and reopening around the outage (zabbixAlertsToSend).
    for (const rule of p.alerts ? ZABBIX_ALERT_RULES : []) {
      const a = p.alerts[rule];
      values.push({ host: p.zabbixHost, key: `elasticpro.alert[${rule}]`, value: a.level, clock: at });
      values.push({ host: p.zabbixHost, key: `elasticpro.alert.detail[${rule}]`, value: a.detail, clock: at });
    }
  }
  // A cluster sent rule values before and no longer configured: every rule clear, once.
  const cleared = zabbixAlertsCleared();
  for (const x of sentHosts.clear) {
    for (const rule of ZABBIX_ALERT_RULES) {
      values.push({ host: x.host, key: `elasticpro.alert[${rule}]`, value: cleared[rule].level, clock: at });
      values.push({ host: x.host, key: `elasticpro.alert.detail[${rule}]`, value: cleared[rule].detail, clock: at });
    }
  }
  if (homeless.length) {
    problems.push(`no Zabbix host for ${homeless.join(', ')} — its client plan is not sent `
      + '(turn on zabbix.createHosts, or give it a host with the cluster template)');
  }
  if (values.length) {
    try {
      const { send } = await import(path.join(ROOT, 'tools', 'zabbix-sender.mjs'));
      const { sizesDelivered } = await import(path.join(ROOT, 'tools', 'lib', 'scrape-size.mjs'));
      const r = await send(sendTo, values);
      console.error(`elasticpro-scrape: sent to Zabbix ${sendTo} — processed ${r.processed ?? '?'}, `
        + `failed ${r.failed ?? '?'} of ${r.total ?? values.length}`
        + (r.failed ? ' (a failed value is an item the host does not have: link the "ElasticPro client plan" template)' : ''));
      // Delivered: the removed clusters' clears are done, and they are forgotten. A Measure's
      // size values are kept as sent only when Zabbix rejected none of the batch
      // (tools/lib/scrape-size.mjs): else they go again next run, with the same clock.
      const delivered = sizesDelivered(r, sizeSent);
      if ((sentHosts.clear.length || delivered.length) && nextMemory) {
        for (const x of sentHosts.clear) delete nextMemory.zabbixSent[x.id];
        for (const [id, sizeAt] of delivered) if (nextMemory.clusters[id]) nextMemory.clusters[id].repoSentAt = sizeAt;
        saveMemory();
      }
    } catch (e) {
      console.error(`elasticpro-scrape: could not send to Zabbix at ${sendTo}: ${e.message || e}`);
    }
  }
}

for (const p of problems) console.error(`elasticpro-scrape: ${p}`);
