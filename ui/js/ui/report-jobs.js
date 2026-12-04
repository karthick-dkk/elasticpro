/**
 * Reports › Exports & schedules › Generated reports: the report files the core keeps (`keepFileDays`) as
 * one full-width table, newest first, always shown — and the Generate report form above it, open
 * only while its button is pressed (0.3.45; under Indices › Summary › Monthly until 0.3.53; the
 * table since the owner's 2026-11-17 request: the old half-width list cut the file names off and
 * vanished with the form).
 *
 * One job per client (a client is a cluster). The core queues them, runs a few at once and
 * keeps the files; this panel picks what to ask for and shows what the core says about each
 * job, from the one poller in core/reports.js that the top-bar pill also reads.
 *
 * The button and the panel are kept as the same two elements for the whole session. The
 * Summary view is rebuilt whenever one of its own choices changes, and the job list moves
 * every few seconds while something runs: rebuilding the panel with either would untick
 * what was being ticked and close a select under the pointer. So the Summary only places
 * these elements, and they redraw their own insides.
 */

import { h, mount, reconcile } from '../lib/dom.js';
import { nodeCache } from '../lib/keyed.js';
import { downloadBytes, bytes, dt } from '../lib/fmt.js';
import { clusters, state } from '../core/state.js';
import { toast } from './menu.js';
import { confirmDialog } from './modal.js';
import {
  reports, onReports, refreshReports, startReportsPoll, failText, reportRun, reportStop, reportClear, reportDownload,
  reportConcurrencySet, reportScheduleGet, periodPresets, periodLabel, jobStatusText, jobPct, jobClient,
  countsText, sortJobs, isActive, isFinished, base64ToBytes, isWorkerDown, failLevel, fileRemoved,
} from '../core/reports.js';
import { jobClusterLines, clusterLineText, jobKindLabel } from '../core/report-types.js';

const CONCURRENCY = [3, 4, 5];

/** Who may stop a job or change how many run at once: an admin, and the portable build (no accounts). */
export const isAdmin = () => !state.caller || state.caller.role === 'admin';
const callerName = () => (state.caller && state.caller.name) || null;

/** What is being asked for. Kept across redraws and visits, for the session. */
const form = { picked: null, period: null, format: 'xlsx', mail: false, more: false };
/** The cluster on screen: Indices is an evidence page, so the panel lists only this one until "More clients…". */
let openId = null;
/** The panel's own status line: what the last run said when it was refused. */
let status = null;
/** For an admin: what REPORT_SCHEDULE_GET says about where a job's mail goes. */
let mailInfo = { asked: false, ok: null, why: '' };

let open = false;
let mountEl = null;
let panelEl = null;
let formEl = null;
let jobsEl = null;
let listEl = null;
let headEl = null;
let concEl = null;
let footEl = null;
let clusterSig = '';
let statusEl = null;
/** The Generated reports card's subtitle (reportKeptNote), kept for the session and set from REPORT_JOBS. */
let keptNoteEl = null;

/* --------------------------------- the button --------------------------------- */

/**
 * The toolbar's mount point (`#vol-report-jobs`): "Generate report", which opens and closes
 * the panel. Hidden while the core is known not to run reports.
 */
export function reportJobsMount() {
  if (!mountEl) {
    mountEl = h('span#vol-report-jobs.vs-jobs', { dataset: { mount: 'volume-report-jobs' } },
      h('button#rj-open.btn.sm', {
        type: 'button', 'aria-expanded': 'false', 'aria-controls': 'rj-panel',
        title: 'Make a report file for one or more clients, in the background',
        onclick: () => setReportPanelOpen(!open),
      }, 'Generate report'));
    onReports(syncButton);
  }
  startReportsPoll();
  syncButton();
  return mountEl;
}

function syncButton() {
  if (!mountEl) return;
  mountEl.hidden = reports.supported === false;
  const b = mountEl.firstChild;
  b.setAttribute('aria-expanded', String(open));
  b.setAttribute('aria-pressed', String(open));
}

