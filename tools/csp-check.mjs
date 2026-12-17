#!/usr/bin/env node
/**
 * Does the app run under its own Content-Security-Policy? In Chromium and WebKit: every
 * page, the dialogs its buttons open, the sign-in and change-password screens — with zero
 * `securitypolicyviolation` events and no console line about a refused script, style, image,
 * font or connection.
 *
 *   for i in 0 1 2 3 4; do MOCK_CLUSTER_NAME=mock$i node tools/mock-es.mjs $((9299+i)) & done
 *   ELASTICPRO_DATA_DIR=$(mktemp -d) cargo run -p elasticpro-core --features bridge \
 *     --bin elasticpro-bridge -- ui 8765 &
 *   node tools/csp-check.mjs --base http://127.0.0.1:8765 --config $PWD/tools/fit-fixture.json
 *
 * Why it exists: the core sends `script-src 'self'; style-src 'self'` with no 'unsafe-inline'
 * (bin/bridge.rs CSP_BASE, 0.3.113). An inline <script>, an HTML string carrying a style="…"
 * attribute, or a library that evals would be refused by the browser and not by jsdom, which
 * does not enforce a policy. So the policy is checked where it is enforced.
 *
 * The policy itself is checked first: the page must arrive with the core's header, or
 * nothing below means anything.
 *
 * Buttons are pressed to open dialogs; Escape closes them. Buttons whose words say they
 * write, send, delete or measure are not pressed (and the core refuses a write without its
 * own unlock and a request a person made). WHOAMI is stubbed so the Accounts page is on and
 * so the sign-in and change-password screens can be drawn.
 *
 * Needs playwright with chromium and webkit (tools/lib/playwright.mjs). Exits 0 with a notice
 * when it is absent, like the other browser checks.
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
const PRESS = !process.argv.includes('--no-press');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const PAGES = ['alerts', 'overview', 'indices', 'indices/docs/logstash-*', 'shards',
  'log-delay', 'log-delay/devices', 'log-delay/live', 'console', 'snapshots',
  'reports/overview', 'reports/daily', 'reports/capacity', 'reports/measure', 'reports/planning', 'reports/exports',
  'jobs', 'jobs/history', 'jobs/settings', 'jobs/requests', 'jobs/requests/health', 'jobs/requests/cost',
  'automation', 'accounts', 'settings',
  'settings/clusters/creds', 'settings/clusters/trust', 'settings/zabbix/zabbix', 'settings/alerts/triggers', 'settings/requests/policy',
  'settings/reports/fields', 'settings/reports/mail', 'settings/reports/templates', 'settings/data/backend', 'settings/data/schedule',
  'settings/play/play', 'settings/system/defaults', 'settings/system/file', 'play'];

// Words on a button that does something rather than open something.
const NO_PRESS = /delete|remove|revoke|save|apply|send|run|stop|start|measure|fetch|refresh|reload|clear|restore|import|upload|test|pair|sync|unlock|lock|block|reset|sign out|log ?out|download|export|copy|retry|arm|disarm|enable|disable|close|cancel|play|full ?screen|theme/i;

const pw = await loadPlaywright(ROOT, 'csp-check');
if (!pw) process.exit(0);

const head = await fetch(`${BASE}/`).catch((e) => { console.error(`csp-check: no bridge at ${BASE} (${e.message})`); process.exit(2); });
const policy = head.headers.get('content-security-policy') || '';
const need = ["default-src 'self'", "script-src 'self'", "style-src 'self'", "object-src 'none'", "base-uri 'none'", 'frame-ancestors'];
const missing = need.filter((d) => !policy.includes(d));
if (missing.length || /unsafe-inline|unsafe-eval/.test(policy)) {
  console.error(`csp-check: FAIL the page's policy is not the core's: ${policy || '(none)'}${missing.length ? ` — missing ${missing.join(', ')}` : ''}`);
  process.exit(1);
}
console.log(`policy: ${policy}`);

const WHO = {
  admin: { ok: true, authRequired: true, needsBootstrap: false, apiTokens: true, edition: 'hosted', caller: { name: 'qa', role: 'admin' } },
  signin: { ok: true, authRequired: true, needsBootstrap: false, apiTokens: true, edition: 'hosted', caller: null },
  change: { ok: true, authRequired: true, needsBootstrap: false, apiTokens: true, edition: 'hosted', caller: { name: 'qa', role: 'user', mustChange: true } },
};

let failures = 0;
let visited = 0;
let engineSeen = 0;
for (const name of BROWSERS) {
  const browser = await pw[name].launch();
  const run = async (who, ids, press) => {
    const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    // Collected in the page, from before the first script runs.
    // WebKit's Linux build (the one Playwright drives) refuses a style of its own on every
    // <select> — even one with no style attribute, made with createElement — as a
    // style-src-attr violation whose target is the <select>, or the document while the select is
    // not (or no longer) in it. That is the engine's, not the page's: counted apart (`__engine`)
    // and named in a note. The page's own inline styles are still caught: by Chromium, which has
    // no such artefact, for every element, and by WebKit for every connected element but a
    // <select>.
    const engineSelect = name === 'webkit';
    await ctx.addInitScript((skipSelect) => {
      window.__csp = [];
      window.__engine = 0;
      document.addEventListener('securitypolicyviolation', (e) => {
        const d = e.violatedDirective || e.effectiveDirective;
        if (skipSelect && d === 'style-src-attr' && e.target && (e.target.nodeName === 'SELECT' || e.target.nodeType === 9)) {
          window.__engine++;
          return;
        }
        const t = e.target && e.target.nodeName ? ` on <${e.target.nodeName.toLowerCase()}${e.target.className && typeof e.target.className === 'string' ? `.${e.target.className.trim().split(/\s+/).join('.')}` : ''}${e.target.hasAttribute && e.target.hasAttribute('style') ? ` style="${e.target.getAttribute('style')}"` : ''}>` : '';
        window.__csp.push(`${d}: ${e.blockedURI || '(inline)'}${t} ${e.sourceFile ? `at ${e.sourceFile}:${e.lineNumber}` : ''}`.trim());
      });
    }, engineSelect);
    if (CONFIG) await ctx.addInitScript((p) => { try { localStorage.setItem('elasticpro.configPath', p); } catch { /* none */ } }, path.resolve(CONFIG));
    await ctx.route(`${BASE}/bridge`, async (route) => {
      const t = ((route.request().postData() || '').match(/"type"\s*:\s*"([A-Z_]+)"/) || [])[1];
      if (t === 'WHOAMI') return route.fulfill({ json: WHO[who] });
      return route.continue();
    });
    const page = await ctx.newPage();
    const consoleRefusals = [];
    page.on('console', (m) => {
      const t = m.text();
      if (/content security policy|content-security-policy|refused to (load|apply|execute|connect|evaluate)/i.test(t)) consoleRefusals.push(t);
    });
    const pageErrors = [];
    page.on('pageerror', (e) => pageErrors.push(String(e.message || e)));
    await page.goto(`${BASE}/#/${ids[0] || ''}`);
    await sleep(2500);
    // The detector must be seen to fire, or zero violations means nothing: one inline style
    // attribute, parsed from HTML, is exactly what the policy refuses.
    // Left in the page until it is read: WebKit reports a detached element's refusal against
    // the document, which the <select> rule below would not count.
    await page.evaluate(() => { const d = document.createElement('div'); d.id = 'csp-probe'; d.innerHTML = '<span style="color:red">x</span>'; document.body.append(d); });
    await sleep(400);
    const probe = await page.evaluate(() => { document.getElementById('csp-probe')?.remove(); return window.__csp.splice(0); });
    await page.evaluate(() => { window.__engine = 0; });
    consoleRefusals.splice(0);
    if (!probe.length) {
      failures++;
      console.log(`FAIL ${name} ${who}: the violation detector did not fire for an inline style — this engine's result would be meaningless`);
    }
    const report = async (label) => {
      visited++;
      const v = await page.evaluate(() => window.__csp.splice(0));
      const engine = await page.evaluate(() => { const n = window.__engine; window.__engine = 0; return n; });
      engineSeen += engine;
      // Each engine <select> refusal also logs one "Refused to apply a stylesheet" line.
      const c = consoleRefusals.splice(0);
      for (let i = 0; i < engine; i++) {
        const k = c.findIndex((t) => /^Refused to apply a stylesheet because its hash/.test(t));
        if (k < 0) break;
        c.splice(k, 1);
      }
      const bad = [...v, ...c];
      if (bad.length) {
        failures++;
        console.log(`FAIL ${name} ${label}\n  ${bad.join('\n  ')}`);
      } else console.log(`PASS ${name} ${label}`);
    };
    if (!ids.length) { await report(`${who} screen`); await ctx.close(); return pageErrors; }
    for (const id of ids) {
      await page.evaluate((h) => { location.hash = `#/${h}`; }, id);
      await sleep(1200);
      await report(id);
      if (!press) continue;
      const labels = await page.evaluate((re) => {
        const rx = new RegExp(re, 'i');
        return [...document.querySelectorAll('#root button')]
          .filter((b) => b.offsetParent && !b.disabled && !b.closest('.modal, dialog, nav, header'))
          .map((b) => (b.textContent || b.getAttribute('aria-label') || b.title || '').trim())
          .filter((t) => t && !rx.test(t))
          .slice(0, 20);
      }, NO_PRESS.source);
      for (const label of [...new Set(labels)]) {
        const b = page.locator('#root button:visible', { hasText: label }).first();
        try { await b.click({ timeout: 1000 }); } catch { continue; }
        await sleep(500);
        await report(`${id} › "${label.slice(0, 30)}"`);
        await page.keyboard.press('Escape');
        await sleep(200);
        if (!page.url().includes(`#/${id}`)) await page.evaluate((h) => { location.hash = `#/${h}`; }, id);
      }
    }
    await ctx.close();
    return pageErrors;
  };
  const errs = [...await run('admin', PAGES, PRESS), ...await run('signin', [], false), ...await run('change', [], false)];
  if (errs.length) console.log(`note ${name}: ${errs.length} page error(s), not CSP: ${[...new Set(errs)].slice(0, 5).join(' | ')}`);
  await browser.close();
}
if (engineSeen) console.log(`note: ${engineSeen} WebKit refusal(s) of the engine's own <select> style — not the page's, not counted (Chromium counts every element)`);
console.log(`\ncsp-check: ${visited} views, ${failures} with a violation`);
process.exit(failures ? 1 : 0);
