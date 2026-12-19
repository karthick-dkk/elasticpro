#!/usr/bin/env node
/**
 * Does the Summary page (pages/shards.js; "Nodes & shards" until 0.3.114) keep its two regions?
 * In Chromium and WebKit: the nodes' status on top in at most 45 % of the board's height, the
 * shards below in the rest, each scrolling inside itself and the page not scrolling at all; the
 * line between them where it is on the first paint and still there once every reading has landed;
 * and on a phone, the page scrolling as any other with nothing needing a sideways scrollbar.
 *
 *   for i in 0 1 2 3 4; do MOCK_CLUSTER_NAME=mock$i node tools/mock-es.mjs $((9299+i)) & done
 *   ELASTICPRO_DATA_DIR=$(mktemp -d) cargo run -p elasticpro-core --features bridge \
 *     --bin elasticpro-bridge -- ui 8765 &
 *   node tools/split-check.mjs --base http://127.0.0.1:8765 --config $PWD/tools/fit-fixture.json
 *   node tools/split-check.mjs --shots /tmp/shots        # and a screenshot of each size
 *
 * Why it exists: jsdom has no layout, so render-check and behaviour-check can say the two regions
 * are drawn but not how tall they are. The split is CSS only (app.css .ns-board, 45fr / 55fr):
 * nothing measures by script, so nothing can flicker — and this is what says so.
 *
 * Sizes: 1920x1080 and 1366x768 (the owner's two), 1440x900 and 1280x800 (the smallest window
 * that keeps the split; narrower, the regions stack), and a 390x844 phone.
 *
 * Needs playwright with chromium and webkit (tools/lib/playwright.mjs). Exits 0 with a notice
 * when it is absent, like the other browser checks.
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { loadPlaywright } from './lib/playwright.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const arg = (name, fallback) => {
  const i = process.argv.indexOf(name);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
};
const BASE = arg('--base', 'http://127.0.0.1:8765').replace(/\/$/, '');
const CONFIG = arg('--config', '');
const BROWSERS = arg('--browsers', 'chromium,webkit').split(',');
const SHOTS = arg('--shots', '');
/** How long the page may take to draw its board (a loaded machine is slow to load 200 modules). */
const WAIT = Number(arg('--wait', '120000'));
/** The top region's share of the board, at most (app.css .ns-board grid-template-rows). */
const TOP_SHARE = 0.45;
const SIZES = [[1920, 1080], [1366, 768], [1440, 900], [1280, 800], [390, 844]];

const pw = await loadPlaywright(ROOT, 'split-check');
if (!pw) process.exit(0);
try {
  const r = await fetch(`${BASE}/bridge`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"type":"PING"}' });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
} catch (e) {
  console.error(`split-check: no bridge at ${BASE} (${e.message})`);
  process.exit(1);
}
if (SHOTS) fs.mkdirSync(SHOTS, { recursive: true });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const results = [];

/** The board's geometry, in the page (passed by value into evaluate). */
const measure = () => {
  const r = (el) => (el ? el.getBoundingClientRect() : null);
  const board = document.querySelector('#view .ns-board');
  const top = document.querySelector('#view .ns-board > .ns-top');
  const sbox = document.querySelector('#view .ns-board > .ns-sbox');
  const bar = document.querySelector('.head-fix');
  const foot = document.querySelector('.app-foot');
  const wrap = sbox && sbox.querySelector('.ns-shards > .tbl-wrap');
  const se = document.scrollingElement || document.documentElement;
  const b = r(board), t = r(top), s = r(sbox);
  const gap = board ? parseFloat(getComputedStyle(board).rowGap) || 0 : 0;
  return {
    drawn: !!(board && top && sbox),
    vw: innerWidth, vh: innerHeight,
    barBottom: bar ? r(bar).bottom : 0, footTop: foot ? r(foot).top : innerHeight,
    board: b && { top: b.top, bottom: b.bottom, h: b.height }, gap,
    top: t && { top: t.top, bottom: t.bottom, h: t.height, scrolls: top.scrollHeight > top.clientHeight + 1, overflowY: getComputedStyle(top).overflowY },
    sbox: s && { top: s.top, bottom: s.bottom, h: s.height },
    wrap: wrap && { h: wrap.clientHeight, scrolls: wrap.scrollHeight > wrap.clientHeight + 1, overflowY: getComputedStyle(wrap).overflowY },
    search: !!(sbox && sbox.querySelector('input[id^="shards-filter-"]')),
    searchVisible: (() => { const i = sbox && sbox.querySelector('input[id^="shards-filter-"]'); if (!i) return false; const q = i.getBoundingClientRect(); return q.top >= s.top && q.bottom <= s.bottom; })(),
    pageScrollsY: se.scrollHeight > se.clientHeight + 1,
    pageScrollsX: se.scrollWidth > se.clientWidth + 1,
  };
};