/** Open (or close) the panel: the button, and the top-bar pill on its way here. */
export function setReportPanelOpen(on) {
  open = !!on;
  if (!open) { form.more = false; form.picked = new Set(openId ? [openId] : []); setStatus(null); if (formEl) renderForm(); }
  if (open) { renderForm(); askMailInfo(); refreshReports(); }
  if (panelEl) panelEl.hidden = !open;
  syncButton();
}

/* --------------------------------- the panel --------------------------------- */

/**
 * The panel, for the Monthly view to place under its toolbar. `c` is the cluster on screen,
 * ticked the first time the panel is drawn.
 */
export function reportPanel(c) {
  if (!panelEl) build();
  const id = c ? c.id : null;
  const moved = id !== openId;
  openId = id;
  if (form.picked === null || (moved && !form.more)) form.picked = new Set(id ? [id] : []);
  const sig = `${clusters().map((x) => x.id).join('\u0001')}|${id}`;
  if (sig !== clusterSig || moved) renderForm();
  panelEl.hidden = !open || reports.supported === false;
  return panelEl;
}

function build() {
  formEl = h('div.rj-form');
  statusEl = h('div#rj-status.rj-status', { role: 'status', hidden: true });
  panelEl = h('section#rj-panel.card.rj-panel', { hidden: true },
    h('header', h('h2', 'Generate report'), h('span.sub', 'one job per client'),
      h('div', { style: { marginLeft: 'auto', display: 'flex', gap: '6px' } },
        h('button.btn.sm', { type: 'button', title: 'Close the form; jobs keep running', onclick: () => setReportPanelOpen(false) }, 'Close'))),
    h('div.body.rj-body', formEl, statusEl));
  buildJobs();
}

/** "kept N days", from the core's `keepFileDays`; null while the core has not said. */
const keptFor = () => (reports.keepFileDays ? `kept ${reports.keepFileDays} days` : null);

/** The Generated reports card's subtitle: how long the core keeps a file, as it says (renderJobs keeps it current). */
export function reportKeptNote() {
  if (!keptNoteEl) {
    keptNoteEl = h('span.rj-kept');
    syncKeptNote();
  }
  return keptNoteEl;
}

function syncKeptNote() {
  if (!keptNoteEl) return;
  const kept = keptFor();
  const text = kept ? `report files built on the server; ${kept}` : 'report files built on the server';
  if (keptNoteEl.textContent !== text) keptNoteEl.textContent = text;
}

/**
 * The report files as a table (`#rj-jobs`), kept for the session like the panel: placed under the
 * form on the Generated reports card and drawn whether the form is open or not.
 */
export function reportJobsTable() {
  if (!panelEl) build();
  startReportsPoll();
  return jobsEl;
}

function buildJobs() {
  if (jobsEl) return;
  concEl = h('select#rj-concurrency', {
    'aria-label': 'Jobs run at once',
    onchange: (e) => setConcurrency(e.target.value),
  }, ...CONCURRENCY.map((n) => h('option', { value: String(n) }, String(n))));
  headEl = h('span.rj-counts.muted');
  listEl = h('tbody');
  footEl = h('div.rj-foot.muted');
  jobsEl = h('div#rj-jobs.rj-jobs',
    h('div.rj-jobs-head',
      headEl,
      h('label.rj-conc', 'Run at once', concEl),
      h('button#rj-stop-all.btn.sm', { type: 'button', onclick: stopAll }, 'Stop all'),
      h('button#rj-clear.btn.sm', { type: 'button', onclick: clearFinished }, 'Clear finished')),
    h('div.tbl-wrap', h('table.tbl.rj-table#rj-table',
      h('thead', h('tr', ...JOB_COLS.map(([label, num]) => h(num ? 'th.num' : 'th', label)))),
      listEl)),
    footEl);
  onReports(renderJobs);
  renderJobs();
}

/* ---------------------------------- the form ---------------------------------- */

const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

function runLabel() {
  return `Run report · ${plural(form.picked ? form.picked.size : 0, 'client')}`;
}

function syncRun() {
  const b = formEl && formEl.querySelector('#rj-run');
  if (b) { b.textContent = runLabel(); b.disabled = !form.picked || !form.picked.size; }
  const n = formEl && formEl.querySelector('#rj-picked');
  if (n) n.textContent = `${form.picked ? form.picked.size : 0} of ${shownClusters().length}`;
}

