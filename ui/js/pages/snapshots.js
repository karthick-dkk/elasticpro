/** Page 5 — snapshots, SLM policies and repositories: what exists, and managing it. */

import { h, mount, $ } from '../lib/dom.js';
import { tableSort } from '../lib/table-sort.js';
import { nodeCache, objId } from '../lib/keyed.js';
import { num, dt, dur, ago, toCsv, download, plural, bytes } from '../lib/fmt.js';
import { state, client, activeClusters, fetchSnapshots, fetchOverview, ensureFullSnapshots, expectChange,
         fleetMode, datasetFreshness, demandDataset, clusterRev, askForPage } from '../core/state.js';
import { freshnessBar } from '../lib/freshness.js';
import { coverageStrip } from '../lib/charts.js';
import { card, collapsible, pill, statTile, table, empty } from './common.js';
import { intent, navigateTo } from '../core/intent.js';
import { confirmDialog } from '../ui/modal.js';
import { writesAllowed, syncWrites, ensureWrites, roleMayWrite } from '../core/writes.js';
import { rowMenu, ICON, toast, popover } from '../ui/menu.js';
import { trackTask, snapshotPoll } from '../ui/tasks.js';
import {
  createSnapshotDialog, snapshotDetailsDialog, restoreSnapshotDialog, deleteSnapshot,
  deleteIndicesDialog, createRepositoryDialog, deleteRepository, verifyRepository, cleanupRepository,
  snapshotIndicesDialog, deleteSnapshotsDialog, editSlmPolicyDialog, deleteSlmPolicyDialog,
} from '../ui/snapshot-dialogs.js';
import { snapshotSelectable, NOT_SELECTABLE_WHY } from '../core/snapshot-admin.js';
import { pagerBar } from '../lib/pager.js';
import { lifecycleView, logPatternOf } from '../core/lifecycle-errors.js';
import { slmExempt, ulmLabel, ULM_WHY, clusterKindRev } from '../core/cluster-kind.js';
import { takeFocus, revealFocus } from '../core/focus.js';
import { isOff, offText } from '../core/collection.js';
import { listingTitle, listingEmptyText, repoOverview, openRepo, spanTitle, repoEmptyFacts } from '../core/snapshot-evidence.js';
import { leftOutShort, leftOutText, repoBytesOf, repoMeasureText, repoMeasureLeft, repoProofText, repoShareData, repoShareable, sameLocation, REPO_SIZE_INFO } from '../core/volume.js';
import { backupDisk, capacityBytes, levelClass, whenText, objectStorage, RATE_DAYS } from '../core/backup-disk.js';
import { seededSizeCache, sizesFrom, measureNow, getRepoSizes, EVERY_DAYS } from '../core/repo-size.js';
import { diskLines } from '../core/alert-tuning.js';
import { sharePut } from '../play/api.js';
import { logMapButton } from '../ui/log-map.js';
import { ensureAvailabilityData, availabilityInput, tilesView, bandView, dataSig } from '../ui/log-availability-view.js';
import { logAvailability, DEFAULT_PATTERN } from '../core/log-availability.js';
import { repoListing, cutText, spanText, snapshotCover, availability, reposRead, noRepository } from '../core/snapshot-restorable.js';
import { serverZoneName } from '../core/es.js';
import { browserZone } from '../core/log-range.js';
import { hideAddress, scrubFresh } from '../core/evidence.js';
import { SNAPSHOT_PAGE_SIZES, snapshotPage, snapshotCsvRows, filterSnapshots, sortSnapshots,
         SNAPSHOT_SORTS, DEFAULT_SNAPSHOT_SORT, SNAPSHOT_COLUMNS, shownColumns } from '../core/snapshot-list.js';
import { cycleSort, sortCaption, sortOptions, parseSort, sortValue } from '../lib/sort-order.js';

let host = null;
/** The page's first node as last drawn: the router reuses #view, so `host` stays connected under other pages. */
let shown = null;
const onScreen = () => !!host && host.isConnected && (shown === null || shown.isConnected);
/**
 * Page state, kept for as long as the tab is open (like the Indices page's): which view,
 * which repository per cluster, the page and search per cluster, and rows per page.
 */
// `sort` is per cluster, like the search; `hiddenCols` is one choice for the tab — the
// columns a person wants to see do not change with the cluster they look at.
const ui = { open: {}, days: 60, page: {}, q: {}, perPage: SNAPSHOT_PAGE_SIZES[0], sort: {}, hiddenCols: new Set(), logOpen: {} };
/** The snapshot list's remembered order (lib/table-sort.js); its Sort select and headers set it. */
const SNAP_SORT = tableSort('snapshots', { initial: DEFAULT_SNAPSHOT_SORT });

/**
 * The ticked snapshots, per cluster and repository, by name — kept while the tab is open, like
 * the Indices page's selection. Only an admin ticks anything (core/writes.js roleMayWrite).
 */
const picked = new Map();
function selectionOf(clusterId, repo) {
  const k = `${clusterId}\u0001${repo}`;
  if (!picked.has(k)) picked.set(k, new Set());
  return picked.get(k);
}

/** Which section an alert's link wants open and in view (core/focus.js): repos | policies. */
let focusSection = null;

export function render(el) {
  host = el;
  shown = null;
  { const f = takeFocus('snapshots'); if (f) { if (f.view === 'summary' || f.section) ui.open = {}; focusSection = f.section || null; } }
  el.classList.add('dense');   // long tables: fit more on one screen
  // Arriving with a view asked for (the Clusters page's "Repo" opens the repositories).
  if (intent.snapshots && intent.snapshots.view === 'summary') ui.open = {};
  intent.snapshots = null;
  // Log availability is closed each time the page opens; the measured sizes are read afresh —
  // and the blocks built on the last visit are not reused for them (blockSig carries sizesRev),
  // or a card from a minute ago (still "Measuring…") would stay and never read or share again.
  ui.logOpen = {};
  sized.clear();
  sizesRev++;
  laProblems.clear();
  laSettled.clear();
  syncWrites().then(draw).catch(() => {});
  draw();
  loadFull();
}
export function onData() { if (host && host.isConnected) draw(); }

/**
 * The verbose listing, for the clusters on screen. The overview's own listing is the light
 * _cat one, which counts snapshots but cannot say which days of indices they hold — and
 * that is most of what this page is for. A no-op without the fleet cache, whose refresh
 * already reads the verbose one.
 */
async function loadFull() {
  const list = activeClusters();
  // Under a policy that fetches nothing on its own the repositories, SLM and the listing
  // are not known until this page asks for them.
  askForPage(list.map((c) => c.id), ['health', 'policies', 'ilm_assign', 'snapshots']).catch(() => {});
  // Many clusters: one message to the core for all of them, answers arriving as pushes.
  // Holding a request open per cluster queued a hundred of them in front of every click.
  // One or two: asked and waited for, so the page fills in without a round of pushes.
  if (list.length > 2 && await demandDataset(list.map((c) => c.id), 'snapshots_full').catch(() => false)) return;
  await Promise.all(list.map((c) => ensureFullSnapshots(c.id).catch(() => {})));
  if (host && host.isConnected) draw();
}

/**
 * Each cluster's block, kept between redraws and rebuilt only when its cluster or this
 * page's settings changed (lib/keyed.js). On "All clusters" that is a hundred-odd blocks of
 * tiles, tables and a coverage strip; rebuilding every one of them on every push from the
 * core held the window for seconds at a time. A redraw also builds for at most BUILD_MS
 * and shows the rest as placeholders, filled in on the ticks that follow — so opening the
 * page or a refresh landing never holds the window for the whole fleet at once.
 */
const BUILD_MS = 40;
const built = nodeCache({ budgetMs: BUILD_MS });
let moreTimer = null;
const minute = () => Math.floor(Date.now() / 60000);

