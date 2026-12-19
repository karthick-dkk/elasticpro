/** Shared page pieces. */
import { offText } from '../core/collection.js';
import { h, mount, activatable, reconcile } from '../lib/dom.js';
import { sortTh, paintSortHeads } from '../lib/table-sort.js';
import { healthClass, ago, dt, diskUseText, bytes } from '../lib/fmt.js';
import { diskAgainstWatermarks } from '../core/disk-balance.js';
import { client, refreshAll, state, diskHeldLevel } from '../core/state.js';
import { idb } from '../lib/idb.js';
import { confirmDialog } from '../ui/modal.js';
import { showCredentialDialog } from '../ui/credential-dialog.js';
import { diagnoseCluster } from '../core/diagnose.js';
import { configErrorText } from '../core/volume-daily.js';
import { slmExempt, ulmLabel, ULM_WHY } from '../core/cluster-kind.js';
import { reposRead, listingsKnown } from '../core/snapshot-restorable.js';
import { trustCert, untrustCert, trustHostKey, untrustHostKey, tunnelSecret, tunnelReconnect } from '../core/es.js';
import { STATUS } from '../lib/charts.js';
import { usageLevel, USAGE_THRESHOLDS, fullestNode, clusterDiskPercent } from '../core/nodes-shards.js';
import { diskState, diskLines, firstDiskLine, DISK_HYSTERESIS } from '../core/alert-tuning.js';
import { HEAP_RAISE_READINGS, HEAP_CLEAR_PERCENT } from '../core/alert-rules.js';

export function card(title, sub, body, actions) {
  return h('section.card',
    h('header', h('h2', title), sub ? h('span.sub', sub) : null,
      actions ? h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } }, actions) : null),
    h('div.body', body));
}

/**
 * card(), kept between redraws in `cache` (lib/keyed.js nodeCache) under `key`: the same
 * <section> for as long as the title does not change, its subtitle changed in place, and its
 * body and actions put back with nodeCache.same — so a page that redraws on a timer touches
 * only the parts of the card whose text changed. `sub` is text. A body node kept elsewhere
 * (keptTable) can be passed as it is; never wrap one in a freshly built element, which would
 * pull it out of the page while the new tree is being built.
 */
export function keptCard(cache, key, title, sub, body, actions) {
  const shell = cache.get(`${key}:card`, `${title}|${actions ? 1 : 0}`, () => h('section.card',
    h('header', h('h2', title), h('span.sub'),
      actions ? h('div.card-acts', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } }) : null),
    h('div.body')));
  const subEl = shell.firstChild.children[1];
  const text = sub ? String(sub) : '';
  if (subEl.textContent !== text) subEl.textContent = text;
  subEl.hidden = !text;
  if (actions) reconcile(shell.firstChild.children[2], cache.sameAll(`${key}:act`, [actions]));
  mount(shell.lastChild, ...cache.sameAll(`${key}:body`, [body]));
  return shell;
}

/**
 * table(), kept the same way: the table (head and scroll box) is kept for as long as its
 * columns and whether it has rows stay the same, and `rows` are put into its kept <tbody> as
 * they are — pass them through cache.sameAll / cache.same so an unchanged row is the row
 * already on screen. A sorting head (opts.sort, a tableSort()) is kept too and brought up to
 * date in place — its arrow and aria-sort — so a sort never replaces the head under the
 * pointer; the rows, kept by their own keys, are only moved.
 */
export function keptTable(cache, key, headers, rows, opts = {}) {
  const none = !rows.length;
  const heads = headers.map((c) => (c instanceof Node ? c.outerHTML : c));
  const shell = cache.get(`${key}:table`, JSON.stringify([heads, none, opts.emptyText || '', opts.sort ? opts.sort.id || 1 : 0]), () => table(headers, [], opts));
  if (opts.sort) paintSortHeads(shell, opts.sort);
  if (!none) reconcile(shell.querySelector('tbody'), rows);
  return shell;
}

/**
 * A card the operator can fold away.
 *
 * Charts and bars start open: a picture is read at a glance, and one that has to be
 * unfolded first is one nobody looks at. Panels holding a table or a set of controls
 * start folded, because those are tall and are gone looking for rather than glanced at.
 * Either way the choice is remembered per panel, so it is made once — a remembered
 * choice always wins over the default here.
 */
const foldState = new Map();
const foldRead = new Map();