/**
 * The clusters the panel lists: only the open one, unless "More clients…" was pressed. The
 * Indices page is photographed as one client's evidence, so a panel that is open on it must
 * not list the others by default.
 */
function shownClusters() {
  const all = clusters();
  return form.more ? all : all.filter((x) => x.id === openId);
}

function setStatus(s) {
  status = s;
  if (!statusEl) return;
  statusEl.hidden = !s;
  statusEl.textContent = s ? s.text : '';
  statusEl.className = `rj-status${s && s.cls ? ` ${s.cls}` : ''}`;
}

function renderForm() {
  if (!formEl) return;
  const full = clusters();
  const list = shownClusters();
  clusterSig = `${full.map((x) => x.id).join('\u0001')}|${openId}`;
  if (!form.picked) form.picked = new Set();
  // A cluster no longer offered (config reloaded, visibility changed) is not asked for.
  for (const id of [...form.picked]) if (!list.some((x) => x.id === id)) form.picked.delete(id);
  if (!form.more && openId && list.some((x) => x.id === openId) && !form.picked.size) form.picked.add(openId);
  const presets = periodPresets();
  if (!form.period || !presets.some((p) => p.value === form.period)) form.period = presets[0].value;

  const box = (c) => h('label.rj-client', { title: c.name },
    h('input', {
      type: 'checkbox', checked: form.picked.has(c.id), value: c.id,
      onchange: (e) => { if (e.target.checked) form.picked.add(c.id); else form.picked.delete(c.id); syncRun(); },
    }),
    h('span', c.name));
  const all = (on) => { form.picked = new Set(on ? list.map((x) => x.id) : []); renderForm(); };

  const period = h('select#rj-period', { onchange: (e) => { form.period = e.target.value; } },
    ...presets.map((p) => h('option', { value: p.value }, p.label)));
  period.value = form.period;

  const fmt = (id, label, title) => h('button.btn.sm', {
    type: 'button', 'aria-pressed': String(form.format === id), title,
    onclick: () => { form.format = id; renderForm(); },
  }, label);

  const mailDisabled = mailInfo.ok === false;
  if (mailDisabled) form.mail = false;

  mount(formEl,
    h('div.rj-clients-head',
      h('b', 'Clients'), h('span#rj-picked.muted', `${form.picked.size} of ${list.length}`),
      form.more ? h('button.btn.sm', { type: 'button', onclick: () => all(true) }, 'Select all') : null,
      form.more ? h('button.btn.sm', { type: 'button', onclick: () => all(false) }, 'Clear') : null,
      form.more
        ? h('button#rj-fewer.btn.sm', { type: 'button', onclick: () => { form.more = false; form.picked = new Set(openId ? [openId] : []); renderForm(); } }, 'Fewer clients')
        : (full.length > 1 ? h('button#rj-more.btn.sm', { type: 'button', title: 'List every cluster to pick from', onclick: () => { form.more = true; renderForm(); } }, 'More clients…') : null)),
    list.length ? h('div.rj-clients', ...list.map(box)) : h('div.muted', 'No cluster to report on.'),
    h('div.rj-row',
      h('label.field', 'Period', period),
      h('div.field', h('span', 'Format'),
        h('div.seg', { role: 'group', 'aria-label': 'File format' },
          fmt('xlsx', '.xlsx', 'One workbook: Daily, Monthly and Breakdown sheets'),
          fmt('csvzip', '.csv (zip)', 'A zip of daily.csv, monthly.csv and breakdown.csv')))),
    h('label.rj-check', { title: mailDisabled ? mailInfo.why : 'Sent to the recipients an admin set under Config-Management › Reports › Mail delivery' },
      h('input#rj-mail', { type: 'checkbox', checked: form.mail, disabled: mailDisabled, onchange: (e) => { form.mail = e.target.checked; } }),
      h('span', 'Mail it to the report recipients (Config-Management › Reports)',
        mailDisabled ? h('span.rj-why', ` · ${mailInfo.why}`) : null)),
    h('div.rj-row',
      h('button#rj-run.btn.sm.primary', { type: 'button', disabled: !form.picked.size, onclick: run }, runLabel())),
    h('div.muted.rj-note', 'One job per client. Jobs run in the background, so you can leave this page.'));
}