/** SLM / ILM beside the cluster's name: the Clusters page's pill and rule (lifecycle-errors.js), why in its tooltip. */
function lifecyclePill(kind, d, c) {
  const v = lifecycleView(kind, d, logPatternOf(c, state.defaults), c);
  return h(`span.pill.${v.tone}`, { title: v.why }, h('i.dot'), `${kind} ${v.word}`);
}

function blockSig(c) {
  // The page and the search are not here: moving through pages or typing redraws only the
  // table under them (see snapshotsCard), and a rebuild reads them from `ui` anyway.
  return [clusterRev(c.id), objId(state.data.get(c.id)), objId(client(c.id)), ui.open[c.id] || '', ui.days,
    ui.perPage, writesAllowed(), roleMayWrite(), fleetMode(), folded(), focusSection, minute(), clusterKindRev(),
    sizesRev, ui.logOpen[c.id] ? `la:${dataSig(c)}:${laSettled.has(c.id)}:${[...(laProblems.get(c.id) || new Map()).values()].join('|')}` : ''].join('|');
}

/**
 * On "All clusters" with more than this many clusters each cluster's section starts
 * folded: open, every one is tiles, a table and a strip — 11,458 DOM nodes at 120
 * clusters. Folded, it is a header line until somebody opens it, and that choice is
 * remembered per cluster like every other fold.
 */
const FOLD_ABOVE = 20;
let fold = false;              // decided once per draw(), read by every block it builds
const folded = () => fold;

function placeholder(c) {
  return h('section.lazy-block', { style: { marginBottom: folded() ? '10px' : '22px', minHeight: folded() ? '40px' : '360px' } },
    h('h2', { style: { fontSize: '14px', margin: '0 0 8px' } }, c.name),
    h('div.muted', 'Loading…'));
}

function draw() {
  const list = activeClusters();
  fold = state.selected === 'all' && list.length > FOLD_ABOVE;
  built.begin();
  const blocks = list.map((c) => built.get(c.id, blockSig(c), () => clusterBlock(c), () => placeholder(c)));
  mount(host, ...blocks, list.length ? null : empty('No cluster selected'));
  shown = host.firstChild;
  built.end();
  if (focusSection && revealFocus(host, `[data-focus="${focusSection}"]`)) focusSection = null;
  if (built.incomplete && !moreTimer) {
    moreTimer = setTimeout(() => { moreTimer = null; if (host && host.isConnected) draw(); }, 0);
  }
}

/**
 * Re-read repositories and snapshots after something changed them.
 *
 * With the fleet cache there is nothing to ask: the core re-reads the snapshot datasets 3 s
 * after any write through it succeeds, and the answer arrives here as a data event — the
 * page redraws with it. Without it, the overview (repositories) now and the listing once
 * more when the snapshot has had time to register.
 */
async function reload(c) {
  if (fleetMode()) { draw(); return; }
  await fetchOverview(c.id);
  expectChange(c.id, 'snapshots');
  draw();
}

/**
 * Whether this cluster's repositories and SLM policies have been read. Unknown is not
 * none: `d.repos` is an empty list until they are, and "no repositories" would say a
 * cluster has none when nobody has looked. Without the fleet cache they come with the
 * overview, which the page always reads.
 */
const policiesRead = (id) => (!fleetMode() || datasetFreshness(id, 'policies').ts > 0) && reposRead(state.data.get(id));

/** Which dataset the listing on screen came from, for its freshness line. */
function listingFreshness(c, d, repo) {
  const src = (d.snapshotsSource || {})[repo];
  return datasetFreshness(c.id, src === 'verbose' || src === 'mixed' ? 'snapshots_full' : 'snapshots');
}

function clusterBlock(c) {
  // Snapshots switched off for the cluster (Edit cluster › Collection): nothing is asked; the
  // block says so and where, in place of "not read yet".
  if (isOff(c, 'snapshots')) {
    return h('section.lazy-block.snap-off', { style: { marginBottom: '10px' } },
      h('h2', { style: { fontSize: '14px', margin: '0 0 4px' } }, c.name),
      h('div.muted', { style: { fontSize: '12px' } }, `${offText('snapshots')}.`));
  }
  if (!folded()) return clusterSection(c);
  const d = state.data.get(c.id) || {};
  const repos = d.repos || [];
  // Unknown is not zero: a listing not read yet says so rather than "0 snapshots".
  const lists = repos.map((r) => repoListing(d, r));
  const known = lists.filter((l) => l.rows);
  const listed = lists.length && !known.length ? null : known.reduce((n, l) => n + l.rows.length, 0);
  const least = known.some((l) => l.cut) ? 'at least ' : '';
  const unread = lists.length - known.length;
  const sub = [policiesRead(c.id) ? plural(repos.length, 'repository', 'repositories') : 'repositories not read yet',
    listed === null ? 'snapshots not read' : !listed && slmExempt(c) ? ulmLabel(c)
      : !lists.length && !policiesRead(c.id) ? 'snapshots not read yet' : `${least}${plural(listed, 'snapshot')}`,
    unread && known.length ? `${unread} of ${plural(lists.length, 'repository', 'repositories')} not read` : ''].filter(Boolean).join(' · ');
  return h('div', { style: { marginBottom: '10px' } },
    collapsible(c.name, sub, () => clusterSection(c), { key: `snap-cluster-${c.id}`, open: false }));
}

function clusterSection(c) {
  const d = state.data.get(c.id) || {};
  const repos = d.repos || [];
  // Two levels: the repositories and policies first, one repository's snapshots once it is opened.
  const open = openRepo(ui.open[c.id], repos);
  const selected = open || (repos[0] && repos[0].name);
  const listing = selected ? repoListing(d, repos.find((r) => r.name === selected)) : null;
  const snaps = (listing && listing.rows) || [];

  return h('section.lazy-block', { style: { marginBottom: '22px' } },
    h('div', { style: { display: 'flex', alignItems: 'center', gap: '10px', marginBottom: '10px', flexWrap: 'wrap' } },
      h('h2', { style: { fontSize: '14px', margin: 0 } }, c.name),
      d.slmStatus ? lifecyclePill('SLM', d, c) : null,
      d.ilm ? lifecyclePill('ILM', d, c) : null,
      // No snapshots expected here: its logs are archived to S3 by ULM (core/cluster-kind.js).
      slmExempt(c) ? h('span.pill.grey.snap-ulm', { title: ULM_WHY }, ulmLabel(c)) : null,
      h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '10px', alignItems: 'center' } },
        // The listing's own age and a Refresh that re-reads it now (the verbose one).
        freshnessBar(selected ? scrubFresh(listingFreshness(c, d, selected), c) : 0, () => fetchSnapshots(c.id), { label: 'snapshots', dense: true }))),
    open
      ? openedRepoView(c, d, repos, open, snaps, listing)
      : repositoriesView(c, d, repos));
}

/** Why this cluster's repositories cannot be read right now, or '' when they can. */
function unreadableReason(c) {
  const cl = client(c.id);
  if (!cl || !cl.state || ['ok', 'online', 'connecting', 'unknown'].includes(cl.state)) return '';
  const le = cl.lastError || {};
  return hideAddress(le.message, c) || le.kind || cl.state;
}

function repoSelect(c, repos, selected) {
  const s = h('select', { 'aria-label': 'Repository',
    onchange: (e) => { ui.open[c.id] = e.target.value; ui.page[c.id] = 0; draw(); } },
    ...repos.map((r) => h('option', { value: r.name }, `${r.name} (${r.type})`)));
  s.value = selected || '';
  return s;
}

/* ------------------------------- Snapshots view -------------------------------- */

