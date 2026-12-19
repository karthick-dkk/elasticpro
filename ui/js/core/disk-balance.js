/**
 * Is this cluster's data spread evenly enough, and would moving shards actually help?
 *
 * Two different questions get confused here. A cluster can be *full* — every node near the
 * watermark — which no amount of relocation fixes; and it can be *skewed* — one node heavy
 * while others idle — which relocation does fix. The verdict below distinguishes them,
 * because the remedy is different: buy disk, or rebalance.
 *
 * Thresholds come from the cluster's own watermark settings where it reports them, rather
 * than assuming Elasticsearch's defaults, which are routinely changed.
 */

/**
 * The one request for the settings everything here reads: the disk watermarks and the two
 * allocation switches, in every scope (`include_defaults`). The hosted core asks the SAME path
 * for its fleet cache (crates/elasticpro-core/src/fleet/catalogue.rs CLUSTER_SETTINGS_PATH;
 * tools/unit/disk-watermark.test.mjs holds the two equal).
 *
 * Nested, never `flat_settings=true`: filter_path matches one object key per segment, and a flat
 * key ("cluster.routing.allocation.disk.watermark.flood_stage") is one key, so the old request —
 * `flat_settings=true` with the filter `**.disk.watermark**` — was answered `{}` on a real cluster (proven on
 * Elasticsearch 9.1.8, 0.3.112) and every card said "flood stage not reported".
 */
export const CLUSTER_SETTINGS_PATH = '/_cluster/settings?include_defaults=true'
  + '&filter_path=*.cluster.routing.allocation.disk.watermark,*.cluster.routing.allocation.enable,*.cluster.routing.rebalance.enable';

/** Elasticsearch's defaults, used only when the cluster does not report its own. */
const FALLBACK = { low: 85, high: 90, flood: 95 };

/** A spread this wide between the fullest and emptiest data node is worth acting on. */
export const SPREAD_WATCH = 10;
export const SPREAD_ACT = 20;

/** "85%", "0.85", "50gb" — only a percentage can be compared against a node's usage. */
function pctSetting(v) {
  if (v === null || v === undefined || v === '') return null;
  const s = String(v).trim();
  if (s.endsWith('%')) { const n = parseFloat(s); return isFinite(n) ? n : null; }
  const n = parseFloat(s);
  // A bare ratio is a fraction of the disk; anything with a byte unit is not a percentage
  // and cannot be turned into one without knowing each node's disk size.
  if (isFinite(n) && n > 0 && n <= 1 && !/[a-z]/i.test(s)) return n * 100;
  return null;
}

/** A setting's value: a string, number or boolean — never an object of its children, never null. */
const scalar = (v) => typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean';

/** Where the settings are read from, strongest first: transient beats persistent beats the defaults. */
const SCOPES = ['transient', 'persistent', 'defaults'];

/**
 * One watermark setting as the cluster has it: the strongest scope that mentions it decides,
 * so a value that is not a percentage is NOT skipped in favour of a weaker scope's default.
 * `value` is the percentage, or null when the setting is not one (`absolute`: free space such
 * as "50gb", which cannot be turned into a percentage of the whole cluster's disk).
 * Null when no scope mentions it at all.
 */
function readWatermark(settings, name) {
  if (!settings || typeof settings !== 'object') return null;
  for (const scope of SCOPES) {
    const s = settings[scope];
    if (!s || typeof s !== 'object') continue;
    // Both shapes: flat keys (flat_settings=true, or a mock), and nested (what CLUSTER_SETTINGS_PATH
    // gets). Nested, a setting that has children keeps them as dotted siblings ("flood_stage" beside
    // "flood_stage.max_headroom"), but one that is NOT in this scope can come back as an object of its
    // children only ("flood_stage": {"frozen": "95%"} in `defaults` once flood_stage is persistent):
    // that is not a value, so the scope does not mention it.
    const direct = s[`cluster.routing.allocation.disk.watermark.${name}`];
    const nested = s.cluster && s.cluster.routing && s.cluster.routing.allocation
      && s.cluster.routing.allocation.disk && s.cluster.routing.allocation.disk.watermark;
    const v = scalar(direct) ? direct : nested && typeof nested === 'object' ? nested[name] : undefined;
    if (!scalar(v) || v === '') continue;
    const raw = String(v).trim();
    const value = pctSetting(raw);
    return { value, raw, source: scope, absolute: value === null && /^\d+(\.\d+)?\s*[a-z]+$/i.test(raw) };
  }
  return null;
}