export function collapsible(title, sub, bodyFn, opts = {}) {
  const key = `fold:${opts.key || title}`;
  const openByDefault = opts.open !== undefined ? opts.open : false;
  const isOpen = foldState.has(key) ? foldState.get(key) : openByDefault;

  const body = h('div.body', { hidden: !isOpen }, isOpen ? bodyFn() : null);
  const chevron = h('span', { style: { display: 'inline-block', width: '11px', fontSize: '10px' } },
    isOpen ? '▾' : '▸');
  // The hint used to read "click to fold" whichever way the panel was, so a folded card
  // invited you to fold it again. It moves with the chevron, from one place, so the two
  // cannot disagree.
  const hint = h('span.muted', { style: { marginLeft: 'auto', fontSize: '11px' } },
    isOpen ? 'click to fold' : 'click to open');

  let head;
  const show = (open) => {
    body.hidden = !open;
    chevron.textContent = open ? '▾' : '▸';
    hint.textContent = open ? 'click to fold' : 'click to open';
    // Sighted users get the chevron and the hint; a screen reader gets this.
    head.setAttribute('aria-expanded', String(open));
  };

  const toggle = () => {
    const next = body.hidden;                    // hidden now => we are opening it
    if (next && !body.firstChild) mount(body, bodyFn());   // build on first open
    show(next);
    foldState.set(key, next);
    idb.setKV(key, next).catch(() => {});
  };

  // Restore the remembered choice; the first paint uses the default so nothing jumps.
  // Read once per panel per session: pages redraw on every push from the core, and a
  // storage read per panel per redraw was work that could only ever repeat an answer.
  let read = foldRead.get(key);
  if (!read) {
    read = { done: false };
    read.p = idb.getKV(key).then((v) => {
      if (v !== undefined && v !== null && !foldState.has(key)) foldState.set(key, v);
    }).catch(() => {}).finally(() => { read.done = true; });
    foldRead.set(key, read);
  }
  // Once it has been read, foldState already answered for this paint (isOpen above).
  if (!read.done) read.p.then(() => {
    if (!foldState.has(key)) return;
    const v = foldState.get(key);
    if (v === !body.hidden) return;
    if (v && !body.firstChild) mount(body, bodyFn());
    show(v);
  });

  head = h('header', {
    style: { cursor: 'pointer', userSelect: 'none' },
    'aria-expanded': String(isOpen),
    ...activatable(toggle),
  }, chevron, h('h2', title), sub ? h('span.sub', sub) : null, hint);

  return h('section.card', head, body);
}

export function pill(text, cls) {
  return h(`span.pill.${cls || healthClass(text)}`, h('i.dot'), String(text || 'unknown'));
}

export function statTile(k, v, d) {
  return h('div.stat', h('div.k', k), h('div.v', v), d ? h('div.d', d) : null);
}

/**
 * Why there is nothing here, and what to do about it.
 *
 * "No nodes returned" was the old shape, and it cannot be acted on: it leaves you unable
 * to tell whether the cluster has no nodes, the request failed, or you are not allowed
 * to see them. Three different situations, one sentence, no next step.
 *
 * So an empty state carries up to three things:
 *
 *   * **reason** — the one line, in the app's own voice: what is not here.
 *   * **detail** — the evidence, when there is any. A status and a path, usually. This
 *     is what separates "the cluster has none" from "we could not ask", which is the
 *     same distinction the rest of this codebase already insists on everywhere else.
 *   * **actions** — what to press. Absent when there is genuinely nothing to do, which
 *     is a real case and should not be padded with a button that does nothing.
 *
 * Passing a bare string still works and still reads as before, because most callers say
 * something true and short and do not need the rest.
 */
export function empty(reason, opts = {}) {
  const { detail = null, actions = null } = typeof opts === 'string' ? { detail: opts } : opts;
  if (!detail && !actions) return h('div.tbl-empty', reason);
  return h('div.tbl-empty.rich',
    h('div.why', reason),
    detail ? h('div.detail', detail) : null,
    // h() already drops null children, so no filtering here — a mutation test proved
    // the extra .filter(Boolean) was dead code.
    actions && actions.length ? h('div.acts', ...actions) : null);
}

/**
 * The empty state for something that could not be read, as opposed to something that is
 * genuinely empty.
 *
 * Kept separate so the two can never be written the same way by accident. An error is
 * not an absence, and a page that draws them identically is telling the operator the
 * cluster is fine when it has no idea.
 */