/** The search bar, the sort and column controls, and the snapshot list — nothing else. */
function snapshotsView(c, repos, selected, snaps, listing) {
  const holder = h('div');
  const sub = h('span', '');
  // Ticks and the bar they bring (admins only). The head tick means every snapshot the search
  // matches, on every page — as on the Indices page — and the bar acts on every ticked one.
  const sel = roleMayWrite() ? selectionOf(c.id, selected) : null;
  const bulk = h('div.snap-bulk', { hidden: true });
  const matching = () => snapshotPage(snaps, { text: ui.q[c.id] || '', page: 0, perPage: ui.perPage, sort: sortOf() }).rows;
  const paintSel = () => {
    if (!sel) return;
    const rows = matching().filter(snapshotSelectable);
    const box = holder.querySelector('input.snap-all');
    if (box) {
      const all = rows.length > 0 && rows.every((s) => sel.has(s.id));
      box.checked = all;
      box.indeterminate = !all && rows.some((s) => sel.has(s.id));
      box.disabled = !rows.length;
      box.title = all ? 'Clear the selection' : `Select every snapshot the search matches (${num(rows.length)}, on every page)`;
    }
    bulk.hidden = !sel.size;
    mount(bulk, sel.size ? bulkBar() : null);
  };
  const bulkBar = () => {
    // In the order the list is sorted, so the confirmation reads like the list.
    const names = sortSnapshots(snaps, sortOf()).filter((s) => sel.has(s.id)).map((s) => s.id);
    return h('div', { style: { display: 'flex', gap: '6px', alignItems: 'center', flexWrap: 'wrap', padding: '0 0 8px' } },
      h('span', { style: { fontWeight: 640, fontSize: '12px' } }, `${num(names.length)} selected`),
      h('button.btn.sm.danger', { type: 'button', 'data-act': 'bulk-delete',
        title: `Delete the ${num(names.length)} ticked snapshot${names.length === 1 ? '' : 's'}` + (writesAllowed() ? '' : ' (asks to allow writes first)'),
        onclick: () => deleteSnapshotsDialog(c, selected, names, {
          onChanged: async () => { sel.clear(); repaint(); await reload(c); } }) }, 'Delete…'),
      h('button.btn.sm.ghost', { type: 'button', 'data-act': 'bulk-clear', onclick: () => { sel.clear(); repaint(); } }, 'Clear'));
  };
  const selection = () => (sel ? {
    has: (id) => sel.has(id),
    toggle: (s, on) => { if (on) sel.add(s.id); else sel.delete(s.id); paintSel(); },
    head: h('input.snap-all', { type: 'checkbox', style: { cursor: 'pointer' }, 'aria-label': 'Select every snapshot the search matches',
      // Read the matching set at the click, not at the draw.
      onchange: (e) => { for (const s of matching().filter(snapshotSelectable)) { if (e.target.checked) sel.add(s.id); else sel.delete(s.id); } repaint(); } }),
  } : null);
  // The last order chosen on any cluster is remembered per browser (lib/table-sort.js) and is
  // where a cluster not sorted yet this session opens.
  const sortOf = () => ui.sort[c.id] || SNAP_SORT.sort || DEFAULT_SNAPSHOT_SORT;
  const setSort = (next) => { ui.sort[c.id] = next; SNAP_SORT.set(next); ui.page[c.id] = 0; sortSel.value = sortValue(next); repaint(); };
  const repaint = () => {
    const sort = sortOf();
    const { rows, slice } = snapshotPage(snaps, { text: ui.q[c.id] || '', page: ui.page[c.id] || 0, perPage: ui.perPage, sort });
    // Written back clamped: a search that shrank the list must not leave the page pointing
    // past its end, where Previous would appear to do nothing.
    ui.page[c.id] = slice.page;
    const q = (ui.q[c.id] || '').trim();
    const order = sortCaption(sort, SNAPSHOT_SORTS);
    sub.textContent = !snaps.length ? '' : q
      ? `${num(rows.length)} of ${num(snaps.length)} match · ${order}`
      : `${cutText(listing) || `${num(snaps.length)} total`} · ${order}`;
    if (snaps.length && q && listing && listing.cut) sub.textContent += ` · ${cutText(listing)} read`;
    // A snapshot deleted since it was ticked is no longer ticked.
    if (sel) { const ids = new Set(snaps.map((s) => s.id)); for (const id of [...sel]) if (!ids.has(id)) sel.delete(id); }
    mount(holder,
      bulk,
      snapTable(c, selected, slice.rows, { searching: !!q, sort, onSort: setSort, hidden: ui.hiddenCols, select: selection() }),
      snaps.length ? pagerBar(slice, (p) => { ui.page[c.id] = p; repaint(); }, {
        label: 'snapshots', numbers: true,
        sizes: SNAPSHOT_PAGE_SIZES, perPage: ui.perPage,
        onSize: (n) => { ui.perPage = n; ui.page = {}; draw(); },
      }) : null);
    const shown = `${shownColumns(ui.hiddenCols).length} of ${SNAPSHOT_COLUMNS.length} columns shown`;
    colsBtn.setAttribute('aria-label', `More: choose columns (${shown})`);
    colsBtn.title = `Choose which columns the list shows · ${shown} · Export CSV keeps them all`;
    paintSel();
  };

  // The Sort select and the column headers are one control: either changes `ui.sort`,
  // and both show the same order.
  const sortSel = h('select', { 'aria-label': 'Sort snapshots', style: { minWidth: '220px' },
    onchange: (e) => setSort(parseSort(e.target.value, SNAPSHOT_SORTS, DEFAULT_SNAPSHOT_SORT)) },
    ...sortOptions(SNAPSHOT_SORTS).map((o) => h('option', { value: o.value }, o.label)));
  sortSel.value = sortValue(sortOf());

  // Which columns to show, behind a ⋮ like the row menus and the Zabbix widgets' toolbars:
  // the toolbar carries no "Columns · 7 of 9" caption, the count is in the menu and on the
  // trigger's label. Snapshot cannot be hidden; the export keeps every column, so hiding one
  // here loses nothing from the file handed over.
  const colsBtn = h('button.btn.sm.menu-trigger', { type: 'button', 'aria-haspopup': 'dialog', 'aria-expanded': 'false',
    onclick: (e) => popover(e.currentTarget, (ctx) => h('div', { style: { display: 'grid', gap: '2px' } },
      h('div.muted', { style: { fontSize: '11px', paddingBottom: '4px' } },
        `${shownColumns(ui.hiddenCols).length} of ${SNAPSHOT_COLUMNS.length} shown · Export CSV keeps every column`),
      ...SNAPSHOT_COLUMNS.map((col) => h('label', { style: { display: 'flex', gap: '8px', alignItems: 'center', height: '24px', fontSize: '12.5px',
          color: col.fixed ? 'var(--text-muted)' : null, cursor: col.fixed ? 'default' : 'pointer' } },
        h('input', { type: 'checkbox', checked: col.fixed || !ui.hiddenCols.has(col.key), disabled: col.fixed,
          'aria-label': `Show the ${col.label} column`,
          onchange: (ev) => { if (ev.target.checked) ui.hiddenCols.delete(col.key); else ui.hiddenCols.add(col.key); repaint(); ctx.rebuild(); } }),
        h('span', col.label), col.fixed ? h('span.muted', { style: { fontSize: '10.5px' } }, 'always') : null)),
      h('button.btn.sm.ghost', { style: { justifySelf: 'start', marginTop: '4px' }, disabled: !ui.hiddenCols.size,
        onclick: () => { ui.hiddenCols.clear(); repaint(); ctx.rebuild(); } }, 'Show all columns')),
      { title: 'Show columns', width: '240px' }) }, '⋮');
  repaint();

  const search = h('input', {
    type: 'search', value: ui.q[c.id] || '', 'aria-label': 'Search snapshots',
    placeholder: 'snapshot name, status, or an index it holds…',
    style: { minWidth: '280px' },
    oninput: (e) => { ui.q[c.id] = e.target.value; ui.page[c.id] = 0; repaint(); },
  });

  return h('div',
    h('div.toolbar', { style: { marginBottom: '10px', display: 'flex', gap: '8px', alignItems: 'flex-end', flexWrap: 'wrap' } },
      repos.length ? h('label.field', 'Repository', repoSelect(c, repos, selected)) : null,
      h('label.field', { style: { flex: '1', maxWidth: '520px' } }, 'Search snapshots', search),
      h('label.field', 'Sort', sortSel),
      colsBtn),
    card(listingTitle(selected), sub, holder,
      [
        h('button.btn.sm.primary', {
          disabled: !repos.length,
          title: repos.length ? 'Start a snapshot now' : 'Register a repository first (back on Repositories → + Add repository)',
          onclick: async () => {
            const made = await createSnapshotDialog(c, repos, selected);
            if (made) await reload(c);
          },
        }, '+ Create snapshot'),
        h('button.btn.sm', {
          disabled: !snaps.length,
          title: 'Every snapshot that matches the search, in the order shown — all pages and all columns, not just this page',
          onclick: () => download(`snapshots-${c.id}-${selected}.csv`,
            toCsv(snapshotCsvRows(sortSnapshots(filterSnapshots(snaps, ui.q[c.id] || ''), sortOf()), listing,
              { repo: selected, inc: sizesOf(c).inc, total: sizesOf(c).total })), 'text/csv'),
        }, 'Export CSV'),
      ]));
}