/**
 * Whether `settings` is an answer to CLUSTER_SETTINGS_PATH at all — the one definition floodStage
 * and diskAgainstWatermarks both ask. That request has include_defaults, so a real answer always
 * carries a `defaults` scope. Anything else — null, or the `{}` the old flat filter got, which the
 * fleet cache can hand back after an upgrade until it reads again — was not read: unknown, never
 * "read and set nowhere".
 */
export function settingsRead(settings) {
  return !!settings && typeof settings === 'object' && !!settings.defaults && typeof settings.defaults === 'object';
}

/** The three disk watermarks, lowest first, by their setting's last word. */
export const WATERMARK_NAMES = Object.freeze(['low', 'high', 'flood_stage']);
/** A watermark's full setting name. */
export const watermarkKey = (name) => `cluster.routing.allocation.disk.watermark.${name}`;
/** The setting the Disk watermark card names last (the highest line). */
export const FLOOD_SETTING = watermarkKey('flood_stage');
/** How each watermark is named in words (the card's short label, and the reasons). */
export const WATERMARK_WORDS = Object.freeze({ low: 'low', high: 'high', flood_stage: 'flood stage' });
/** How each scope reads on the card. */
export const SCOPE_WORDS = { transient: 'transient', persistent: 'persistent', defaults: 'Elasticsearch default' };

/**
 * One disk watermark exactly as Elasticsearch has it, for the Disk watermark card (the owner,
 * 2026-12-03: the cluster's own setting, no ElasticPro level, scale or colour; 0.3.114: low, high
 * and flood stage, numbers only). `settings` is data.clusterSettings
 * (`_cluster/settings?include_defaults=true`). Never a fallback: an unread or unnamed watermark is
 * said as such, not given Elasticsearch's documented default (that is `watermarks()`, for the
 * disk-balance arithmetic, which says when it assumed).
 *   { state: 'unknown', why, fix }       settings not read: never a default passed off as reported
 *   { state: 'unset', why }              read, but no scope (not even the defaults) names it
 *   { state: 'set', raw, percent|null, free: bool, scope, scopeText, setting }
 * `percent` is the setting as a percentage when it is one ("95%", "0.95"); `free` when it is set
 * as free space ("5gb"), which cannot be a percentage without each node's disk size: shown as the
 * raw value Elasticsearch reports.
 */
export function watermarkSetting(settings, name) {
  const setting = watermarkKey(name);
  if (!settingsRead(settings)) {
    return { state: 'unknown', name, setting,
      why: 'The cluster\u2019s settings (_cluster/settings) have not been read yet.',
      fix: 'They are read with the cluster\u2019s policies: press \u21bb on this page, or allow the "policies" data for this cluster (Edit cluster \u203a Collection).' };
  }
  const r = readWatermark(settings, name);
  if (!r) {
    return { state: 'unset', name, setting,
      why: `The answer names no ${name === 'flood_stage' ? 'flood stage' : `${WATERMARK_WORDS[name] || name} watermark`} in any scope, so Elasticsearch\u2019s built-in default applies; this cluster did not report what that is.` };
  }
  return { state: 'set', name, setting, raw: r.raw, percent: r.value, free: !!r.absolute, scope: r.source, scopeText: SCOPE_WORDS[r.source] || r.source };
}

/** The cluster's highest disk watermark — the flood stage (watermarkSetting, the one definition). */
export function floodStage(settings) { return watermarkSetting(settings, 'flood_stage'); }

/** Low, high and flood stage, lowest first, each as watermarkSetting reads it. */
export function clusterWatermarks(settings) { return WATERMARK_NAMES.map((n) => watermarkSetting(settings, n)); }

/** The Disk watermark card's short label for each. */
export const WATERMARK_LABELS = Object.freeze({ low: 'Low', high: 'High', flood_stage: 'Flood stage' });

/** "85 %", "85.5 %": a percentage as the card shows it (no trailing ".0"). */
const pctText = (p) => `${Number.isInteger(p) ? p : Math.round(p * 10) / 10} %`;

/**
 * One watermark as the Disk watermark card shows it (pure): `{ label, text, title }`. A percentage
 * is "85 %"; a value set as free space ("10gb") or in any other form is the raw value as
 * Elasticsearch reports it, never turned into a percentage; one not reported is "–". The title
 * carries the setting, its scope and the raw value, or why it is not reported.
 */