export function unreadable(what, reasonText, actions = null) {
  return empty(`${what} could not be read.`, {
    detail: h('span.mono', reasonText || 'the cluster gave no reason'),
    actions,
  });
}

/**
 * A tile: one big number (22 px) over a small upper-case label, with a 3 px colour edge on the
 * left — the Shard allocation and Query pressure cards of Nodes & shards are built from it.
 * `edge` is the colour (none for a plain tile); `title` carries the breakdown that is not on
 * screen; `extra` nodes go on the label line (a "show" link, a note).
 */
export function edgeTile(value, label, { edge = null, title = null, extra = null, alert = false } = {}) {
  return h(`div.edge-tile${alert ? '.alert' : ''}`, { title, style: edge ? { borderLeftColor: edge } : null },
    h('b.v', value),
    h('div.k', h('span', label), ...(Array.isArray(extra) ? extra : extra ? [extra] : [])));
}

/**
 * A table, optionally sortable by clicking its headers.
 *
 * A header carries `sort: 'key'` to become clickable, and `opts.sort` says which key is
 * active, which way, and what to do about a click: a tableSort() (lib/table-sort.js), or any
 * `{ key, dir, on(key), id? }`. The head itself is lib/table-sort.js sortTh — the one column
 * head every sortable table draws — so the arrow, the aria-sort, the keyboard and the
 * reverse-on-second-click are the same on every page.
 */
export function table(headers, rows, opts = {}) {
  const sort = opts.sort || null;
  const thead = h('thead', h('tr', ...headers.map((c) => {
    const key = c && c.sort;
    const style = c && c.width ? { width: c.width } : null;
    // A label can be a node — a select-all tick, for instance — so it is appended rather
    // than concatenated. Concatenating stringified an element into "[object HTMLInputElement]".
    const label = c && c.label instanceof Node ? c.label : String((c && c.label) ?? c);
    if (key && sort) return sortTh(sort, key, label, { num: !!c.num, attrs: { style }, title: c.title || null });
    return h(c && c.num ? 'th.num' : 'th', { style, title: (c && c.title) || null }, label);
  })));
  const tbody = h('tbody');
  if (!rows.length) tbody.append(h('tr', h('td', { colspan: headers.length }, empty(opts.emptyText || 'Nothing to show'))));
  rows.forEach((r) => tbody.append(r));
  return h('div.tbl-wrap', h('table.tbl', thead, tbody));
}

/** A button's action, with the button saying it is working until it is done. */
export async function act(btn, fn) {
  btn.disabled = true; const t = btn.textContent; btn.textContent = 'Working…';
  try { await fn(); } finally { btn.disabled = false; btn.textContent = t; }
}

/**
 * What is wrong with a cluster's connection, and what can be done about it here: a title,
 * a severity, the evidence (certificate, jump-host key) and the actions that answer it
 * (trust this certificate, unlock this key, enter credentials). The banner below draws it,
 * and anything else that offers a way out of a failed connection reads the same parts, so
 * two places can never offer different answers to the same failure.
 */
