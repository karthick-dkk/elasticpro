#!/usr/bin/env node
/**
 * Does the page menu ever move? In Chromium and WebKit: the menu (#nav) and the page beside it
 * (.main, its left edge: its height is the page's) are measured every frame and every 20 ms, and
 * at DOMContentLoaded, at load, 1 s after load and 1 s after the menu is drawn, on three pages
 * loaded fresh, across a move between pages from the menu itself, and through an idle wait.
 * app.js builds the shell (menu and page together) after its modules load, so at
 * DOMContentLoaded and load there is usually no menu yet: those moments are recorded as "not built
 * yet", html[data-menu] must already be "left" in them, and from the first frame the menu exists
 * every measurement must be that first one: no fold, no peek, no late switch between the side and
 * the top, no shift, and it never goes away again.
 *
 *   node tools/mock-es.mjs 9299 &
 *   ELASTICPRO_DATA_DIR=$(mktemp -d) cargo run -p elasticpro-core --features bridge \
 *     --bin elasticpro-bridge -- ui 8765 &
 *   node tools/menu-check.mjs --base http://127.0.0.1:8765 --config $PWD/tools/render-fixture.json
 *   node tools/menu-check.mjs --browsers webkit --sizes 1366x768,390x844
 *
 * Why it exists (0.3.114): the owner saw the side menu close and open by itself. It folded to a
 * 56 px icon rail after 3 idle minutes and opened over the page when the pointer passed, its
 * fold was read from localStorage, and where the menu sat (side or top) was applied up to three
 * times as the app started: the module default, then the browser's IndexedDB copy, then the
 * account's choice once it answered. The menu is static now, placed once by js/theme-boot.js
 * before the first paint. So that the old causes are present if they ever come back, every run
 * here first leaves the old state behind: the rail folded in localStorage, the menu "top" in
 * IndexedDB and on the account, and the old idle fold shortened to 300 ms.
 *
 * Also asserted: every menu item shows its name (a non-zero box), and html[data-menu] is "left"
 * from the first frame (the Zabbix frame's top menu is ?embed=1 only, not measured here).
 * At a phone's width (900 px and below) the same menu is a strip across the top: measured the same.
 *
 * Needs playwright with chromium and webkit (see tools/lib/playwright.mjs). Exits 0 with a
 * notice when it is absent, like the jsdom checks.
 */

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
const SIZES = arg('--sizes', '1366x768,390x844').split(',').map((s) => s.split('x').map(Number));
const PAGES = arg('--pages', 'overview,indices,alerts').split(',');
const IDLE_MS = Number(arg('--idle-ms', '2500'));
const TIMEOUT = Number(arg('--timeout-ms', '120000'));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Runs in the page before any of its own scripts: measures the menu every frame. */
function sampler() {
  const M = { samples: [], stop: false };
  window.__menuCheck = M;
  // The old idle fold's test hook (0.3.72–0.3.113): a build that still folds does it at once.
  window.__EP_RAIL_IDLE_MS = 300;
  const box = (el) => { if (!el) return null; const r = el.getBoundingClientRect(); return [r.left, r.top, r.width, r.height].map((v) => Math.round(v * 10) / 10); };
  M.snap = (phase) => {
    const nav = document.getElementById('nav');
    // Before app.js has built the shell there is no menu (and no page): said as such, not skipped.
    if (!nav) { M.samples.push({ phase, t: Math.round(performance.now()), nav: null, menu: document.documentElement.getAttribute('data-menu') }); return; }
    const items = [...nav.querySelectorAll('button[data-page]')];
    const named = items.filter((b) => { const l = b.querySelector('.nav-label'); return l && l.getBoundingClientRect().width > 0; }).length;
    M.samples.push({
      phase, t: Math.round(performance.now()), nav: box(nav), main: (box(document.querySelector('.main')) || [null])[0],
      menu: document.documentElement.getAttribute('data-menu'), rail: document.documentElement.dataset.rail || null,
      items: items.length, named,
    });
  };
  const frame = () => { if (M.stop) return; M.snap('frame'); requestAnimationFrame(frame); };
  requestAnimationFrame(frame);
  // A headless WebKit runs few animation frames: a 20 ms timer measures between them.
  setInterval(() => M.snap('tick'), 20);
  document.addEventListener('DOMContentLoaded', () => M.snap('DOMContentLoaded'));
  window.addEventListener('load', () => { M.snap('load'); setTimeout(() => M.snap('load+1s'), 1000); });
}

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