export function watermarkFigure(w) {
  const label = WATERMARK_LABELS[w.name] || w.name;
  if (w.state !== 'set') return { label, text: '–', title: `${w.setting}: not reported · ${w.why}${w.fix ? ` ${w.fix}` : ''}` };
  const src = `${w.setting} = ${w.raw} (${w.scopeText})`;
  if (w.percent !== null && w.percent !== undefined) return { label, text: pctText(w.percent), title: src };
  return { label, text: w.raw,
    title: `${src} · ${w.free ? 'set as free disk space left on each node, not as a percentage, so it is shown as Elasticsearch reports it' : 'not a percentage, so it is shown as Elasticsearch reports it'}` };
}

/** Watermarks as the cluster actually has them, with a note when they are assumed. */
export function watermarks(settings) {
  const low = readWatermark(settings, 'low'), high = readWatermark(settings, 'high'), flood = readWatermark(settings, 'flood_stage');
  const pick = (r, fallback) => (r && r.value !== null ? r.value : fallback);
  const raw = (r) => (r && r.value !== null ? r.raw : null);
  return {
    low: pick(low, FALLBACK.low),
    high: pick(high, FALLBACK.high),
    flood: pick(flood, FALLBACK.flood),
    assumed: ![low, high, flood].some((r) => r && r.value !== null),
    raw: { low: raw(low), high: raw(high), flood: raw(flood) },
  };
}

/**
 * Where a cluster's disk use stands against ITS OWN watermarks — the one definition the
 * Clusters page's bar and tick, its tooltip and its CSV all read.
 *
 * `disk` is state.data's `disk` (the cluster-wide figure: percent, used, total);
 * `settings` is the answer to CLUSTER_SETTINGS_PATH (data.clusterSettings; flat keys are read
 * too), or null when it has not been read.
 *
 * Unknown is not zero (CLAUDE.md), so thresholds are drawn only when they are known:
 *   - settings not read            -> unknown, and `why` names the data that would say;
 *   - read, set as percentages     -> those, `source: 'set'`;
 *   - read, set nowhere            -> Elasticsearch's documented 85 / 90 / 95 %,
 *                                     `source: 'default'` — it read them and found them unset;
 *                                     (a cluster answering include_defaults reports its own
 *                                     default instead, `source: 'reported-default'`);
 *   - low or high set as free space ("50gb") -> unknown, and `why` says so. Never read as a
 *     percentage.
 * `level` is 'ok' (below low), 'low' (from low), 'high' (from high) or 'unknown'.
 */
export function diskAgainstWatermarks(disk, settings) {
  const percent = disk && disk.percent !== null && disk.percent !== undefined && isFinite(disk.percent) ? Number(disk.percent) : null;
  const out = { percent, known: false, low: null, high: null, flood: null, source: null, level: 'unknown', label: 'unknown', why: null };
  const finish = () => { out.label = { ok: 'below low', low: 'above low', high: 'above high', unknown: 'unknown' }[out.level]; return out; };

  if (!settingsRead(settings)) {
    out.why = 'Watermark unknown: the cluster\u2019s settings (_cluster/settings, in the "policies" data) have not been read for this cluster. Read all fetches them.';
    return finish();
  }
  const low = readWatermark(settings, 'low'), high = readWatermark(settings, 'high'), flood = readWatermark(settings, 'flood_stage');
  for (const [name, r] of [['low', low], ['high', high]]) {
    if (r && r.value === null) {
      out.why = r.absolute
        ? `Watermark unknown: the ${name} watermark is set as free space (${r.raw}), not a percentage, so it cannot be drawn against the cluster\u2019s disk use.`
        : `Watermark unknown: the ${name} watermark is set to "${r.raw}", which is not a percentage.`;
      return finish();
    }
  }
  const D = FALLBACK;
  out.low = low ? low.value : D.low;
  out.high = high ? high.value : D.high;
  out.flood = flood ? flood.value : D.flood;   // null when set as free space: not drawn
  out.known = true;
  const scopes = [low, high].filter(Boolean).map((r) => r.source);
  out.source = scopes.some((x) => x !== 'defaults') ? 'set' : scopes.length ? 'reported-default' : 'default';
  if (percent !== null) out.level = percent >= out.high ? 'high' : percent >= out.low ? 'low' : 'ok';
  return finish();
}

/**
 * The two switches that decide whether Elasticsearch will move anything at all.
 *
 * Left turned off after maintenance — a common and easily forgotten step — a cluster stays
 * skewed for ever no matter how uneven it gets, so they are worth reading before advising
 * anybody to rebalance.
 */