export function connectionProblem(cluster, onRetry) {
  const cl = client(cluster.id);
  const err = (cl && cl.lastError) || {};
  const kind = err.kind || '';
  const auth = cl && cl.state === 'auth_error';

  let title, cls = 'err', body = null, actions = [];
  const help = err.help ? h('div.sec', { style: { fontSize: '12px', marginTop: '5px' } }, err.help) : null;

  if (auth) {
    cls = 'warn'; title = 'authentication failed';
    actions.push(h('button.btn.sm.primary', { onclick: () => showCredentialDialog('auth_error') }, 'Enter credentials…'));
  } else if (kind === 'tls_untrusted' || kind === 'tls_pin_mismatch') {
    const c = err.cert || {};
    cls = 'warn';
    title = kind === 'tls_untrusted' ? 'certificate not trusted yet' : 'certificate CHANGED since it was pinned';
    body = h('div', { style: { marginTop: '6px', display: 'grid', gap: '3px', fontSize: '12px' } },
      kv('Subject', c.subject), kv('Issuer', c.self_signed ? `${c.issuer} (self-signed)` : c.issuer),
      kv('Valid', c.not_before && c.not_after ? `${c.not_before} → ${c.not_after}` : '–'),
      c.sans && c.sans.length ? kv('SAN', c.sans.join(', ')) : null,
      kv('SHA-256', c.sha256, true),
      err.pinned ? kv('Pinned', err.pinned, true) : null,
      help);
    if (kind === 'tls_untrusted') {
      actions.push(h('button.btn.sm.primary', {
        title: 'Pin exactly this certificate for this address. A different certificate will be refused later.',
        onclick: (e) => act(e.target, async () => { await trustCert(c.host, c.sha256); await refreshAll({ force: true }); }),
      }, 'Trust this certificate'));
    } else {
      actions.push(h('button.btn.sm.danger', {
        title: 'Only if the certificate was rotated on purpose.',
        onclick: (e) => act(e.target, async () => {
          const ok = await confirmDialog(`Replace the pinned certificate for ${c.host}?`,
            `Old  ${err.pinned}\nNew  ${c.sha256}\n\n` +
            'Do this only if you know the certificate was rotated on purpose. If it was not, ' +
            'something is sitting between you and this cluster.',
            { yes: 'replace the pin', danger: true });
          if (!ok) return;
          await untrustCert(c.host); await trustCert(c.host, c.sha256); await refreshAll({ force: true });
        }),
      }, 'Replace pin with the new certificate'));
    }
  } else if (kind === 'tunnel_error') {
    const tk = err.tunnelKind || '';
    const hk = err.hostKey || {};
    const jumpId = (err.tunnel && err.tunnel.id) || hk.jumpId || cluster.via;
    cls = 'warn';
    title = `jump host ${jumpId || ''} — ${String(tk || 'error').replace(/_/g, ' ')}`;
    body = h('div', { style: { marginTop: '6px', display: 'grid', gap: '4px', fontSize: '12px' } },
      err.tunnel ? kv('SSH', `${err.tunnel.user}@${err.tunnel.host}:${err.tunnel.port}`) : null,
      err.tunnel && err.tunnel.keyFile ? kv('Key file', err.tunnel.keyFile, true) : null,
      hk.fingerprint ? kv(hk.pinned ? 'Offered key' : 'Host key', `${hk.keyType} ${hk.fingerprint}`, true) : null,
      hk.pinned ? kv('Pinned key', hk.pinned, true) : null,
      help);
    if (tk === 'hostkey_unknown') {
      actions.push(h('button.btn.sm.primary', {
        title: 'Pin this host key. Verify it out-of-band first: ssh-keygen -lf on the jump host.',
        onclick: (e) => act(e.target, async () => { await trustHostKey(jumpId, hk.fingerprint); await refreshAll({ force: true }); }),
      }, 'Trust this host key'));
    } else if (tk === 'hostkey_mismatch') {
      actions.push(h('button.btn.sm.danger', {
        onclick: (e) => act(e.target, async () => {
          const ok = await confirmDialog(`Replace the pinned SSH host key for ${jumpId}?`,
            `Offered  ${hk.keyType || ''} ${hk.fingerprint || ''}\nPinned    ${hk.pinned || ''}\n\n` +
            'Do this only if the jump host was reinstalled or rekeyed on purpose. Otherwise the ' +
            'host you are reaching is not the one you pinned.',
            { yes: 'replace the key', danger: true });
          if (!ok) return;
          await untrustHostKey(jumpId); await trustHostKey(jumpId, hk.fingerprint); await refreshAll({ force: true });
        }),
      }, 'Replace pinned host key'));
    } else if (tk === 'passphrase_needed' || tk === 'passphrase_wrong') {
      const inp = h('input', { type: 'password', placeholder: 'key passphrase', autocomplete: 'off', style: { width: '180px' },
        onkeydown: (e) => { if (e.key === 'Enter') e.target.nextSibling.click(); } });
      actions.push(inp, h('button.btn.sm.primary', {
        onclick: (e) => act(e.target, async () => { await tunnelSecret(jumpId, { passphrase: inp.value }); inp.value = ''; await refreshAll({ force: true }); }),
      }, 'Unlock key'));
    } else if (tk === 'no_auth' || tk === 'auth_failed' || tk === 'key_unreadable') {
      const inp = h('input', { type: 'password', placeholder: `password for ${(err.tunnel && err.tunnel.user) || 'user'}`, autocomplete: 'off', style: { width: '200px' },
        onkeydown: (e) => { if (e.key === 'Enter') e.target.nextSibling.click(); } });
      actions.push(inp, h('button.btn.sm', {
        title: 'Session only — never written to disk.',
        onclick: (e) => act(e.target, async () => { await tunnelSecret(jumpId, { password: inp.value }); inp.value = ''; await refreshAll({ force: true }); }),
      }, 'Use a password instead'));
    } else {
      actions.push(h('button.btn.sm', { onclick: (e) => act(e.target, async () => { await tunnelReconnect(jumpId); await onRetry(); }) }, 'Reconnect tunnel'));
    }
  } else if (kind === 'blocked_readonly') {
    cls = 'warn'; title = 'blocked by read-only mode';
  } else {
    title = kind ? String(kind).replace(/_/g, ' ') : 'unreachable';
    body = help;
  }

  return { title, cls, body, actions, err };
}