async function main() {
  const pw = await loadPlaywright(ROOT, 'menu-check');
  if (!pw) return 0;
  let failed = 0;
  const fail = (where, why) => { failed++; console.log(`FAIL ${where}: ${why}`); };
  const pass = (where, what) => console.log(`ok   ${where}: ${what}`);

  for (const name of BROWSERS) {
    const browser = await pw[name].launch();
    for (const [vw, vh] of SIZES) {
      const where0 = `${name} ${vw}x${vh}`;
      const ctx = await browser.newContext({ viewport: { width: vw, height: vh } });
      if (CONFIG) await ctx.addInitScript((p) => { try { localStorage.setItem('elasticpro.configPath', p); } catch { /* none */ } }, path.resolve(CONFIG));
      const p = await ctx.newPage();
      p.setDefaultTimeout(TIMEOUT);
      const errs = [];
      p.on('pageerror', (e) => errs.push(String(e && e.message || e)));

      // Leave the old state behind: the rail folded, the menu on top in this browser and on the account.
      await p.goto(`${BASE}/#/${PAGES[0]}`);
      await p.waitForSelector('#nav button[data-page]');
      const seeded = await p.evaluate(async () => {
        localStorage.setItem('elasticpro.menu.rail', '1');
        const out = { idb: false, account: null };
        try { (await import('/js/lib/idb.js')).idb.setKV('menu', 'top'); out.idb = true; } catch (e) { out.idb = String(e); }
        try {
          const r = await fetch('/bridge', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ type: 'PREFS_SET', prefs: { menu: 'top' } }) });
          out.account = (await r.json()).ok;
        } catch (e) { out.account = String(e); }
        return out;
      });
      console.log(`     ${where0}: old state left behind (rail=1, IndexedDB menu=top ${seeded.idb}, account menu=top ok=${seeded.account})`);
      await ctx.addInitScript(sampler);

      let ref = null;
      const judge = (where, all) => {
        let samples = all;
        // Leading samples taken before app.js built the shell have no menu; from the first one that
        // has it, every sample must be the same, and the menu must never go away again.
        const at = samples.findIndex((s) => s.nav);
        if (at < 0) return fail(where, 'the menu was never measured');
        const before = samples.slice(0, at).map((s) => s.phase).filter((ph) => ph !== 'frame' && ph !== 'tick');
        samples = samples.slice(at);
        const first = samples[0];
        const off = all.find((x) => x.menu !== 'left');
        if (off) fail(where, `html[data-menu] is "${off.menu}" at ${off.phase} ${off.t} ms, not "left" (theme-boot.js stamps it before the first paint)`);
        if (!ref) ref = { nav: first.nav, main: first.main };
        const moved = samples.filter((s) => !s.nav || !same(s.nav, ref.nav) || !same(s.main, ref.main) || s.rail);
        if (moved.length) {
          const m = moved[0];
          return fail(where, `${moved.length} of ${samples.length} measurements differ — first at ${m.phase} ${m.t} ms: nav ${m.nav} main ${m.main} rail ${m.rail} (expected nav ${ref.nav} main ${ref.main})`);
        }
        const last = samples[samples.length - 1];
        if (!last.items || last.named !== last.items) return fail(where, `${last.named} of ${last.items} menu items show their name`);
        const phases = ['DOMContentLoaded', 'load', 'load+1s', 'drawn+1s'].filter((ph) => samples.some((s) => s.phase === ph));
        pass(where, `${samples.length} measurements from its first frame at ${first.t} ms (${phases.join(', ') || 'frames and 20 ms ticks only'}${before.length ? `; not built yet at ${before.join(', ')}` : ''}): all nav [${ref.nav}] page left ${ref.main}, ${last.items} items named`);
      };

      for (const page of PAGES) {
        // A real load each time: going from #/a to #/b on the same address is only a hash change.
        await p.goto('about:blank');
        await p.goto(`${BASE}/#/${page}`);
        await p.waitForFunction(() => window.__menuCheck && window.__menuCheck.samples.some((s) => s.phase === 'load+1s'));
        // And once more a second after the menu is drawn, wherever load fell.
        await p.waitForSelector('#nav button[data-page]');
        await sleep(1000);
        const s = await p.evaluate(() => { window.__menuCheck.snap('drawn+1s'); return window.__menuCheck.samples; });
        if (!['DOMContentLoaded', 'load', 'load+1s'].every((ph) => s.some((x) => x.phase === ph))) fail(`${where0} ${page}`, 'missed DOMContentLoaded, load or load+1s');
        judge(`${where0} ${page} (fresh load)`, s);
      }

      // Moving between pages from the menu, then an idle wait with the pointer resting on the menu
      // and then on the page (the old rail peeked on mouseenter and folded when idle).
      await p.evaluate(() => { window.__menuCheck.samples.length = 0; });
      for (const page of PAGES) {
        const b = p.locator(`#nav button[data-page="${page}"]`);
        if (await b.count()) { await b.first().click(); await sleep(600); }
      }
      const nb = await p.evaluate(() => { const r = document.getElementById('nav').getBoundingClientRect(); return { x: r.left + Math.min(r.width / 2, 40), y: r.top + Math.min(r.height / 2, 16) }; });
      await p.mouse.move(nb.x, nb.y); await sleep(IDLE_MS / 2);
      await p.mouse.move(vw - 20, vh - 20); await sleep(IDLE_MS / 2);
      judge(`${where0} menu clicks + idle ${IDLE_MS} ms`, await p.evaluate(() => window.__menuCheck.samples));
      if (errs.length) fail(where0, `page errors: ${[...new Set(errs)].slice(0, 3).join(' ; ')}`);
      await ctx.close();
    }
    await browser.close();
  }
  console.log(failed ? `menu-check: ${failed} failure(s)` : 'menu-check: the menu never moved');
  return failed ? 1 : 0;
}

main().then((rc) => process.exit(rc), (e) => { console.error(e); process.exit(2); });