export function allocationSettings(settings) {
  const read = (key) => {
    for (const scope of SCOPES) {
      const s = (settings || {})[scope];
      if (!s) continue;
      const flat = s[key];
      if (scalar(flat)) return { value: String(flat), source: scope };
      const parts = key.split('.');
      let cur = s;
      for (const p of parts) { cur = cur && typeof cur === 'object' ? cur[p] : undefined; if (cur === undefined) break; }
      if (scalar(cur)) return { value: String(cur), source: scope };
    }
    return null;
  };
  const alloc = read('cluster.routing.allocation.enable');
  const rebal = read('cluster.routing.rebalance.enable');
  return {
    allocation: alloc ? alloc.value : 'all',
    allocationSource: alloc ? alloc.source : 'assumed',
    rebalance: rebal ? rebal.value : 'all',
    rebalanceSource: rebal ? rebal.source : 'assumed',
    // "all" is the only value that lets Elasticsearch move data on its own.
    allocationOn: !alloc || alloc.value === 'all',
    rebalanceOn: !rebal || rebal.value === 'all',
    known: !!(alloc || rebal),
  };
}

/**
 * @param data      the cluster's state.data entry
 * @param settings  the response of _cluster/settings?include_defaults=true
 */
export function diskBalance(data = {}, settings = null) {
  const wm = watermarks(settings);
  const alloc = allocationSettings(settings);
  const rows = ((data.disk && data.disk.nodes) || []).filter((r) => r.node && r.node !== 'UNASSIGNED');

  const nodes = rows.map((r) => {
    const used = Number(r['disk.used']) || 0;
    const total = Number(r['disk.total']) || 0;
    return {
      name: r.node,
      used, total,
      avail: Number(r['disk.avail']) || 0,
      indices: Number(r['disk.indices']) || 0,
      shards: Number(r.shards) || 0,
      pct: total > 0 ? (used / total) * 100 : NaN,
    };
  }).filter((n) => isFinite(n.pct));

  const base = {
    watermarks: wm, settings: alloc, nodes, dataNodes: nodes.length,
    unassigned: (data.disk && data.disk.unassignedShards) || 0,
    applicable: nodes.length > 1,
  };

  // Relocation is meaningless with one node to relocate between.
  if (nodes.length < 2) {
    return { ...base, verdict: 'single-node', reasons: nodes.length ? ['Only one data node — there is nowhere to move a shard to.'] : ['No allocation data.'], suggestions: [] };
  }

  const byPct = [...nodes].sort((a, b) => b.pct - a.pct);
  const fullest = byPct[0], emptiest = byPct[byPct.length - 1];
  const spread = fullest.pct - emptiest.pct;

  const byShards = [...nodes].sort((a, b) => b.shards - a.shards);
  const shardSpread = byShards[0].shards - byShards[byShards.length - 1].shards;
  const avgShards = nodes.reduce((s, n) => s + n.shards, 0) / nodes.length;

  const aboveFlood = nodes.filter((n) => n.pct >= wm.flood);
  const aboveHigh = nodes.filter((n) => n.pct >= wm.high && n.pct < wm.flood);
  const aboveLow = nodes.filter((n) => n.pct >= wm.low && n.pct < wm.high);
  const headroom = emptiest.pct < wm.low;   // is there anywhere useful to move data to?

  const reasons = [];
  // Why, as codes beside the sentences: the alert tuning (core/alert-tuning.js) needs to know
  // what the verdict rests on without reading prose.
  const causes = [];
  let verdict = 'ok';

  // Say this first: while either switch is off, nothing else in this panel can happen.
  if (!alloc.allocationOn || !alloc.rebalanceOn) {
    const off = [!alloc.allocationOn ? `allocation is "${alloc.allocation}"` : null,
                 !alloc.rebalanceOn ? `rebalancing is "${alloc.rebalance}"` : null].filter(Boolean).join(' and ');
    reasons.push(`${off} — Elasticsearch will not move shards on its own until that is set back to "all".`);
    causes.push('switch-off');
    verdict = 'watch';
  }

  if (aboveFlood.length) {
    verdict = 'critical';
    reasons.push(`${aboveFlood.map((n) => n.name).join(', ')} at or above the flood stage (${wm.flood}%). Elasticsearch makes indices with a shard there read-only.`);
    causes.push('flood');
  }
  if (aboveHigh.length) {
    if (verdict !== 'critical') verdict = 'required';
    reasons.push(`${aboveHigh.map((n) => n.name).join(', ')} above the high watermark (${wm.high}%). Elasticsearch will try to move shards away.`);
    causes.push('high');
  }
  if (base.unassigned) {
    if (verdict === 'ok' || verdict === 'watch') verdict = 'required';
    reasons.push(`${base.unassigned} shard(s) unassigned — they may have nowhere to go.`);
    causes.push('unassigned');
  }
  if (spread >= SPREAD_ACT && headroom) {
    if (verdict === 'ok' || verdict === 'watch') verdict = 'required';
    reasons.push(`${spread.toFixed(1)} points between ${fullest.name} (${fullest.pct.toFixed(1)}%) and ${emptiest.name} (${emptiest.pct.toFixed(1)}%), and the emptiest node has room.`);
    causes.push('spread');
  } else if (spread >= SPREAD_WATCH) {
    if (verdict === 'ok') verdict = 'watch';
    reasons.push(`${spread.toFixed(1)} points between the fullest and emptiest node.`);
    causes.push('spread');
  }
  if (aboveLow.length && verdict === 'ok') {
    verdict = 'watch';
    reasons.push(`${aboveLow.map((n) => n.name).join(', ')} above the low watermark (${wm.low}%). New shards will avoid them.`);
    causes.push('low');
  }
  // Everything full is not a balance problem, and saying "rebalance" would be wrong.
  const allFull = nodes.every((n) => n.pct >= wm.high);
  if (allFull) {
    reasons.push('Every data node is above the high watermark — this is a capacity problem, not a balance one. Moving shards will not help.');
  }
  if (!reasons.length) reasons.push(`Evenly spread: ${spread.toFixed(1)} points between the fullest and emptiest node, none above the low watermark.`);

  return {
    ...base,
    fullest, emptiest, spread, shardSpread, avgShards,
    aboveFlood, aboveHigh, aboveLow, headroom, allFull, causes,
    verdict, reasons,
    // Reallocation only helps when something is skewed AND there is somewhere to put it.
    reallocationHelps: !allFull && (spread >= SPREAD_WATCH || aboveHigh.length > 0 || aboveFlood.length > 0) && headroom,
    suggestions: suggestions({ verdict, allFull, aboveFlood, aboveHigh, fullest, emptiest, spread, unassigned: base.unassigned, wm, alloc }),
  };
}