/** Run the step-by-step connection diagnosis; a diagnosis that itself failed says so. */
export async function diagnose(cluster) {
  try { return await diagnoseCluster(cluster); }
  catch (e) { return { steps: [], verdict: 'error', title: 'Diagnosis failed', detail: e.message, fix: '' }; }
}

/** A diagnosis, drawn: the verdict, each step that answered or did not, and the next step. */
export function diagnosisPanel(d, onRetry) {
  return h('div.diag', { style: { marginTop: '-6px', marginBottom: '14px' } },
        h('div.card', h('div.body', { style: { display: 'grid', gap: '9px' } },
          h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center' } },
            h(`span.pill.${d.verdict === 'ok' ? 'green' : /tls|scheme/.test(d.verdict) ? 'yellow' : 'red'}`, h('i.dot'), String(d.verdict).replace('_', ' ')),
            h('b', d.title)),
          h('div.sec', { style: { fontSize: '12.5px', lineHeight: '1.55' } }, d.detail),
          h('div', { style: { display: 'grid', gap: '3px' } },
            ...d.steps.map((st) => h('div', { style: { display: 'flex', gap: '8px', alignItems: 'center', fontSize: '11.5px' } },
              h(`span.pill.${st.ok ? 'green' : 'red'}`, h('i.dot'), st.ok ? 'answered' : 'no answer'),
              h('span.mono.trunc', { style: { maxWidth: '520px' }, title: st.label }, st.label),
              h('span.muted', st.detail)))),
          d.fix && !/CA|trust store|policy/i.test(d.fix) ? h('div', { style: { fontSize: '12.5px', borderLeft: '2px solid var(--accent)', paddingLeft: '10px' } }, h('b', 'Next step: '), d.fix) : null,
          h('div', h('button.btn.sm', { onclick: onRetry }, 'Recheck')))));
}

/**
 * Connection problem banner. The core reports exactly what went wrong, and for the two
 * cases that need a human decision — an unknown certificate, an unknown jump-host key —
 * the decision is taken right here and the request retried.
 */
export function connectionBanner(cluster, onRetry) {
  const { title, cls, body, actions, err } = connectionProblem(cluster, onRetry);
  const out = h('div', { style: { display: 'grid', gap: '0' } });

  async function runDiagnosis(btn) {
    await act(btn, async () => {
      const node = diagnosisPanel(await diagnose(cluster), onRetry);
      const panel = out.querySelector('.diag');
      if (panel) panel.replaceWith(node); else out.append(node);
    });
  }

  const banner = h(`div.banner.${cls}`,
    h('div', { style: { minWidth: 0 } },
      h('div.ttl', `${cluster.name} — ${title}`),
      h('div.sec', { style: { fontSize: '12px' } }, err.message || 'No response from the cluster.'),
      h('div.mono.muted', { style: { fontSize: '11px', marginTop: '2px' } }, cluster.url + (cluster.via ? `  (via ${cluster.via})` : '')),
      body),
    h('div.acts', { style: { flexWrap: 'wrap' } },
      ...actions,
      h('button.btn.sm', { onclick: (e) => runDiagnosis(e.target) }, 'Diagnose'),
      h('button.btn.sm', { onclick: onRetry }, 'Retry')));

  out.append(banner);
  return out;
}

function kv(k, v, mono = false) {
  if (!v) return null;
  return h('div', { style: { display: 'flex', gap: '8px' } },
    h('span.muted', { style: { width: '78px', flex: 'none' } }, k),
    h(mono ? 'span.mono' : 'span', { style: { wordBreak: 'break-all', fontSize: mono ? '11px' : '12px' } }, v));
}