/**
 * Where "Mail it" sends: the mailed report's recipients, which only an admin sets and only
 * an admin may read. For an admin with nobody to send to, or no mail server, the box is
 * off and says why; anybody else keeps it, and a job that could not mail says so itself.
 */
async function askMailInfo() {
  if (mailInfo.asked || !isAdmin()) return;
  mailInfo.asked = true;
  const res = await reportScheduleGet();
  if (!res || !res.ok) return;
  const to = [...(res.to || []), ...(res.cc || []), ...(res.bcc || [])];
  if (res.mailConfigured === false) mailInfo = { asked: true, ok: false, why: 'set up the mail server in Config-Management › Reports › Mail delivery first' };
  else if (!to.length) mailInfo = { asked: true, ok: false, why: 'no report recipients are set (Config-Management › Reports › Mail delivery)' };
  else mailInfo = { asked: true, ok: true, why: '' };
  renderForm();
}

/** The schedule changed on the Config page: ask again next time the panel opens. */
export function forgetMailInfo() { mailInfo = { asked: false, ok: null, why: '' }; }

async function run() {
  const ids = [...(form.picked || [])];
  if (!ids.length) return;
  const b = formEl.querySelector('#rj-run');
  if (b) b.disabled = true;
  const res = await reportRun({ clusterIds: ids, period: form.period, format: form.format, mail: form.mail });
  syncRun();
  if (!res.ok) { setStatus({ text: failText(res, 'The report did not start'), cls: isWorkerDown(res) ? 'rj-warn' : 'rj-bad' }); return; }
  setStatus(null);
  const n = (res.jobs || []).length;
  // Only clusters this person picked are named: the core's answer is not trusted to stay inside the ask.
  const refused = (res.refused || []).filter((r) => ids.includes(r.clusterId));
  if (n) toast(`${plural(n, 'report job')} queued for ${periodLabel(form.period)}`, 'ok', 4000, { key: 'report-run' });
  if (refused.length) {
    const name = (id) => (clusters().find((x) => x.id === id) || {}).name || id;
    toast(`Not queued: ${refused.map((r) => `${name(r.clusterId)} (${r.reason || 'refused'})`).join(', ')}`, 'warn', 9000);
  }
  refreshReports();
}

/* ----------------------------------- the jobs ----------------------------------- */

/** The table's columns: Cluster(s) · Report kind · Period · Format · Size · Created · Status · the file's action. */
const JOB_COLS = [['Cluster(s)'], ['Report kind'], ['Period'], ['Format'], ['Size', true], ['Created'], ['Status'], ['Download']];
const FORMAT_LABEL = { xlsx: '.xlsx', csvzip: '.csv (zip)', csv: '.csv' };

function renderJobs() {
  syncKeptNote();
  if (!listEl) return;
  const admin = isAdmin();
  const jobs = sortJobs(reports.jobs);
  headEl.textContent = countsText(reports);
  // Only an admin changes it; everybody sees it. Not reset while somebody has it open.
  if (document.activeElement !== concEl) concEl.value = String(reports.concurrency || 3);
  concEl.disabled = !admin;
  concEl.title = admin ? 'How many report jobs run at the same time' : 'Only an admin changes this';
  const stopAllBtn = jobsEl.querySelector('#rj-stop-all');
  stopAllBtn.hidden = !admin;
  stopAllBtn.disabled = !jobs.some(isActive);
  jobsEl.querySelector('#rj-clear').disabled = !jobs.some(isFinished);
  const days = reports.keepFileDays;
  footEl.textContent = `${days ? `Files are kept on the server for ${days} days.` : 'Files are kept on the server for a limited time.'} At most ${reports.concurrency || 3} run together; the rest wait in the queue and start as slots free up. Only an admin can stop a job.`;
  if (!jobs.length) {
    jobsBuilt.clear();
    const none = reports.supported === false
      ? 'This server does not build report files.'
      : [days ? `No report built in the last ${days} days · ` : 'No report built recently · ', h('button.linkish#rj-empty-open', { type: 'button', onclick: () => setReportPanelOpen(true) }, 'Generate report')];
    mount(listEl, h('tr', h('td.rj-empty', { colspan: JOB_COLS.length }, none)));
    return;
  }
  jobsBuilt.begin();
  mount(listEl, ...jobs.flatMap((j) => jobRows(j, jobs, admin)));
  jobsBuilt.end();
}