/* ---------------------------- Snapshot Summary view ---------------------------- */

/* ------------------------------ Repositories view ------------------------------ */

/** Mark a section so a link from an alert can scroll to it (core/focus.js revealFocus). */
function focusable(name, el) { el.dataset.focus = name; return el; }

/**
 * What the page opens on: the backup disk, the repositories and the SLM policies, and the log
 * availability row (closed), and no snapshot list. */
function repositoriesView(c, d, repos) {
  const policies = d.slm || [];
  const read = policiesRead(c.id);
  return h('div',
    backupCard(c, d),
    h('div', { style: { marginTop: '10px' } }, focusable('repos', card('Repositories',
      repos.length ? `${repos.length} registered · open one to see its snapshots` : read ? 'none registered' : 'not read yet',
      repoTable(c, d, repos),
      [h('button.btn.sm.primary', {
        onclick: async () => { if (await createRepositoryDialog(c, d.pathRepo || [])) await reload(c); },
      }, '+ Add repository')]))),
    h('div', { style: { marginTop: '10px' } },
      focusable('policies', card('Policies (SLM)',
        policies.length ? `${policies.length} configured` : read ? 'none configured' : 'not read yet',
        policies.length ? slmTable(c, policies, repos)
          : empty(!read ? 'SLM policies not read yet' : d.slmSupported === false ? 'SLM API not available on this cluster'
            : slmExempt(c) ? `No SLM policies configured — none expected: ${ulmLabel(c)}` : 'No SLM policies configured')))),
    logAvailRow(c));
}

/* ------------------------------- backup disk ------------------------------- */

/**
 * Each cluster's measured snapshot sizes (core/repo-size.js): the server's, merged into the
 * browser's own cache. Read once each time the page opens, and again after a Measure.
 */
const sized = new Map();
let sizesRev = 0;
const bump = () => { sizesRev++; if (onScreen()) draw(); };

function sizesOf(c) {
  let e = sized.get(c.id);
  if (!e) {
    e = { loading: true, store: null, inc: new Map(), total: new Map(), shards: new Map(), failed: new Map(), measuring: false, why: '' };
    sized.set(c.id, e);
    const cache = seededSizeCache(c.id);
    cache.ready.then(() => {
      if (sized.get(c.id) !== e) return;
      const s = sizesFrom(cache.server);
      Object.assign(e, { loading: false, store: cache.server, inc: cache.map, total: cache.totals, shards: cache.shards, failed: s.failed,
        why: cache.server ? '' : cache.serverWhy || 'the measurements kept on the server could not be read' });
      bump();
    });
  }
  return e;
}

const failedSet = (e) => new Set(e.failed.keys());
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
/** How often a Measure in progress is looked at (the light status form), and for how long at most. */
const MEASURE_POLL_MS = 3000;
const MEASURE_WAIT_MS = 25 * 60000;

/** Measure: the core measures this cluster's snapshots not measured yet; the card follows it. */
async function measure(c) {
  const e = sizesOf(c);
  if (e.measuring) return;
  const r = await measureNow(c.id);
  if (!r.ok) {
    toast(`Backup disk: ${r.why}`, r.kind === 'rate_limited' || r.kind === 'already_running' ? 'warn' : 'err', 8000, { meta: c.name });
    if (r.kind !== 'already_running') return;
  }
  e.measuring = true; e.queued = false; bump();
  const until = Date.now() + MEASURE_WAIT_MS;
  while (Date.now() < until && onScreen()) {
    await sleep(MEASURE_POLL_MS);
    const g = await getRepoSizes(c.id, { statusOnly: true });
    if (!g.ok || !(g.store.running || g.store.queued)) break;
    // Queued behind another cluster: said so, not "Measuring…".
    if (e.queued !== !!g.store.queued) { e.queued = !!g.store.queued; bump(); }
  }
  sized.delete(c.id);
  bump();
}

/** The not-known cell of a size: its short words, and why and what to do in its hover. */
function notMeasured(text, why) {
  return h('span.muted', { title: why }, text);
}
const MEASURE_FIX = `Press Measure on Backup disk above; the server also measures new snapshots every ${EVERY_DAYS} days.`;

/**
 * Backup disk (design "Snapshot backup disk", 2026-12-02): every repository of the cluster
 * together. The figures are core/backup-disk.js's; a state that cannot be known says so and
 * names what would fix it.
 */
function backupCard(c, d) {
  const e = sizesOf(c);
  const store = e.store;
  const lines = diskLines(state.defaults);
  const f = backupDisk({ data: d, sizes: e.inc, totals: e.total, shards: e.shards, failed: failedSet(e), capacity: capacityBytes(c), lines });
  const repos = d.repos || [];
  const queued = e.measuring ? !!e.queued : !!(store && store.queued && !store.running);
  const running = e.measuring || !!(store && (store.running || store.queued));
  // Play's backups slide shows the same figure (play/backups.js): the size when whole, else "at
  // least" (or none), shared whenever it changes, so Play never keeps an exact size this page no
  // longer has. The record's time is now, when this figure was worked out against the listing
  // read now (the share keeps 48 h; the sizes are measured every few days); when the sizes
  // themselves were measured goes with it, `sizesAt`, and Play says that one. Only from listings
  // read in full (repoShareable): one not read yet, switched off, failed or cut is no news of the
  // size and never replaces what Reports or another page shared.
  if (!e.loading && store && store.measuredAt && repoShareable(d, f.m)) {
    const data = repoShareData(f.m, Number(store.measuredAt));
    const key = `${data.bytes}|${data.atLeast}|${data.sizesAt}`;
    if (e.shared !== key) {
      e.shared = key;
      sharePut('repoSize', c.id, Date.now(), data).catch(() => {});
    }
  }
  const sub = [repos.length > 1 ? `all ${repos.length} repositories together` : '',
    e.loading ? 'reading the measurements…' : store ? whenText(store) : e.why,
    f.m.of ? `${num(f.m.counted)} of ${num(f.m.of)}${f.m.more ? '+' : ''} snapshots` : ''].filter(Boolean).join(' · ');
  const off = isOff(c, 'snapshots');
  const label = queued ? 'Queued…' : running ? 'Measuring…' : f.state === 'part' ? 'Measure the rest' : f.state === 'notMeasured' ? 'Measure' : 'Measure again';
  const cap = store && store.capPerRun ? store.capPerRun : null;
  const btn = h('button.btn.sm', { type: 'button', 'data-act': 'measure-backup', disabled: running || off || !repos.length,
    title: off ? `${offText('snapshots')}.` : !repos.length ? 'No repository to measure'
      : `Ask the cluster the size of each snapshot not measured yet — one request per snapshot, one at a time${cap ? `, at most ${num(cap)} a press` : ''}. The server also does this every ${(store && store.everyDays) || EVERY_DAYS} days.`,
    onclick: () => measure(c) }, label);
  return focusable('backup', h('div.bk', card('Backup disk', sub, backupBody(c, d, f, e, lines), [btn])));
}