/**
 * The fullest data node, for the bar's tooltip: the watermarks apply to each node, and the
 * cluster-wide percentage can sit below them while one node is past them.
 */
function fullestOf(d) {
  const best = fullestNode(d.nodes);
  return best && (d.nodes || []).length > 1 ? best : null;
}

/** What a disk tone looks like (core/alert-tuning.js DISK_TONE): the bar's fill, and the figure's ink from yellow up. */
export const DISK_FILL = Object.freeze({ green: STATUS.good, yellow: STATUS.warning, red: STATUS.critical, darkred: 'var(--disk-crit)' });
// Dark red is not an ink: the figure sits on a dark red chip (ui/css .darkred), so it parts from red in every theme.
export const DISK_INK = Object.freeze({ yellow: 'var(--warning-ink)', red: 'var(--critical-ink)' });

const LEVEL_WORD = { warning: 'Warning', high: 'High', critical: 'Critical' };

/** A disk percentage against the configured lines (Config › Defaults): core/alert-tuning.js diskState. */
export const diskOf = (p, prev = null) => diskState(p, diskLines(state.defaults), prev);

/**
 * A cluster's disk figure as the Clusters list shows, colours and sorts it, and as its disk alert
 * is raised: core/nodes-shards.js clusterDiskPercent (the fullest data node) through diskState,
 * with the level the alert holds it at (state.js diskHeldLevel), so a row and its alert agree.
 * `{pct, node, of, level, tone, held, lines}`; `held` is true when the level is only the
 * hysteresis' (the disk is just under its line). `c` may be null (no held level).
 */
export function clusterDiskOf(c, d) {
  const cd = clusterDiskPercent(d && d.disk);
  const lines = diskLines(state.defaults);
  const prev = c ? diskHeldLevel(c.id) : null;
  const k = diskState(cd.pct, lines, prev);
  return { ...cd, ...k, held: !!k.level && k.level !== diskState(cd.pct, lines).level, lines };
}

/** The tone words a person reads, for a tooltip: "yellow from 80 %, red from 85 %, dark red from 90 %". */
export function diskRuleText(lines) {
  return [['warning', 'yellow'], ['high', 'red'], ['critical', 'dark red']]
    .filter(([lv]) => Number.isFinite(lines[lv])).map(([lv, word]) => `${word} from ${lines[lv]} %`).join(', ');
}

/**
 * What a cluster's coloured disk figure is, in words (clusterDiskOf): which figure, its level and
 * the lines. The Size % and the Disk usage bar on the Clusters list both say this.
 */
export function diskFigureText(k) {
  if (k.pct === null) return 'Disk use not known (no node or cluster figure in _cat/allocation): no colour.';
  const what = k.of === 'node' ? `Fullest data node ${k.node}: ${k.pct.toFixed(1)} % of its disk used` : `Cluster disk ${k.pct.toFixed(1)} % used (no node figure)`;
  const lv = k.level ? `${LEVEL_WORD[k.level]}${k.held ? `, held until it falls below ${k.lines[k.level] - DISK_HYSTERESIS} %` : ''}`
    : Number.isFinite(firstDiskLine(k.lines)) ? `below ${firstDiskLine(k.lines)} %` : 'no disk line set';
  return `${what} (${lv}). Colour: green below, ${diskRuleText(k.lines)}; the disk alert reads the same figure.`;
}

/**
 * Disk use as one value ("56 % · 156 of 279 GB") over a bar with a tick at the cluster's
 * high watermark — the bar and the figure are the whole cluster's (used ÷ total over the data
 * nodes). Its COLOUR is the cluster's disk level (clusterDiskOf: the fullest data node against
 * the disk lines, the figure the alert and the Size % read; `disk` passes the row's own), not
 * the watermarks (before 0.3.114 it was, so a cluster with raised watermarks drew 90 % green).
 * Where the cluster stands against its own watermarks (core/disk-balance.js
 * diskAgainstWatermarks — the same answer the CSV gives) is the tick, the note and the tooltip.
 */