/**
 * The requests an operator would actually reach for, in the order they would reach for
 * them — diagnose first, then the reversible fix, then the one that costs money.
 */
/**
 * The single action that matters most right now. Everything else in `suggestions` is
 * context; this is the one to do first, and it is what the alert carries.
 */
export function primaryAction(b) {
  if (!b.applicable) return null;
  const s = b.suggestions || [];
  const find = (re) => s.find((x) => re.test(x.title));
  if (!b.settings.allocationOn || !b.settings.rebalanceOn) return find(/Re-enable allocation/);
  if (b.aboveFlood.length) return find(/read-only block/);
  if (b.allFull) return find(/oldest indices to delete/);
  if (b.unassigned) return find(/why a shard is unassigned/);
  if (b.reallocationHelps) return find(/Move one shard/);
  return find(/where the data actually sits/) || null;
}

function suggestions({ verdict, allFull, aboveFlood, aboveHigh, fullest, emptiest, spread, unassigned, wm, alloc }) {
  const out = [];
  const add = (s) => out.push(s);

  add({
    title: 'See where the data actually sits',
    why: 'Disk and shard count per node, before changing anything.',
    method: 'GET', path: '/_cat/allocation?v&s=disk.percent:desc&bytes=gb',
  });

  if (unassigned) {
    add({
      title: 'Ask why a shard is unassigned',
      why: 'Names the exact decider that refused it — usually a watermark or an allocation filter.',
      method: 'GET', path: '/_cluster/allocation/explain?pretty',
      body: '{\n  "index": "REPLACE-index-name",\n  "shard": 0,\n  "primary": false\n}',
    });
    add({
      title: 'Retry allocations that gave up',
      why: 'A shard that failed its retry limit stays unassigned until asked again, even once the cause is fixed.',
      method: 'POST', path: '/_cluster/reroute?retry_failed=true', write: true,
    });
  }

  if (aboveFlood.length) {
    add({
      title: 'Clear the flood-stage read-only block',
      why: 'Indices are left read-only after a flood-stage trip and do NOT recover on their own, even once disk is freed. Free space first, or this immediately re-trips.',
      method: 'PUT', path: '/_all/_settings', write: true,
      body: '{\n  "index.blocks.read_only_allow_delete": null\n}',
    });
  }

  if (alloc && (!alloc.allocationOn || !alloc.rebalanceOn)) {
    add({
      title: 'Re-enable allocation and rebalancing',
      why: `Currently allocation="${alloc.allocation}", rebalance="${alloc.rebalance}". Until both are "all", Elasticsearch will not move a shard however uneven the cluster gets.`,
      method: 'PUT', path: '/_cluster/settings', write: true,
      body: '{\n  "transient": {\n    "cluster.routing.allocation.enable": "all",\n    "cluster.routing.rebalance.enable": "all"\n  }\n}',
    });
  }

  if (!allFull && (aboveHigh.length || aboveFlood.length || spread >= SPREAD_WATCH)) {
    add({
      title: 'Confirm rebalancing is switched on',
      why: 'A cluster left with rebalancing disabled after maintenance will stay skewed for ever.',
      // Nested: with flat_settings=true this filter_path matches nothing on a real cluster (CLUSTER_SETTINGS_PATH).
      method: 'GET', path: '/_cluster/settings?include_defaults=true&filter_path=*.cluster.routing.rebalance,*.cluster.routing.allocation.enable',
    });
    add({
      title: 'Re-enable allocation and rebalancing',
      why: 'Only if the setting above shows either turned off.',
      method: 'PUT', path: '/_cluster/settings', write: true,
      body: '{\n  "transient": {\n    "cluster.routing.allocation.enable": "all",\n    "cluster.routing.rebalance.enable": "all"\n  }\n}',
    });
    if (fullest && emptiest) {
      add({
        title: `Move one shard from ${fullest.name} to ${emptiest.name}`,
        why: 'Elasticsearch rebalances on its own; do this only when it will not, and pick the shard from _cat/shards first.',
        method: 'POST', path: '/_cluster/reroute', write: true,
        body: `{\n  "commands": [\n    {\n      "move": {\n        "index": "REPLACE-index-name",\n        "shard": 0,\n        "from_node": "${fullest.name}",\n        "to_node": "${emptiest.name}"\n      }\n    }\n  ]\n}`,
      });
      add({
        title: `List the biggest shards on ${fullest.name}`,
        why: 'To choose which one to move.',
        method: 'GET', path: `/_cat/shards?v&s=store:desc&h=index,shard,prirep,state,store,node&bytes=gb`,
      });
    }
  }

  if (allFull || aboveFlood.length || aboveHigh.length) {
    add({
      title: 'Raise the watermarks — temporary relief only',
      why: 'Buys time to delete or add disk. It does not create space, and leaving it raised means the next trip is a full disk.',
      method: 'PUT', path: '/_cluster/settings', write: true,
      body: `{\n  "persistent": {\n    "cluster.routing.allocation.disk.watermark.low": "${Math.min(97, Math.round(wm.low + 3))}%",\n    "cluster.routing.allocation.disk.watermark.high": "${Math.min(98, Math.round(wm.high + 3))}%",\n    "cluster.routing.allocation.disk.watermark.flood_stage": "${Math.min(99, Math.round(wm.flood + 2))}%"\n  }\n}`,
    });
    add({
      title: 'Find the oldest indices to delete or snapshot',
      why: 'The only thing that actually creates space.',
      method: 'GET', path: '/_cat/indices?v&s=creation.date:asc&h=index,creation.date.string,store.size,docs.count&bytes=gb',
    });
  }

  return out;
}

/** One line an operator can act on, for the alert. */
export function balanceHeadline(b) {
  if (b.verdict === 'critical') return `disk at flood stage on ${b.aboveFlood.map((n) => n.name).join(', ')} — indices are read-only`;
  if (b.verdict === 'required') {
    if (b.allFull) return 'every data node above the high watermark — capacity, not balance';
    if (b.aboveHigh.length) return `${b.aboveHigh.map((n) => n.name).join(', ')} above the high watermark`;
    if (b.unassigned) return `${b.unassigned} shard(s) unassigned`;
    return `disk skewed by ${b.spread.toFixed(1)} points across ${b.dataNodes} nodes`;
  }
  if (b.verdict === 'watch') return `disk spread ${b.spread.toFixed(1)} points across ${b.dataNodes} nodes`;
  return 'disk evenly spread';
}