function backupBody(c, d, f, e, lines) {
  const line = (...parts) => h('div.bk-line', ...parts);
  const note = (text) => h('div.bk-note.muted', text);
  const running = f.m.running ? ` · ${plural(f.m.running, 'snapshot')} running, not counted` : '';
  const repoNames = (d.repos || []).map((r) => r.name);
  const added = f.added.bytes !== null ? ` · added ${bytes(f.added.bytes)} in the last ${RATE_DAYS} days` : '';
  if (e.loading) return line(h('span.muted', 'Reading the measured sizes…'));
  switch (f.state) {
    case 'unread': return line(h('span.muted', 'Not known: the repositories have not been read yet'));
    case 'none': return line(h('span.muted', 'No snapshot repository: nothing is backed up'));
    case 'notMeasured': return line(f.m.failed || f.m.unlisted.length || f.m.counted
      ? notMeasured(repoMeasureText(f.m, bytes), MEASURE_FIX)
      : h('span', `Repository size not measured · one request per snapshot, ${plural(f.m.of, 'snapshot')}${f.m.more ? ' and more not listed' : ''}${running}`));
    case 'part': {
      const most = f.freeAtMost === null ? ''
        : `Free at most ${f.freeAtMost <= 0 ? 'none' : bytes(f.freeAtMost)}${f.lastsAtMost === null || f.freeAtMost <= 0 ? '' : ` · lasts at most about ${plural(f.lastsAtMost, 'day')}`}`;
      return h('div',
        line(h('b', repoMeasureText(f.m, bytes)), running),
        most ? line(h('span', { title: 'Capacity − the "at least" size: the free space can only be less, and lasts no longer.' }, most)) : null,
        note(`${f.freeAtMost === null ? 'Free, used % and "lasts" stay blank' : 'Used % and the bar stay blank'} while the size is only "at least": a lower bound is not the size.`));
    }
    case 'noCapacity': return h('div',
      line(h('b', bytes(f.size)), ` in ${plural(f.repos, 'repository', 'repositories')}${added}${running}`),
      note(`Free space not known: Elasticsearch does not report the disk behind a repository. Set backupCapacity in Edit cluster (for example 2.5 TB) to see used, free and how long it lasts.`));
    case 'object': {
      const where = (d.repos || []).map((r) => (r.location ? `${r.name} (bucket ${r.location})` : r.name)).join(', ');
      return h('div',
        line(h('b', bytes(f.size)), ` in ${where}${added}${running}`),
        note('Object storage has no disk to fill; no bar unless backupCapacity is set (a quota or budget).'));
    }
    default: break;
  }
  // Every figure known.
  const pct = f.usedPct;
  const word = f.level === 'critical' ? 'Critical · ' : f.level === 'high' ? 'High · ' : f.level === 'warning' ? 'Warning · ' : '';
  const levels = [Number.isFinite(lines.warning) ? `Warning ${lines.warning} %` : '', Number.isFinite(lines.high) ? `High ${lines.high} %` : '',
    Number.isFinite(lines.critical) ? `Critical ${lines.critical} %` : ''].filter(Boolean).join(' · ');
  const title = `Used ${pct.toFixed(1)} % of backupCapacity (${bytes(f.capacity)}): ${bytes(f.size)} in ${repoNames.join(', ')}. ${levels}, the node disk's levels.`;
  const ticks = [lines.warning, lines.high, lines.critical].filter(Number.isFinite);
  const lastsWhy = f.free !== null && f.free <= 0 ? 'the repositories are over the capacity'
    : f.added.perDay === null ? (f.added.why || 'the last 7 days\' rate is not known')
    : f.added.perDay <= 0 ? `nothing was added in the last ${RATE_DAYS} days` : `estimate, at the last ${RATE_DAYS} days' rate`;
  return h('div',
    h('div.bk-tiles',
      tileTitled(statTile(infoLabel('Repository size'), bytes(f.size), 'exact: every check passed (ⓘ)'), repoProofText(f.m)),
      statTile('Capacity', bytes(f.capacity), 'Edit cluster › backupCapacity'),
      statTile('Free', f.free <= 0 ? 'none' : bytes(f.free), f.free < 0 ? `over by ${bytes(-f.free)}` : 'capacity − repository size'),
      tileTitled(statTile(`Added, last ${RATE_DAYS} days`, f.added.bytes === null ? 'not known' : bytes(f.added.bytes),
        f.added.perDay !== null ? `about ${bytes(f.added.perDay)} a day` : f.added.why), [f.added.note, f.added.perDay === null ? f.added.why : ''].filter(Boolean).join(' · ')),
      statTile('Free space lasts', f.lasts === null ? 'not known' : f.lasts === 0 ? 'no free space' : `about ${plural(f.lasts, 'day')}`, lastsWhy)),
    h('div.bk-bar',
      h('div.bk-bar-head', h(`span.bk-used.${levelClass(f.level)}`, `${word}Used ${Math.round(pct)} %${running}`), h('span.muted', levels)),
      h('div.disk-bar.bk-disk', { role: 'img', title, 'aria-label': title },
        h(`i.disk-fill.${levelClass(f.level)}`, { style: { width: `${Math.min(100, Math.max(1.5, pct))}%` } }),
        ...ticks.map((t) => h('i.disk-tick', { style: { left: `${Math.min(100, t)}%` }, title: `${t} %` })))));
}

/* ------------------------------ log availability ------------------------------ */

/** Problems reading what the days need, per cluster (ui/log-availability-view.js ensureAvailabilityData). */
const laProblems = new Map();
/** The clusters whose reads for it have ended (answered or not). */
const laSettled = new Set();

/**
 * Log availability, one row below the policies: closed each time the page opens; ▸ shows the
 * tiles and the band of Indices › Log availability for the default pattern — the same figures
 * (core/log-availability.js), drawn by the same pieces. No line under it (owner, 2026-12-02).
 */
function logAvailRow(c) {
  const open = !!ui.logOpen[c.id];
  const toggle = h('button.btn.sm.ghost.bk-la-toggle', { type: 'button', 'aria-expanded': String(open), 'data-act': 'log-avail',
    title: open ? 'Hide log availability' : `Show which days of ${DEFAULT_PATTERN} logs are live and backed up`,
    onclick: () => {
      ui.logOpen[c.id] = !open;
      if (!open) {
        laProblems.set(c.id, new Map());
        laSettled.delete(c.id);
        ensureAvailabilityData(c, (what, text) => { (laProblems.get(c.id) || new Map()).set(what, text); bump(); })
          .finally(() => { laSettled.add(c.id); bump(); });
      }
      draw();
    } }, h('span.bk-la-chev', { 'aria-hidden': 'true' }, open ? '▾' : '▸'), ' Log availability');
  const head = h('header', toggle, h('span.sub.mono', DEFAULT_PATTERN), h('div', { style: { marginLeft: 'auto' } }, logMapButton(c)));
  if (!open) return h('section.card.bk-la', { style: { marginTop: '10px' } }, head);
  const av = logAvailability(availabilityInput(c, DEFAULT_PATTERN));
  const probs = [...(laProblems.get(c.id) || new Map()).values()];
  const errs = probs.length ? h('div.la-problem', { role: 'status' }, probs.join(' · ')) : null;
  const body = !av ? [errs, h('p.muted', laSettled.has(c.id) ? 'The index list could not be read, so there are no days to show.' : 'Reading the index list…')]
    : !av.from ? [errs, h('p.muted', `No ${DEFAULT_PATTERN} index, live or in a snapshot read, carries a date in its name, so there is no day to show.`)]
    : [errs, tilesView(av), bandView(av)];
  return h('section.card.bk-la', { style: { marginTop: '10px' } }, head, h('div.body', ...body));
}

