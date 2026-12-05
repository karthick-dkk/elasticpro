/**
 * Page — Reports (0.3.53, was Volume report): what each cluster takes in, what it keeps, and
 * whether its storage holds it. docs/REPORTS.md is the contract.
 *
 * Sections, each its own module under ui/js/reports/: Overview, Daily & monthly, Volume by host, Capacity &
 * retention, Measure size, Planning, Exports & schedules. The route is `#/reports/<section>`
 * (reports/route.js); `#/volume…` still opens it. Overview, Capacity, Measure and Exports are
 * fleet-wide — one line per cluster shown; Daily & monthly is one cluster.
 */

import { h, mount } from '../lib/dom.js';
import { nodeCache } from '../lib/keyed.js';
import { activeClusters, state } from '../core/state.js';
import { intent } from '../core/intent.js';
import { takeFocus, revealFocus } from '../core/focus.js';
import { empty } from './common.js';
import { REPORT_SECTIONS, sectionOfHash, sectionHash } from '../reports/route.js';
import { ensureRecords, resetRecords, stopFollowing, onRecords } from '../reports/record.js';
import { loadReportLayouts, resetReportLayouts, onLayouts } from '../reports/layouts.js';
import { overviewSection } from '../reports/overview.js';
import { capacitySection, capacityReset } from '../reports/capacity.js';
import { measureSection } from '../reports/measure.js';
import { exportsSection, exportsReset } from '../reports/exports.js';
import { hostsSection, hostsReset } from '../reports/hosts.js';
import { planningSection } from '../reports/planning.js';
import { volumeSummary, resetVolumeSummary, setSummaryMode } from '../reports/daily.js';
import { volumeAnalysisCard, setVolumeAnalysisField } from '../ui/index-metrics.js';

let host = null;
let visiting = false;
const ui = { section: 'overview' };
/** The Planning section keeps its own state and draws itself: built once per visit. */
let planningNode = null;
/** A field-volume alert asked for this field (core/focus.js): its analysis sits above Daily. */
let focusField = null;
let focusRevealed = false;

const SUBTITLE = 'What each cluster takes in, what it keeps, and whether its storage holds it.';
const FLEET = new Set(['overview', 'capacity', 'measure', 'exports']);

const alive = () => !!(host && host.isConnected);
onRecords(() => { if (alive()) draw(); });
onLayouts(() => { if (alive()) draw(); });

export function render(el) {
  host = el;
  el.classList.add('dense', 'rp-page');
  if (!visiting) {
    // Each visit reads the record and the shared layouts as they are now.
    visiting = true;
    resetRecords();
    resetReportLayouts();
    loadReportLayouts();
    resetVolumeSummary();
    capacityReset();
    exportsReset();
    hostsReset();
    planningNode = null;
    focusField = null;
  }
  ui.section = sectionOfHash(location.hash);
  // A link that named a section (navigateTo('reports', {section})) wins over the hash.
  const asked = intent.reports;
  intent.reports = null;
  if (asked && asked.section && REPORT_SECTIONS.some((s) => s.id === asked.section)) {
    ui.section = asked.section;
    if (asked.mode) setSummaryMode(asked.mode);
  }
  // From a field-volume alert: that field's volume, on Daily & monthly.
  const f = takeFocus('reports');
  if (f && f.field) { focusField = f.field; focusRevealed = false; setVolumeAnalysisField(f.field); ui.section = 'daily'; }
  // From the top-bar Reports pill: the report jobs (Generated reports lists them, the form stays shut). From a playbook: the section it names.
  if (f && f.reports) ui.section = 'exports';
  if (f && f.section && REPORT_SECTIONS.some((s) => s.id === f.section)) ui.section = f.section;
  // The cluster chosen stays chosen (the owner, 2026-11-17): Overview no longer puts "All clusters" back.
  syncHash();
  lastHash = location.hash;
  // A link or an alert that opened a one-cluster section while the address still named another:
  // the shell chose before the address moved, so it is asked to choose again (once: then it holds one).
  if (SINGLE.has(ui.section) && state.selected === 'all') {
    setTimeout(() => window.dispatchEvent(new CustomEvent('ep:navigate', { detail: { page: 'reports' } })), 0);
  }
  draw();
}

export function onData() { if (alive()) draw(); }
export function onLeave() { visiting = false; stopFollowing(); }

/** The shell saw the hash change to another section of this page. */
export function onRoute() {
  const s = sectionOfHash(location.hash);
  const moved = s !== ui.section;
  ui.section = s;
  syncHash();                   // #/volume/… reads as #/reports/… from here on
  lastHash = location.hash;
  if (moved) draw();
}
let lastHash = '';

function syncHash() {
  const want = sectionHash(ui.section);
  // A section that moved to its own page has no address here (#/reports/log-delay opens that page).
  if (REPORT_SECTIONS.some((s) => s.id === ui.section && s.moved)) return;
  if (location.hash !== want) {
    try { history.replaceState(null, '', want); } catch (_) { location.hash = want; }
  }
}

