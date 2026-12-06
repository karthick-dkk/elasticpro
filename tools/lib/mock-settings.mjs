/**
 * `GET /_cluster/settings` as a real Elasticsearch answers it, for tools/mock-es.mjs and its unit
 * test (tools/unit/disk-watermark.test.mjs).
 *
 * The fixture used to answer every settings request with flat keys and ignore `filter_path`. A
 * real cluster does not: nested unless `flat_settings=true`, and `filter_path` matches ONE object
 * key per segment, so `flat_settings=true&filter_path=**.disk.watermark**` is `{}` on Elasticsearch
 * 9.1.8 — and every Disk watermark card said "flood stage not reported" while the mock showed 95 %
 * (0.3.112). This answers the way the real cluster does, so that cannot hide again.
 *
 *   clusterSettingsAnswer(url, { persistent, transient })  stored flat keys → the answer for `url`
 *   nestSettings(flat)        Elasticsearch's Settings.getAsStructuredMap, ported
 *   applyFilterPath(obj, fp)  Elasticsearch's filter_path, the include part (`*`, `**`, globs)
 *   flattenSettings(body)     a PUT body's scope (flat or nested) → flat keys
 */

/**
 * The defaults Elasticsearch 9.1.8 reports for the settings ElasticPro reads (captured from a real
 * node, `include_defaults=true&flat_settings=true`). A default is left out of `defaults` when the
 * same key is set persistent or transient, as Elasticsearch does.
 */
export const DEFAULTS = Object.freeze({
  'cluster.routing.allocation.disk.watermark.flood_stage': '95%',
  'cluster.routing.allocation.disk.watermark.flood_stage.frozen': '95%',
  'cluster.routing.allocation.disk.watermark.flood_stage.frozen.max_headroom': '20GB',
  'cluster.routing.allocation.disk.watermark.flood_stage.max_headroom': '100GB',
  'cluster.routing.allocation.disk.watermark.high': '90%',
  'cluster.routing.allocation.disk.watermark.high.max_headroom': '150GB',
  'cluster.routing.allocation.disk.watermark.low': '85%',
  'cluster.routing.allocation.disk.watermark.low.max_headroom': '200GB',
  'cluster.routing.allocation.enable': 'all',
  'cluster.routing.rebalance.enable': 'all',
  'cluster.persistent_tasks.allocation.enable': 'all',
  'cluster.max_shards_per_node': '1000',
});

/**
 * Flat keys to Elasticsearch's nested shape (Settings.getAsStructuredMap, keys in sorted order): a
 * key that is both a value and a parent keeps its value and its children become dotted siblings
 * ("flood_stage": "95%", "flood_stage.max_headroom": "100GB"); a parent with no value of its own is
 * an object of its children ("flood_stage": {"frozen": "95%", "frozen.max_headroom": "20GB"}).
 */
export function nestSettings(flat) {
  const out = {};
  const put = (map, prefix, setting, value) => {
    const dot = setting.indexOf('.');
    if (dot === -1) {
      const inner = map[prefix + setting];
      if (inner && typeof inner === 'object') {
        for (const [k, v] of Object.entries(inner)) map[`${prefix}${setting}.${k}`] = v;
      }
      map[prefix + setting] = value;
      return;
    }
    const key = setting.slice(0, dot), rest = setting.slice(dot + 1);
    const existing = map[prefix + key];
    if (existing === undefined) { const m = {}; put(m, '', rest, value); map[prefix + key] = m; }
    else if (existing && typeof existing === 'object') put(existing, '', rest, value);
    else put(map, `${prefix}${key}.`, rest, value);
  };
  for (const k of Object.keys(flat || {}).sort()) put(out, '', k, flat[k]);
  return out;
}

/** A PUT body's scope, flat or nested (or both), as flat keys; a null stays null (it clears the key). */
export function flattenSettings(block, prefix = '', out = {}) {
  if (!block || typeof block !== 'object' || Array.isArray(block)) return out;
  for (const [k, v] of Object.entries(block)) {
    const key = prefix ? `${prefix}.${k}` : k;
    if (v && typeof v === 'object' && !Array.isArray(v)) flattenSettings(v, key, out);
    else out[key] = v === null ? null : String(v);
  }
  return out;
}

/** One segment of a filter_path against one object key: `*` is any run of characters, nothing else is special. */
function segmentMatches(pattern, key) {
  if (pattern === key) return true;
  if (!pattern.includes('*')) return false;
  const re = new RegExp(`^${pattern.split('*').map((s) => s.replace(/[.+?^${}()|[\]\\]/g, '\\$&')).join('.*')}$`);
  return re.test(key);
}

/**
 * Elasticsearch's `filter_path` (include only), applied to an answer. Each comma-separated path is
 * split on dots into segments; a segment matches one object key (so a dotted key such as
 * "cluster.routing.allocation.enable" is ONE key, and `allocation` does not match it); `**` matches
 * any number of levels, `*` inside a segment any characters. What matches nothing is left out, and
 * an answer with nothing left is `{}`.
 */
export function applyFilterPath(obj, filterPath) {
  if (!filterPath) return obj;
  const paths = String(filterPath).split(',').map((p) => p.trim()).filter((p) => p && !p.startsWith('-')).map((p) => p.split('.'));
  if (!paths.length) return obj;
  const walk = (value, pats) => {
    if (Array.isArray(value)) {
      const kept = value.map((v) => walk(v, pats)).filter((v) => v !== undefined);
      return kept.length ? kept : undefined;
    }
    if (!value || typeof value !== 'object') return undefined;
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      const next = [];
      let whole = false;
      const step = (p) => {
        if (!p.length) return;
        if (p[0] === '**') {
          next.push(p);                       // ** still open: deeper levels
          step(p.slice(1));                   // ** as zero levels: this key against the rest
          return;
        }
        if (segmentMatches(p[0], k)) {
          if (p.length === 1) whole = true; else next.push(p.slice(1));
        }
      };
      for (const p of pats) step(p);
      if (whole) { out[k] = v; continue; }
      if (!next.length) continue;
      const sub = walk(v, next);
      if (sub !== undefined) out[k] = sub;
    }
    return Object.keys(out).length ? out : undefined;
  };
  return walk(obj, paths) || {};
}

/**
 * The answer to `GET <url>` for /_cluster/settings, from the stored scopes (flat keys):
 * `include_defaults=true` adds the defaults not set in either scope, `flat_settings=true` keeps the
 * keys flat (nested otherwise), and `filter_path` is applied last, as Elasticsearch does.
 */
export function clusterSettingsAnswer(url, { persistent = {}, transient = {} } = {}) {
  const q = new URLSearchParams(String(url).split('?')[1] || '');
  const flat = q.get('flat_settings') === 'true';
  const shape = (m) => (flat ? { ...m } : nestSettings(m));
  const body = { persistent: shape(persistent), transient: shape(transient) };
  if (q.get('include_defaults') === 'true') {
    const d = Object.fromEntries(Object.entries(DEFAULTS).filter(([k]) => !(k in persistent) && !(k in transient)));
    body.defaults = shape(d);
  }
  return applyFilterPath(body, q.get('filter_path'));
}