/** One repository opened: the way back, its snapshot list and actions, and its availability strip. */
function openedRepoView(c, d, repos, selected, snaps, listing) {
  return h('div',
    h('div', { style: { display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: '4px 10px', marginBottom: '10px' } },
      h('button.btn.sm', { type: 'button', 'data-act': 'back-to-repos', title: 'Back to the repositories and policies',
        onclick: () => { ui.open[c.id] = null; draw(); } }, '← Repositories'),
      openedRepoLine(c, d, repos, selected)),
    snapshotsView(c, repos, selected, snaps, listing),
    h('div', { style: { marginTop: '10px' } },
      collapsible('Snapshot availability', `last ${ui.days} days in ${selected}`, () =>
        h('div', { style: { display: 'grid', gap: '10px' } },
          h('div', { style: { display: 'flex', gap: '8px', alignItems: 'flex-end', flexWrap: 'wrap' } },
            h('label.field', 'Window', (() => {
              const s = h('select', { onchange: (e) => { ui.days = Number(e.target.value); draw(); } },
                ...[14, 30, 60, 90, 180, 365].map((n) => h('option', { value: String(n) }, `${n} days`)));
              s.value = String(ui.days); return s;
            })())),
          ...availabilityBody(listing)),
        { key: 'snap-coverage', open: false })));
}

/** "fs · /mnt/backup/es · 1.61 TB (all measured)" beside the way back. */
function openedRepoLine(c, d, repos, selected) {
  const r = repos.find((x) => x.name === selected);
  if (!r) return null;
  const e = sizesOf(c);
  const m = repoBytesOf(d, e.inc, failedSet(e), { only: r.name, totals: e.total, shards: e.shards });
  const size = m.total !== null ? `${bytes(m.total)} (all measured)` : m.counted ? repoMeasureText(m, bytes) : '';
  const twin = sameLocation(repos).get(r.name);
  return h('span.muted.bk-repo-line', { style: { fontSize: '12px' } },
    [r.type, r.location, twin ? `same location as ${twin}` : '', size].filter(Boolean).join(' · '));
}

/** The strip and what it says: days in the server's zone, today not judged, unread days not called missing. */
function availabilityBody(listing) {
  if (!listing || !listing.rows) return [h('div.muted', { style: { fontSize: '12px' } }, `Not known: snapshots ${listing ? listing.why : 'not read yet'}`)];
  const tz = serverZoneName() || browserZone();
  const cov = availability(listing.rows, { days: ui.days, tz, cut: listing.cut });
  const strip = cov.days.map((d) => ({ date: d.date, ok: d.state === 'ok' || d.state === 'bad', partial: d.state === 'bad',
    notRead: d.state === 'notread', count: d.state === 'notread' ? null : d.count,
    detail: d.state === 'notread' ? `not read: ${cutText(listing)}` : d.state === 'today' ? `so far ${d.other ? `${d.other} not successful` : 'none'}; the day is not over`
      : d.count ? `${d.ok} success, ${d.other} other` : 'no snapshot' }));
  const judged = cov.days.length - cov.notRead - (cov.today && cov.today.state === 'today' ? 1 : 0);
  const facts = [`Days are by when a snapshot started, in ${tz}`,
    cov.today && cov.today.state === 'today' ? `today (${cov.today.date}) has no success so far and is not counted` : '',
    cov.notRead ? `${plural(cov.notRead, 'day')} not read (${cutText(listing)})` : ''].filter(Boolean).join(' · ');
  return [
    coverageStrip(strip, { perRow: 62 }),
    cov.missing.length
      ? h('div.banner.warn', h('div', h('div.ttl', `${cov.missing.length} of ${plural(judged, 'day')} without a successful snapshot`),
          h('div.mono', { style: { fontSize: '11.5px' } }, cov.missing.slice(0, 12).join(', ') + (cov.missing.length > 12 ? ` … +${cov.missing.length - 12}` : ''))))
      : h('div.sec', { style: { fontSize: '12px' } }, judged ? `${judged === 1 ? 'The 1 day' : `Each of the ${judged} days`} read in the window has at least one successful snapshot.` : 'No full day of the window was read.'),
    h('div.muted', { style: { fontSize: '11.5px' } }, facts)];
}

/* --------------------------------- repositories -------------------------------- */

function repoTable(c, d, repos) {
  const open = (name) => { ui.open[c.id] = name; ui.page[c.id] = 0; draw(); };
  const sz = sizesOf(c);
  const twins = sameLocation(repos);
  const trs = repos.map((r) => {
    const twin = twins.get(r.name) || '';
    const l = repoListing(d, r);
    const o = repoOverview(r, l.rows, d.slm || []);
    const st = o.newest ? String(o.newest.status || '').toUpperCase() : '';
    const cls = st === 'SUCCESS' ? 'green' : st === 'PARTIAL' || st === 'IN_PROGRESS' ? 'yellow' : st === 'FAILED' ? 'red' : 'grey';
    // Not read and not readable are both "not known", with the reason — never "no snapshots".
    const unknown = (text) => h('span.muted', { title: hideAddress(`Snapshots ${l.why}`, c) }, text);
    const notKnown = l.why === 'not read yet' ? l.why : l.why === 'switched off' ? 'Off' : 'not known';
    const span = !l.rows ? unknown(notKnown)
      : o.span.from ? h('span', { title: spanTitle(o.span, cutText(l)) },
          spanText(o.span.from, o.span.to, o.span.days, o.span.missing), o.span.left ? h('span.muted', ` · ${leftOutShort(o.span.left)}`) : null, o.span.unknown || l.cut ? h('span.muted', ' (part read)') : null)
      : o.span.unknown ? h('span.muted', { title: 'This repository was read with _cat, which does not name the indices, or the failed shards of a partial snapshot were not read' }, 'unknown')
      : h('span.muted', { title: o.count ? 'No index that can be restored from these snapshots carries a date in its name' : 'No snapshots' }, '–');
    return h('tr', { style: { cursor: 'pointer' }, 'data-repo': r.name,
        onclick: (e) => { if (!e.target.closest('button, a, .menu, [role="menu"]')) open(r.name); } },
      h('td',
        h('a', { href: '#', style: { fontWeight: 640, color: 'var(--accent)', textDecoration: 'none' },
          title: `Open ${r.name}: its snapshots`, onclick: (e) => { e.preventDefault(); open(r.name); } }, r.name),
        r.error ? h('div.muted', { style: { fontSize: '11px', color: 'var(--critical-ink)' }, title: hideAddress(r.error, c) }, 'unreadable') : null),
      h('td', pill(r.type || '?', 'grey')),
      h('td.mono.trunc.bk-where', { title: (r.location ? `${objectStorage(r) ? 'Bucket' : 'Location'}: ${r.location}` : 'Not in the repository settings')
          + (twin ? `. The same place as ${twin}: the same files, counted once on Backup disk.` : '') },
        r.location || '–', twin ? h('div.muted', { style: { fontSize: '11px' } }, `same location as ${twin}`) : null),
      h('td.num', o.count === null ? unknown(notKnown)
        : l.cut ? h('span', { title: `The ${cutText(l)} snapshots were read` }, l.total === null ? `${num(o.count)}+` : `${num(o.count)} of ${num(l.total)}`) : num(o.count)),
      h('td.num.nowrap', repoSizeCell(d, r, l, sz, unknown, notKnown, twin)),
      h('td.nowrap', { style: { fontSize: '11.5px' } }, o.newest
        ? h('div', { style: { display: 'flex', gap: '6px', alignItems: 'center' } }, pill(st || '?', cls),
            h('span', { title: dt(o.newest.start) }, ago(o.newest.start)))
        : o.count === null ? unknown(notKnown) : h('span.muted', 'no snapshots')),
      h('td.nowrap', { style: { fontSize: '11.5px' } }, span),
      h('td', { style: { fontSize: '11.5px' } }, o.policies.length ? o.policies.join(', ')
        : h('span.muted', { title: policiesRead(c.id) ? 'No SLM policy writes to this repository' : 'SLM policies not read yet' },
            policiesRead(c.id) ? 'none' : 'not read yet')),
      h('td', h('div', { style: { display: 'flex', gap: '4px', justifyContent: 'flex-end' } },
        h('button.btn.sm.primary', { type: 'button', 'data-act': 'open-repo', 'aria-label': `Open ${r.name}`,
          title: "Show this repository's snapshots", onclick: () => open(r.name) }, 'Open'),
        h('button.btn.sm', { title: 'Check that every node can reach this repository',
          onclick: () => verifyRepository(c, r.name) }, 'Verify'),
        rowMenu([
          { label: 'Clean up…', icon: ICON.cleanup,
            title: 'Delete repository data no snapshot references any more',
            onClick: () => cleanupRepository(c, r.name, { onChanged: () => reload(c) }) },
          { sep: true },
          { label: 'Remove repository…', icon: ICON.delete, danger: true,
            title: 'Unregister this repository' + (writesAllowed() ? '' : ' (asks to allow writes first)'),
            onClick: () => deleteRepository(c, r.name, { onChanged: () => reload(c) }) },
        ], { title: `Actions for ${r.name}` }))));
  });
  return table(['Repository', 'Type', 'Where', 'Snapshots',
    { label: infoLabel('Size'), num: true, title: REPO_SIZE_INFO },
    'Newest snapshot', 'Data span', 'SLM policies', ''], trs, {
    emptyText: !noRepository(d) ? empty(unreadableReason(c) ? `Repositories not read: ${unreadableReason(c)}`
      : d.reachable === false && d.updatedAt ? 'Repositories not read: the cluster is not answering' : 'Repositories not read yet')
    : empty('This cluster has no snapshot repository, so nothing can be backed up.', {
      detail: h('span', 'A repository is registered on the cluster itself — ',
        h('code.inline', 'PUT _snapshot/<name>'), ' — and needs a path in ',
        h('code.inline', 'path.repo'), '.'),
      actions: [h('button.btn.sm', { onclick: () => navigateTo('console') }, 'Open REST console')],
    }),
  });
}