export function diskCell(d, settings, { dataNodes = false, compact = false, disk = null } = {}) {
  if (!d || !isFinite(d.percent)) return h('span.muted', '\u2013');
  const w = diskAgainstWatermarks(d, settings);
  const k = disk || clusterDiskOf(null, { disk: d });
  const tone = k.tone ? `.${k.tone}` : '';
  const note = w.level === 'high' ? ' \u00b7 above high watermark' : w.level === 'low' ? ' \u00b7 above low watermark' : '';
  const node = fullestOf(d);
  // _cat/allocation lists the nodes that hold shards: data nodes. Master-only and
  // coordinating-only nodes are not in it, so the figure is theirs alone.
  const n = dataNodes && Array.isArray(d.nodes) ? d.nodes.length : 0;
  const title = `Bar: the cluster's disk, ${d.percent.toFixed(1)} % used. ${diskFigureText(k)} `
    + (w.known
      ? `Low watermark ${w.low} %, high ${w.high} % \u2014 `
        + (w.source === 'set' ? 'set on this cluster.'
          : w.source === 'reported-default' ? 'the cluster\u2019s own defaults (not changed).'
          : 'Elasticsearch\u2019s defaults (not set on this cluster).')
      : w.why)
    + (node && k.of !== 'node' ? ` Fullest node: ${node.name} ${node.percent.toFixed(0)} % (watermarks apply per node).` : '')
    + (n ? ` Summed over the ${n} data node${n === 1 ? '' : 's'} _cat/allocation lists; master-only and coordinating-only nodes hold no shards and are not counted.` : '');
  // The Clusters summary's cell (board 2026-11-05): a 40 px bar and "used / total" on one line,
  // clipped to the cell; the % lives in the Size cell beside it, the whole story in the tooltip.
  if (compact) {
    const u = bytes(d.used), t = bytes(d.total);
    const same = u !== '–' && t !== '–' && u.split(' ')[1] === t.split(' ')[1];
    const text = t === '–' ? `${Math.round(d.percent)} %` : `${u === '–' ? '–' : same ? u.split(' ')[0] : u} / ${t}`;
    return h('span.cl-dcell', { title, 'aria-label': title },
      h('span.cl-dbar', h(`i.disk-fill${tone}`, { style: { width: `${Math.min(100, Math.max(1.5, d.percent))}%` } })),
      h('span.cl-dtext', text));
  }
  // The figure on the first line; the watermark note and the node count on a second, so a
  // cell at 85 %+ grows down into its own row, never sideways into the next column.
  const sub = [];
  if (note) sub.push(note.replace(/^ \u00b7 /, ''));
  if (n) sub.push(`${n} data node${n === 1 ? '' : 's'}`);
  return h('div.disk-cell', { style: { minWidth: '150px' } },
    h(`span.disk-text${k.tone && k.tone !== 'green' ? tone : ''}`, diskUseText(d),
      sub.length ? h('span.disk-note', sub.join(' \u00b7 ')) : null),
    h('div.disk-bar', { role: 'img', title, 'aria-label': title },
      h(`i.disk-fill${tone}`, { style: { width: `${Math.min(100, Math.max(1.5, d.percent))}%` } }),
      w.known ? h('i.disk-tick', { style: { left: `${Math.min(100, w.high)}%` } }) : null));
}

export function lastSnapshotOf(data) {
  let best = null;
  Object.entries(data.snapshots || {}).forEach(([repo, list]) => {
    (list || []).forEach((s) => { if (!best || s.start > best.start) best = { ...s, repo }; });
  });
  return best;
}

/** Why "no snapshot" cannot be said of this cluster (a listing not read, or not readable), or ''. */
export function noSnapshotWhy(d) {
  if (!reposRead(d)) return 'The snapshot repositories have not been read';
  const k = listingsKnown(d);
  if (!k.unread.length) return '';
  return `${k.unread.length} of ${k.total} repositories not read: ${k.unread.map((x) => `${x.name} ${x.why}`).join('; ')}`;
}

/**
 * The last snapshot, quiet when it is fine: a success inside the allowed window is plain text.
 * Failed, partial, or a success older than `staleHours` (the same window the alert uses,
 * state.js snapshotAlertsFor) is coloured text with a dot — red for failed and overdue,
 * amber for partial.
 */
