/**
 * The log availability button and its dialog (core/log-availability.js): which days of logs a
 * cluster holds live and backed up, live only, only in successful snapshots, and which are
 * missing. On the Clusters page's expanded row, the Overview and Reports › Capacity & retention.
 *
 * Since 0.3.103 (design "Log availability redesign", owner 2026-11-29) the dialog opens on the
 * Periods view — tiles, the timeline band, the periods — with a Day map tab, for the same
 * pattern the Indices › Log availability tab opens on (logstash-*), and a link to that tab. The
 * figures are that tab's: the same logAvailability() result, drawn by the same pieces
 * (ui/log-availability-view.js).
 *
 * The button is icon-only (UI rules 2026-11-14) and amber when the newest live index of the
 * pattern is older than STALE_GAP_DAYS — the trailing gap the retention count cannot show. It
 * reads only what the app holds; opening the dialog asks for the index list and the snapshot
 * listing with index names when they are missing (reads, never writes).
 */

import { h, mount } from '../lib/dom.js';
import { objId } from '../lib/keyed.js';
import { state, bus } from '../core/state.js';
import { setFocus } from '../core/focus.js';
import { navigateTo } from '../core/intent.js';
import { logAvailability, trailingGap, trailingGapText, rowsOfPattern, DEFAULT_PATTERN, DEFAULT_RANGE } from '../core/log-availability.js';
import { plural } from '../lib/fmt.js';
import { modal } from './modal.js';
import {
  ensureAvailabilityData, dataSig, availabilityInput, tilesView, bandView, periodsTable, dayMapView, openDayPanel,
} from './log-availability-view.js';

const ICON = '▦';
const BASE_TITLE = 'Log availability: which days have live indices or backups';

/** The small button. `opts.cls` adds classes for where it sits. */
export function logMapButton(c, opts = {}) {
  const g = trailingGap(rowsOfPattern(state.indices.get(c.id), DEFAULT_PATTERN));
  const flag = g && g.stale ? trailingGapText(g) : '';
  return h(`button.btn.sm.icon.lm-btn${flag ? '.lm-stale' : ''}${opts.cls ? `.${opts.cls}` : ''}`, {
    type: 'button', 'aria-label': `Log availability map for ${c.name}`,
    title: flag ? `${BASE_TITLE}\n${flag}` : BASE_TITLE,
    dataset: { logmap: c.id },
    onclick: (e) => { e.stopPropagation(); openLogMap(c); },
  }, ICON);
}

/** Indices › Log availability for this cluster. */
function openTab(c) {
  setFocus('indices', { availability: true });
  navigateTo('indices', null, { cluster: c.id });
}

export function openLogMap(c) {
  const body = h('div.lm.la-dlg');
  // Problems by what failed; one is dropped once that data is held after all (a push after a timeout).
  const problems = new Map();
  let settled = false, sig = null, tab = 'periods', range = DEFAULT_RANGE, day = null;
  let close = () => {};
  const draw = (force = false) => {
    const indices = state.indices.get(c.id) || null;
    // A failed read stays said until a newer list arrives; an older one still held does not clear it.
    const failed = problems.get('indices');
    if (failed && indices && objId(indices) !== failed.held) problems.delete('indices');
    // A push that changed nothing the days read leaves the dialog (and the day under the mouse) alone.
    const next = [dataSig(c), [...problems.values()].map((p) => p.text).join('|'), settled, tab, range, day].join(':');
    if (next === sig && !force) return;
    sig = next;
    const av = logAvailability(availabilityInput(c, DEFAULT_PATTERN));
    if (day && av && av.from) {
      openDayPanel(c, av, day, { inline: { host: body, onBack: () => { day = null; draw(true); }, onLeave: () => close() } });
      return;
    }
    mount(body, ...view(av, [...problems.values()].map((p) => p.text), settled));
  };
  const seg = () => h('div.seg.la-dlg-tabs', { role: 'group', 'aria-label': 'Log availability view' },
    ...[['periods', 'Periods'], ['map', 'Day map']].map(([id, label]) => h('button.btn.sm', {
      type: 'button', 'aria-pressed': tab === id ? 'true' : 'false', dataset: { tab: id },
      onclick: () => { if (tab !== id) { tab = id; draw(true); } },
    }, label)));
  const openDay = (d) => { day = d; draw(true); };
  function view(av, probs, done) {
    const errs = probs.length ? h('div.la-problem', { role: 'status' }, probs.join(' · ')) : null;
    if (!av) return [errs, h('p.muted', done ? 'The index list could not be read, so there are no days to show.' : 'Reading the index list…')];
    if (!av.from) {
      return [errs, h('p.muted', `No ${DEFAULT_PATTERN} index, live or in a snapshot read, carries a date in its name, so there is no day to show.`),
        av.undated ? h('p.muted', `${plural(av.undated, 'live index', 'live indices')} with no date in the name.`) : null];
    }
    const head = h('div.la-dlg-head', h('span.muted', `${av.pattern} · ${av.from} → ${av.lastDay} · days in UTC`), h('span.la-grow'), seg());
    if (tab === 'map') return [head, errs, dayMapView(av, { range, onRange: (n) => { range = n; draw(true); }, onDay: openDay })];
    return [head, errs, tilesView(av), bandView(av), periodsTable(av, { cols: 'short', onDay: openDay })];
  }
  const offs = [bus.on('indices', (id) => { if (id === c.id) draw(); }), bus.on('data', (id) => { if (id === c.id) draw(); })];
  draw();
  ensureAvailabilityData(c, (what, text) => { problems.set(what, { text, held: objId(state.indices.get(c.id) || null) }); draw(); }).then(() => { settled = true; draw(); });
  modal(`Log availability · ${c.name}`, 'One state per day (UTC), from the date in the index name. Backup = successful snapshots only.',
    [body], (ctx) => { close = () => ctx.done(null); return [
      h('button.btn.sm.ghost#lm-open-tab', { type: 'button', onclick: () => { ctx.done(null); openTab(c); } }, 'Open in Indices › Log availability →'),
      h('span.la-grow'),
      h('button.btn', { type: 'button', onclick: () => ctx.done(null) }, 'Close')]; },
    { width: '860px', cls: 'lm-modal' })
    .then(() => offs.forEach((off) => { try { off(); } catch (_) { /* gone */ } }));
}