/** A header with a small ⓘ: its meaning is in the header's hover (UI rules: i = reason + fix). */
function infoLabel(text) {
  return h('span', text, ' ', h('span.th-i', { 'aria-hidden': 'true' }, 'ⓘ'));
}

/** Tiles carry their why in their hover. */
function tileTitled(tile, title) {
  if (title && tile && tile.setAttribute) tile.setAttribute('title', title);
  return tile;
}

/**
 * One repository's size (core/volume.js repoBytesOf): whole when every figure it needs is
 * measured, "at least" when some are, else why not. A repository at the same place as another
 * says so: the same files, counted once on Backup disk.
 */
function repoSizeCell(d, r, l, sz, unknown, notKnown, twin = '') {
  if (!l.rows) return unknown(notKnown);
  if (sz.loading) return notMeasured('…', 'Reading the measured sizes');
  const m = repoBytesOf(d, sz.inc, failedSet(sz), { only: r.name, totals: sz.total, shards: sz.shards });
  const same = twin ? ` Same location as ${twin}: counted once on Backup disk.` : '';
  const checks = (m.checks || []).map((x) => `\n${x.ok ? '✓' : '✗'} ${x.what}`).join('');
  if (m.total !== null) return h('span', { title: `Exact. ${num(m.counted)} snapshots measured${m.running ? `; ${m.running} running, not counted` : ''}.${same}${checks}` }, bytes(m.total), twin ? h('span.muted', ' (same location)') : null);
  if (m.atLeast !== null) return notMeasured(`≥ ${bytes(m.atLeast)}`, `${repoMeasureText(m, bytes)}.${repoMeasureLeft(m) ? ` ${MEASURE_FIX}` : ''}${checks}`);
  if (m.failed) return notMeasured('not known', `${repoMeasureText(m, bytes)}. ${MEASURE_FIX}`);
  // Measured, but nothing that adds to the size (the base not yet): not "≥ 0 B".
  if (m.counted) return notMeasured('not measured', `${repoMeasureText(m, bytes)}. ${MEASURE_FIX}`);
  return notMeasured('not measured', `Not measured yet. ${MEASURE_FIX}`);
}

/* -------------------------------------- SLM ------------------------------------- */

function slmTable(c, policies, repos) {
  // Edit and Delete are an admin's (core/writes.js roleMayWrite); nobody else sees them.
  const admin = roleMayWrite();
  const changed = () => reload(c);
  const trs = policies.map((p) => {
    const pol = p.policy || {};
    const ls = p.last_success, lf = p.last_failure;
    const failedLast = lf && (!ls || lf.time > ls.time);
    return h('tr',
      h('td', h('div', { style: { fontWeight: 640 } }, p.id),
        h('div.mono.muted', { style: { fontSize: '11px' } }, pol.name || '')),
      h('td.mono', { style: { fontSize: '11.5px' } }, pol.schedule || '–'),
      h('td.mono', { style: { fontSize: '11.5px' } }, pol.repository || '–'),
      h('td.mono.trunc', { style: { fontSize: '11px', maxWidth: '180px' },
        title: JSON.stringify((pol.config && pol.config.indices) || '') }, ((pol.config && pol.config.indices) || ['*']).toString()),
      h('td.mono', { style: { fontSize: '11px' } }, pol.retention
        ? [pol.retention.expire_after ? `expire ${pol.retention.expire_after}` : null,
           pol.retention.min_count !== undefined ? `min ${pol.retention.min_count}` : null,
           pol.retention.max_count !== undefined ? `max ${pol.retention.max_count}` : null].filter(Boolean).join(' · ')
        : 'none'),
      h('td', ls ? h('div', pill('success', 'green'), h('div.muted', { style: { fontSize: '11px' }, title: dt(ls.time) }, ago(ls.time)))
              : h('span.muted', 'never')),
      h('td', failedLast ? h('div', pill('failed', 'red'), h('div.muted.trunc', { style: { fontSize: '11px', maxWidth: '200px' }, title: String(lf.details || '') }, ago(lf.time)))
              : lf ? h('div.muted', { style: { fontSize: '11px' }, title: String(lf.details || '') }, `older: ${ago(lf.time)}`)
              : h('span.muted', 'none')),
      h('td.nowrap', { style: { fontSize: '11.5px' } }, p.next_execution_millis ? dt(p.next_execution_millis) : '–'),
      h('td', h('div', { style: { display: 'flex', gap: '4px', justifyContent: 'flex-end' } },
        h('button.btn.sm', { onclick: () => execute(c, p.id, pol.repository) }, 'Run now'),
        admin ? rowMenu([
          { label: 'Edit…', icon: ICON.edit, title: 'Change the schedule, repository, indices or retention' + (writesAllowed() ? '' : ' (asks to allow writes first)'),
            onClick: async () => { if (await editSlmPolicyDialog(c, p.id, repos.map((r) => r.name))) await changed(); } },
          { sep: true },
          { label: 'Delete…', icon: ICON.delete, danger: true, title: 'Remove this policy — the snapshots it took are kept',
            onClick: async () => { if (await deleteSlmPolicyDialog(c, p.id)) await changed(); } },
        ], { title: `Actions for ${p.id}` }) : null)));
  });
  return table(['Policy', 'Schedule', 'Repository', 'Indices', 'Retention', 'Last success', 'Last failure', 'Next run', ''], trs);
}