/**
 * Each job's row (and the line under it for a multi-cluster job, a warning or a mail error), kept
 * for as long as the job is listed (lib/keyed.js). The list is read every 2 s while a job runs and
 * its progress moves each time: only the cells that changed are put back, so the Stop button under
 * the mouse is the same button from one read to the next and its hover does not blink.
 */
const jobsBuilt = nodeCache();

function jobRows(j, all, admin) {
  const key = `job:${j.id}`;
  const row = jobsBuilt.get(key, '', () => h('tr.rj-job', { dataset: { job: String(j.id) } }));
  if (row.dataset.status !== String(j.status)) row.dataset.status = String(j.status);
  // The full file name is the row's title: the Status cell may ellipsize it.
  const title = j.file && j.file.name ? j.file.name : jobClient(j);
  if (row.title !== title) row.title = title;
  reconcile(row, jobsBuilt.sameAll(key, jobCells(j, all, admin)));
  const sub = [clusterProgress(j),
    j.warning ? h('div.rj-sub.rj-warn', String(j.warning)) : null,
    j.mailError ? h('div.rj-sub.rj-warn', `Not mailed: ${j.mailError}`) : null].filter(Boolean);
  if (!sub.length) return [row];
  const subRow = jobsBuilt.get(`${key}:sub`, '', () => h('tr.rj-subrow', { dataset: { job: String(j.id) } }, h('td', { colspan: JOB_COLS.length })));
  reconcile(subRow.firstChild, jobsBuilt.sameAll(`${key}:sub`, sub));
  return [row, subRow];
}

/** The clusters a job covers, by name: its one cluster, or a mailed / multi-cluster job's list. */
function jobClusters(j) {
  const ids = Array.isArray(j.clusterIds) && j.clusterIds.length > 1 ? j.clusterIds : null;
  return ids ? ids.map(clusterName).join(', ') : (j.clusterName || clusterName(j.clusterId) || '—');
}

/** The report kind in words (core/report-types.js jobKindLabel); a mailed one says so. */
function jobKind(j) {
  const label = jobKindLabel(j);
  return j.kind === 'mailed' || j.clusterId === '*' ? `Mailed · ${label}` : label;
}

/** createdAt as ms (the core sends ms; an ISO string is read too); null when not given. */
const createdMs = (v) => {
  if (v === null || v === undefined || v === '') return null;
  const n = typeof v === 'number' ? v : Date.parse(v);
  return Number.isFinite(n) && n > 0 ? n : null;
};

function jobCells(j, all, admin) {
  const pct = jobPct(j);
  const status = jobStatusText(j, all);
  // A file the core has removed: the row still says what was made, but not as something to fetch.
  const removed = fileRemoved(j);
  const cls = j.status === 'failed' ? '.rj-bad' : removed ? '.rj-removed' : j.status === 'done' ? '.rj-ok' : '';
  // Why a job failed, or who stopped it, is read in full; a file name may ellipsize (it is the row's title).
  const wrap = j.status === 'failed' || j.status === 'stopped' ? '.rj-wrap' : '';
  const mine = admin || !j.by || j.by === callerName();
  let act = null;
  if (isActive(j)) {
    act = admin
      ? h('button.btn.sm.rj-stop', { type: 'button', disabled: !!j.stopping, onclick: () => stopOne(j) }, 'Stop')
      : h('span.muted.rj-adm', { title: 'Only an admin can stop a job' }, 'admin only');
  } else if (removed) {
    const days = reports.keepFileDays;
    act = h('span.muted.rj-gone', {
      title: days
        ? `Report files are kept ${days} days on the server. Generate the report again to get a new file.`
        : 'The server no longer has this file. Generate the report again to get a new file.',
    }, days ? `Removed · kept ${days} days` : 'Removed');
  } else if (j.status === 'done' && j.file) {
    act = h('button.btn.sm.rj-dl', {
      type: 'button', disabled: !mine,
      title: mine ? `Save ${j.file.name}` : 'Only who started it, or an admin, can download it',
      onclick: (e) => download(j, e.currentTarget),
    }, 'Download');
  }
  const who = jobClusters(j);
  const created = createdMs(j.createdAt);
  const size = j.file && j.file.bytes !== null && j.file.bytes !== undefined && Number.isFinite(Number(j.file.bytes)) ? bytes(j.file.bytes) : '—';
  return [
    h('td.rj-client-name', { title: who }, who),
    h('td.rj-kind', jobKind(j)),
    h('td.rj-period', { title: periodLabel(j.period) }, periodLabel(j.period)),
    h('td.rj-format', FORMAT_LABEL[j.format] || (j.format ? String(j.format) : '—')),
    h('td.num.rj-size', size),
    h('td.rj-created', created ? dt(created) : '—'),
    h(`td.rj-status${wrap}`,
      h(`span.rj-status-t${cls}`, { title: removed ? `${status} (file removed from the server)` : status }, status),
      j.status === 'running' && pct !== null
        ? h('span.rj-bar', { role: 'progressbar', 'aria-valuemin': '0', 'aria-valuemax': '100', 'aria-valuenow': String(pct) },
          h('i', { style: { width: `${pct}%` } }))
        : null),
    h('td.rj-act', act || h('span.muted', '—'))];
}