export function snapshotCell(s, staleHours, d = null) {
  if (!s) {
    const why = d ? noSnapshotWhy(d) : '';
    return why ? h('span.muted', { title: why }, 'not known') : h('span.muted', 'none');
  }
  const st = String(s.status || '').toUpperCase();
  const stale = isFinite(staleHours) && staleHours > 0 && Date.now() - s.start > staleHours * 3600 * 1000;
  const word = st === 'SUCCESS' ? (stale ? 'overdue' : 'success') : (st || 'unknown').toLowerCase().replace('_', ' ');
  const bad = st === 'FAILED' || (st === 'SUCCESS' && stale);
  const warn = st === 'PARTIAL';
  const first = bad || warn
    ? h(`span.q.${bad ? 'bad' : 'warn'}`, h('i.qdot', { 'aria-hidden': 'true' }), word)
    : h('span.q.ok', word);
  return h('div', { style: { display: 'grid', gap: '2px' } },
    first,
    h('span.muted', { style: { fontSize: '11px' }, title: dt(s.start) }, `${ago(s.start)} \u00b7 ${s.repo || ''}`));
}

/**
 * A cluster's last-snapshot cell. For a cluster that expects no snapshots (ULM on, SLM none —
 * core/cluster-kind.js slmExempt, the rule the alerts follow too) "none" is "ULM · s3 <bucket>",
 * and an old success is not overdue; a failed or partial one still shows as one.
 */
export function snapshotCellFor(c, d, staleHours) {
  // Switched off for the cluster (Edit cluster › Collection): never asked — "off", and where.
  if (d && d.switchedOff && d.switchedOff.snapshots) return h('span.muted.snap-off', { title: `${offText('snapshots')}.` }, 'Off');
  const s = lastSnapshotOf(d || {});
  if (!slmExempt(c)) return snapshotCell(s, staleHours, d || {});
  if (!s) return h('span.cl-ulm', { title: ULM_WHY }, ulmLabel(c));
  return snapshotCell(s, 0);
}

/** The amber banner for a volume reply's `configError`; null when there is none. */
export function configErrorBanner(err) {
  return err ? h('div.banner.warn.vol-config-error', { role: 'status' }, configErrorText(err)) : null;
}

/** The fill and the ink for a heap or load level (core/nodes-shards.js usageLevel); a disk's are DISK_FILL / DISK_INK. */
const LEVEL_FILL = { ok: STATUS.good, warn: STATUS.warning, crit: STATUS.critical };
const LEVEL_INK = { warn: 'var(--warning-ink)', crit: 'var(--critical-ink)' };

/**
 * A percentage as the bar the Disk column has always drawn: a thin track, the filled part
 * coloured by `kind`: 'disk' by core/alert-tuning.js diskState (the disk lines, 80/85/90 by
 * default: yellow, red, dark red), 'heap' and 'load' (RAM, CPU, load) by nodes-shards.js
 * USAGE_THRESHOLDS — and the number beside it, in the level's ink from amber up, so colour is never the
 * only signal. A figure the node did not report is a dash. Drawn by the Nodes & shards page
 * and the Clusters › Overview nodes panel; here so the two cannot drift. `text` replaces the
 * number (load's "3.5 / 2.1"), `suffix` follows it in grey, `digits` rounds it.
 */
/** The heap column's tooltip on every node table: the lines it is coloured by (USAGE_THRESHOLDS, the one definition). */
export const HEAP_TITLE = `JVM heap used. Amber from ${USAGE_THRESHOLDS.heap.warn} %, red above ${USAGE_THRESHOLDS.heap.crit} %: the line the High alert counts (raised after ${HEAP_RAISE_READINGS} readings in a row above it; it clears below ${HEAP_CLEAR_PERCENT} %).`;

export function usageBar(p, kind, title, { text = null, suffix = null, digits = null } = {}) {
  if (!isFinite(p)) return h('span.muted', '–');
  let fill, ink, chip = false;
  if (kind === 'disk') { const t = diskOf(p).tone; fill = DISK_FILL[t]; ink = DISK_INK[t]; chip = t === 'darkred'; }
  else { const level = usageLevel(p, kind); fill = LEVEL_FILL[level]; ink = LEVEL_INK[level]; }
  return h('div.use-bar', { title },
    h('div.bar-mini', h('i', { style: { width: `${Math.min(100, Math.max(1.5, p))}%`, background: fill } })),
    h(`span.use-num${chip ? '.darkred' : ''}`, { style: ink ? { color: ink, fontWeight: 640 } : null },
      text !== null ? text : `${digits === null ? p : p.toFixed(digits)}%`),
    suffix ? h('span.muted', { style: { fontSize: '11px', whiteSpace: 'nowrap' } }, suffix) : null);
}