async function execute(c, id, repo) {
  if (!(await ensureWrites())) return;
  const ok = await confirmDialog(`Run SLM policy ${id} now?`,
    `On ${c.name}. This starts a real snapshot immediately, outside the policy's schedule.`,
    { yes: 'run it' });
  if (!ok) return;
  try {
    const r = await client(c.id).executeSlmPolicy(id);
    const snap = r && r.snapshot_name;
    trackTask({ title: 'SLM snapshot started', cluster: c,
      detail: [`policy ${id}`, snap ? `${repo || '?'} / ${snap}` : ''],
      poll: snap && repo ? snapshotPoll(c, repo, snap) : null, everyMs: 5000, timeoutMs: 6 * 3600e3 });
    // The core maps a write to `_slm` onto the policies, not the snapshot it started.
    expectChange(c.id, 'snapshots', { coreCovers: false });
  } catch (e) {
    toast(`SLM policy ${id} failed to start`, 'err', 12000, { meta: c.name, detail: [e.message] });
  }
}

/* ----------------------------------- snapshots ---------------------------------- */

function snapTable(c, repo, snaps, { searching = false, sort = DEFAULT_SNAPSHOT_SORT, onSort = null, hidden = null, select = null } = {}) {
  const refresh = { onChanged: () => reload(c) };
  const cols = shownColumns(hidden);
  const sz = sizesOf(c);
  // A snapshot's measured size (core/repo-size.js), or why there is none — never 0.
  const sizeCell = (s, map) => {
    const k = `${repo}/${s.id}`;
    if (String(s.status || '').toUpperCase() === 'IN_PROGRESS') return h('td.num', notMeasured('running', 'Measured once it has finished: a running snapshot is still growing'));
    if (sz.loading) return h('td.num', notMeasured('…', 'Reading the measured sizes'));
    if (map.has(k)) return h('td.num', bytes(map.get(k)));
    if (sz.failed.has(k)) return h('td.num', notMeasured('not known', `It could not be measured: ${sz.failed.get(k)}. ${MEASURE_FIX}`));
    return h('td.num', notMeasured('not measured', `Not measured yet. ${MEASURE_FIX}`));
  };
  const trs = snaps.map((s) => {
    const st = String(s.status || '').toUpperCase();
    const cls = st === 'SUCCESS' ? 'green' : st === 'PARTIAL' || st === 'IN_PROGRESS' ? 'yellow' : st === 'FAILED' ? 'red' : 'grey';
    const running = st === 'IN_PROGRESS';
    // One cell per column, by key, so hiding a column drops its cell and nothing shifts.
    const cell = {
      snapshot: () => h('td.mono', { style: { fontSize: '11.5px' } },
        h('a', { href: '#', style: { color: 'var(--accent)', textDecoration: 'none' },
          onclick: (e) => { e.preventDefault(); snapshotDetailsDialog(c, repo, s.id, refresh).then((changed) => { if (changed) reload(c); }); } }, s.id)),
      status: () => h('td', pill(st || '?', cls)),
      taken: () => h('td.nowrap', { style: { fontSize: '11.5px' } }, dt(s.start)),
      ended: () => h('td.nowrap.muted', { style: { fontSize: '11.5px' } }, s.end ? dt(s.end) : '–'),
      duration: () => h('td.num', typeof s.duration === 'string' ? s.duration : dur(s.duration)),
      // What is in it, not just how many: the button opens a searchable list.
      indices: () => h('td', h('button.btn.sm.ghost', {
        style: { fontVariantNumeric: 'tabular-nums' },
        title: 'Every index this snapshot holds, dated by the data inside — as audit evidence',
        onclick: () => snapshotIndicesDialog(c, repo, s),
      }, `${num(s.indices)} ▸`)),
      // The days of data inside the snapshot — a snapshot taken this morning can hold
      // ninety days of daily indices, and that span is what says how far back it reaches.
      cover: () => {
        const v = snapshotCover(s);
        const title = { span: `${s.coverDays - s.missingDays} of ${s.coverDays} day(s) can be restored${s.missingDays ? '; the others inside the span are not in this snapshot' : ''}`
          + (v.left ? `\n${leftOutText(v.left, s.coverFrom)}` : ''),
          undated: 'No index that can be restored carries a date in its name', none: v.note, unknown: v.note }[v.kind];
        return h('td.nowrap', { style: { fontSize: '11.5px' } },
          h(v.kind === 'span' ? 'span' : 'span.muted', { title: v.kind === 'span' && v.note ? `${title}\n${v.note}` : title }, v.text),
          v.kind === 'span' && v.left ? h('span.muted', ` · ${leftOutShort(v.left)}`) : null,
          v.kind === 'span' && v.note ? h('span.muted', ` · ${v.note}`) : null);
      },
      added: () => sizeCell(s, sz.inc),
      holds: () => sizeCell(s, sz.total),
      shards: () => h('td.num', `${num(s.successful)}/${num(s.total)}`),
      failed: () => h('td.num', s.failed ? h('span.pill.red', h('i.dot'), num(s.failed)) : h('span.muted', '0')),
    };
    const pickable = snapshotSelectable(s);
    return h('tr',
      select ? h('td.sel', h('input', { type: 'checkbox', checked: pickable && select.has(s.id), disabled: !pickable,
        style: { cursor: pickable ? 'pointer' : 'not-allowed' }, 'aria-label': `Select ${s.id}`,
        title: pickable ? `Select ${s.id}` : NOT_SELECTABLE_WHY,
        onchange: (e) => select.toggle(s, e.target.checked) })) : null,
      ...cols.map((col) => cell[col.key]()),
      h('td', h('div', { style: { display: 'flex', gap: '4px', justifyContent: 'flex-end' } },
        h('button.btn.sm', { title: 'Indices, shards and failures in this snapshot',
          onclick: () => snapshotDetailsDialog(c, repo, s.id, refresh).then((changed) => { if (changed) reload(c); }) }, 'Details'),
        rowMenu([
          { label: 'Restore…', icon: ICON.restore, disabled: running,
            title: running ? 'Still running' : 'Restore indices from this snapshot',
            onClick: () => restoreSnapshotDialog(c, repo, s.id, refresh) },
          { label: 'Free live indices…', icon: ICON.free, disabled: running,
            title: 'Delete the live indices this snapshot holds — the snapshot itself is kept',
            onClick: () => deleteIndicesDialog(c, repo, s.id, refresh) },
          { sep: true },
          { label: 'Delete snapshot…', icon: ICON.delete, danger: true, disabled: running,
            title: running ? 'Still running' : 'Delete this snapshot',
            onClick: () => deleteSnapshot(c, repo, s.id, refresh) },
        ], { title: `Actions for ${s.id}` }))));
  });
  // A header whose column has an order sorts on click; `table()` draws the arrow and aria-sort.
  const headers = [...(select ? [{ label: select.head, width: '28px' }] : []),
    ...cols.map((col) => ({ label: col.title ? infoLabel(col.label) : col.label, sort: col.sort, num: col.num, title: col.title || null })), ''];
  return table(headers, trs,
    { sort: onSort ? { id: 'snapshots', key: sort.key, dir: sort.dir, on: (key) => onSort(cycleSort(sort, key, SNAPSHOT_SORTS)) } : null,
      emptyText: (() => {
        const facts = repoEmptyFacts(state.data.get(c.id), repo);
        return listingEmptyText({ ...facts, searching, fetched: facts.fetched && policiesRead(c.id), error: unreadableReason(c),
          repoError: hideAddress(facts.repoError, c) });
      })() });
}