async function run(browserName, [vw, vh]) {
  const col = `${browserName === 'webkit' ? 'wk' : 'cr'} ${vw}x${vh}`;
  const check = (name, ok, detail = '') => results.push({ col, name, status: ok ? 'PASS' : 'FAIL', detail: ok ? '' : detail });
  const browser = await pw[browserName].launch();
  const ctx = await browser.newContext({ viewport: { width: vw, height: vh }, deviceScaleFactor: vw < 600 ? 2 : 1 });
  if (CONFIG) await ctx.addInitScript((p) => { try { localStorage.setItem('elasticpro.configPath', p); } catch { /* none */ } }, path.resolve(CONFIG));
  const p = await ctx.newPage();
  const errors = [];
  p.on('pageerror', (e) => errors.push(e.message));
  try {
    // Straight to the page, as a bookmark would: the first paint is what is measured first.
    await p.goto(`${BASE}/#/shards`, { waitUntil: 'commit', timeout: WAIT });
    await p.waitForSelector('#view .ns-board', { timeout: WAIT }).catch(() => {});
    const first = await p.evaluate(measure);
    check('the board is drawn in two regions', first.drawn, 'no .ns-board > .ns-top + .ns-sbox');
    if (!first.drawn) return;
    // Every reading of the page lands: the health, the nodes, the shards, the rates' first pair.
    for (let i = 0; i < WAIT / 500; i++) {
      const done = await p.evaluate(() => document.querySelectorAll('#view .ns-sbox .ns-shards table.tbl tbody tr').length > 1
        && !!document.querySelector('#view .ns-panel-body table.tbl tbody tr[data-node]'));
      if (done) break;
      await sleep(500);
    }
    await sleep(2500);
    const m = await p.evaluate(measure);
    const fmt = (x) => Math.round(x);
    if (vw >= 1280) {
      const share = m.top.h / (m.board.h - m.gap);
      check(`the top region is at most ${TOP_SHARE * 100} % of the board`, share <= TOP_SHARE + 0.005, `top ${fmt(m.top.h)} px of ${fmt(m.board.h - m.gap)} (${(share * 100).toFixed(1)} %)`);
      check('the shards fill the rest of the board', Math.abs(m.sbox.bottom - m.board.bottom) <= 1 && Math.abs(m.sbox.top - (m.top.bottom + m.gap)) <= 1,
        `shards ${fmt(m.sbox.top)}–${fmt(m.sbox.bottom)}, board ends ${fmt(m.board.bottom)}, top ends ${fmt(m.top.bottom)}`);
      check('the page does not scroll', !m.pageScrollsY && !m.pageScrollsX, `page scrolls: y ${m.pageScrollsY}, x ${m.pageScrollsX}`);
      check('the board sits between the top bar and the footer', m.board.top >= m.barBottom - 1 && m.board.bottom <= m.footTop + 1,
        `board ${fmt(m.board.top)}–${fmt(m.board.bottom)}, bar ends ${fmt(m.barBottom)}, footer starts ${fmt(m.footTop)}`);
      check('the top region scrolls inside itself', m.top.overflowY === 'auto', `overflow-y ${m.top.overflowY}`);
      check('the shard table scrolls inside its region, under its search', !!m.wrap && m.wrap.overflowY === 'auto' && m.wrap.h > 40 && m.searchVisible,
        `table box ${m.wrap ? `${m.wrap.h} px, overflow-y ${m.wrap.overflowY}` : 'missing'}, search in view ${m.searchVisible}`);
      check('the line between the regions does not move when the readings land', Math.abs(first.sbox.top - m.sbox.top) <= 1 && Math.abs(first.top.h - m.top.h) <= 1,
        `first paint ${fmt(first.sbox.top)} px, after the readings ${fmt(m.sbox.top)} px`);
      results.push({ col, name: 'measured', status: 'INFO', detail: `viewport ${vw}x${vh}; below the top bar ${fmt(vh - m.barBottom)} px; board ${fmt(m.board.h)} px: top ${fmt(m.top.h)} px (${((m.top.h / (vh - m.barBottom)) * 100).toFixed(1)} % of the height below the bar), shards ${fmt(m.sbox.h)} px; top scrolls inside: ${m.top.scrolls}` });
    } else {
      check('nothing needs a sideways scrollbar', !m.pageScrollsX, 'the page scrolls sideways');
      check('the shards and their search are on the page', m.search, 'no search box in the shards region');
    }
    check('no page errors', !errors.length, errors.join(' | '));
    if (SHOTS) {
      const file = path.join(SHOTS, `summary-${browserName}-${vw}x${vh}.png`);
      try { await p.screenshot({ path: file, fullPage: vw < 600, timeout: WAIT }); }
      catch (e) { results.push({ col, name: 'screenshot', status: 'INFO', detail: `not taken: ${e.message.split('\n')[0]}` }); }
    }
  } catch (e) {
    check('the page could be measured', false, e.message.split('\n')[0]);
  } finally { await browser.close(); }
}

const only = arg('--sizes', '');
for (const b of BROWSERS) {
  for (const sz of SIZES.filter(([w, h]) => !only || only.split(',').includes(`${w}x${h}`))) {
    const from = results.length;
    await run(b, sz);
    for (const r of results.slice(from)) console.log(`${r.status.padEnd(4)}  ${r.col.padEnd(13)}  ${r.name}${r.detail ? `  — ${r.detail}` : ''}`);
  }
}
const failed = results.filter((r) => r.status === 'FAIL');
console.log(`\nsplit-check: ${results.filter((r) => r.status === 'PASS').length} passed, ${failed.length} failed`);
process.exit(failed.length ? 1 : 0);