const clusterName = (id) => (clusters().find((x) => x.id === id) || {}).name || id;

/**
 * An indices or hosts job covers every picked cluster: one line per cluster under the row,
 * with its state, day, partitions and days done, how many requests the controller allows at
 * once, how often it halved and why, and — for a cluster the job could not read — the reason.
 * A finished job keeps only the clusters that failed; a figure the core did not send is left
 * out of the line rather than shown as 0.
 */
function clusterProgress(j) {
  const lines = jobClusterLines(j, clusterName).filter((l) => isActive(j) || l.failed);
  if (!lines.length) return null;
  return h('div.rj-sub.rj-clusters', { dataset: { clusters: String(lines.length) } },
    ...lines.map((l) => h(`div.rj-cl${l.failed ? '.rj-warn' : ''}`, { dataset: { cluster: l.id, state: l.state }, title: clusterLineText(l) },
      h('b', l.name), ' ', h('span', clusterLineText(l)))));
}

async function stopOne(j) {
  const res = await reportStop({ id: j.id });
  if (!res.ok) toast(`Not stopped: ${res.message || res.kind || 'refused'}`, failLevel(res), 6000);
  refreshReports();
}

async function stopAll() {
  const n = (reports.jobs || []).filter(isActive).length;
  if (!n) return;
  const yes = await confirmDialog('Stop every report job?',
    `${plural(n, 'job')} running or waiting will end as stopped. Files already made are kept.`, { yes: 'stop all', danger: true });
  if (!yes) return;
  const res = await reportStop({ all: true });
  if (!res.ok) toast(`Not stopped: ${res.message || res.kind || 'refused'}`, failLevel(res), 6000);
  refreshReports();
}

async function clearFinished() {
  const res = await reportClear();
  if (!res.ok) toast(`Not cleared: ${res.message || res.kind || 'refused'}`, failLevel(res), 6000);
  refreshReports();
}

async function setConcurrency(n) {
  const res = await reportConcurrencySet(n);
  if (!res.ok) toast(`Not changed: ${res.message || res.kind || 'refused'}`, failLevel(res), 6000);
  refreshReports();
}

/** REPORT_DOWNLOAD hands the file over as base64; saved as it came. */
export async function saveReportFile(id) {
  const res = await reportDownload(id);
  if (!res.ok) return res;
  downloadBytes(res.name || `report-${id}`, base64ToBytes(res.base64), res.mime || 'application/octet-stream');
  return res;
}

async function download(j, btn) {
  if (btn) btn.disabled = true;
  const res = await saveReportFile(j.id);
  if (btn) btn.disabled = false;
  if (!res.ok) {
    toast(`Could not download: ${res.message || res.kind || 'refused'}`, 'err', 6000);
    // Removed since the list was read: read it again, so the row says Removed instead.
    if (res.kind === 'not_found') refreshReports();
  }
}