function goSection(id, cluster) {
  if (!REPORT_SECTIONS.some((s) => s.id === id)) return;
  const wasSingle = SINGLE.has(ui.section);
  ui.section = id;
  syncHash();
  // Into or out of a one-cluster section: the shell draws the page again, as it does for a page,
  // so the chooser offers (or stops offering) "All clusters" and names the cluster shown.
  if (wasSingle !== SINGLE.has(id) || cluster) {
    window.dispatchEvent(new CustomEvent('ep:navigate', { detail: { page: 'reports', cluster: cluster || null } }));
    return;
  }
  draw();
}

/** Overview's "Daily ›" on a cluster's row: Daily & monthly on that cluster, chosen in the top bar. */
function openDaily(id) {
  setSummaryMode('daily');
  goSection('daily', id);
}

/** A section that moved to a page of its own (Log delay → the Log Delay page): one line and the link. */
function movedSection() {
  return h('div.rp-section', h('div.banner', h('div',
    h('div.ttl', 'Log delay has moved to its own page'),
    h('div', 'The fleet, cluster and device boards, the recommended fixes and Send now are on ',
      h('a#rp-ld-moved', { href: '#/log-delay' }, 'Log Delay ›'), ', with Live Watch and Live logs beside them.'))));
}

/** The subtitle alone: the page's name is in the menu, once (the owner, 2026-11-14). */
function header() {
  return h('div.rp-head',
    h('div', h('p.sub', SUBTITLE)));
}

function sectionNav() {
  return h('nav.rp-nav', { 'aria-label': 'Report sections' },
    ...REPORT_SECTIONS.map((s) => (s.moved
      // Log delay lives on its own page now: the entry is a plain link there.
      ? h('a.rp-moved', { href: s.moved, dataset: { section: s.id }, title: `${s.label} moved to the Log Delay page` }, `${s.label} \u203A`)
      : h('a', {
        href: sectionHash(s.id), dataset: { section: s.id },
        'aria-current': ui.section === s.id ? 'page' : null,
        onclick: (e) => { e.preventDefault(); goSection(s.id); },
      }, s.label))));
}

/**
 * Daily & monthly and Volume by host show one cluster: the one in the top bar's chooser, and only
 * that one (the owner, 2026-11-23: "only master cluster selection"). The shell reads
 * `singleCluster` (app.js resolveSelection) as it does for Clusters › Overview: on these sections
 * the chooser offers no "All clusters" and picks the cluster last chosen, else the first, so the
 * chooser always names the cluster the section shows. There is no second picker on the page.
 */
const SINGLE = new Set(['daily', 'hosts']);
/** Daily & monthly's frame on screen (body below). */
let dailyFrame = null;
export const singleCluster = () => SINGLE.has(sectionOfHash(location.hash));
function dailyCluster(list) {
  return list.find((c) => c.id === state.selected) || list[0];
}

function body(list) {
  const ctx = { clusters: list, redraw: draw, openDaily, goSection };
  switch (ui.section) {
    case 'daily': {
      // The frame is kept, and the section in it stays in place: a new frame per draw moved the
      // section into it on every push from the core, which a browser takes as removed and
      // added again — hover, a table's scroll and an open menu went with it (0.3.104).
      const c = dailyCluster(list);
      if (!dailyFrame) dailyFrame = h('div.rp-section');
      return mount(dailyFrame,
        focusField ? h('div', { dataset: { focus: 'field-volume' }, style: { marginBottom: '10px' } }, volumeAnalysisCard(c, draw)) : null,
        volumeSummary(c, { redraw: draw }));
    }
    case 'hosts': {
      const c = dailyCluster(list);
      return hostsSection({ cluster: c });
    }
    case 'capacity': return capacitySection(ctx);
    case 'measure': return measureSection(ctx);
    case 'planning': return planningNode || (planningNode = planningSection({ clusters: list }));
    case 'exports': return exportsSection(ctx);
    case 'log-delay': return movedSection();
    default: return overviewSection(ctx);
  }
}

/**
 * What the last draw put on screen. The page redraws on every push from the core — about once a
 * second on a busy fleet — and most of the time nothing it shows has changed: the heading, the
 * section links and an unchanged section are then left exactly as they are (lib/keyed.js).
 */
const built = nodeCache();

function draw() {
  if (!alive()) return;
  built.begin();
  try { drawPage(); } finally { built.end(); }
}

function drawPage() {
  const list = activeClusters();
  if (!list.length) { mount(host, ...built.sameAll('rp', [header(), sectionNav(), empty('No cluster selected')])); return; }
  // The fleet sections read every shown cluster's daily record; asked after this draw, and
  // the answers redraw (reports/record.js, at most four at once).
  if (FLEET.has(ui.section)) {
    const ids = list.map((c) => c.id);
    setTimeout(() => ensureRecords(ids), 0);
  }
  // The sections keep their own pieces (Exports, Volume by host, Planning, Capacity): a section's
  // export buttons hold the rows they were drawn with, so a section is not kept from outside.
  mount(host, ...built.sameAll('rp', [header(), sectionNav()]), body(list));
  if (focusField && !focusRevealed && revealFocus(host, '[data-focus="field-volume"]')) focusRevealed = true;
}
