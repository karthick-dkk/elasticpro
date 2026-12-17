/**
 * The sign-in rules on the Accounts page (0.3.113): token and link expiry in words (one
 * definition, core/expiry.js, for both tables), and the rules card read from USER_LIST — what
 * the core enforces, never a copy. Nothing here touches a core.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const E = await import(pathToFileURL(path.join(ROOT, 'ui/js/core/expiry.js')).href);
const { JSDOM } = await import('jsdom');
const dom = new JSDOM('<!doctype html><html><body><div id="host"></div></body></html>', { url: 'https://ep.test/' });
for (const k of ['window', 'document', 'Node', 'Element', 'HTMLElement', 'KeyboardEvent', 'Event', 'CustomEvent', 'localStorage', 'sessionStorage', 'navigator']) {
  try { globalThis[k] = k === 'window' ? dom.window : dom.window[k]; } catch (_) { /* read-only in this Node */ }
}
globalThis.fetch = async () => ({ ok: true, status: 200, headers: { get: () => null }, json: async () => ({ ok: true }), text: async () => '{"ok":true}' });
const A = await import(pathToFileURL(path.join(ROOT, 'ui/js/pages/accounts.js')).href);

const NOW = Date.UTC(2026, 11, 17);
const DAY = 86400000;

test('an expiry is ok, soon from 14 days, expired, or never — seconds or milliseconds alike', () => {
  assert.equal(E.EXPIRY_WARN_DAYS, 14);
  assert.equal(E.expiryState(null, NOW).state, 'never');
  assert.equal(E.expiryState(undefined, NOW).tone, 'yellow', 'no expiry is a standing notice, not a pass');
  assert.equal(E.expiryState((NOW + 90 * DAY) / 1000, NOW).state, 'ok', 'tokens arrive in seconds');
  assert.equal(E.expiryState(NOW + 90 * DAY, NOW).state, 'ok', 'links in milliseconds');
  assert.equal(E.expiryState(NOW + 15 * DAY, NOW).state, 'ok');
  const soon = E.expiryState(NOW + 14 * DAY, NOW);
  assert.equal(soon.state, 'soon');
  assert.match(soon.text, /14 days/);
  assert.equal(E.expiryState(NOW + 3600000, NOW).text, 'expires within a day');
  assert.equal(E.expiryState(NOW - 1, NOW).state, 'expired');
  assert.deepEqual(E.expiryCounts([{ expiresAt: null }, { expiresAt: NOW + DAY }, { expiresAt: NOW + 60 * DAY }, { expiresAt: NOW - DAY }], NOW),
    { soon: 1, never: 1, expired: 1 });
});

test('the rules card says what USER_LIST reports, and the shipped defaults when it is silent', () => {
  const r = A.signInRules({
    sessionLimits: { idleHours: 8, maxHours: 24 }, passwordPolicy: { minLength: 16, history: 5, maxAgeDays: 0, denyList: 1105 },
    identity: { localLogin: 'break-glass-only', groupsHeader: 'x-auth-groups', roleMap: [{ group: 'ep-admins', role: 'admin' }], defaultRole: 'guest' },
    breakGlassAdmins: 1, tokenDefaultDays: 90, tokenMaxDays: 365, expiryWarnDays: 14,
  });
  const lines = Object.fromEntries(A.rulesLines(r));
  assert.match(lines.Sessions, /8 hours unused/);
  assert.match(lines.Sessions, /24 hours after sign-in/);
  assert.match(lines.Passwords, /at least 16 characters/);
  assert.match(lines.Passwords, /last 5/);
  assert.match(lines['Password sign-in'], /break-glass accounts only .* 1 administrator flagged/);
  assert.match(lines['Identity provider'], /ep-admins → admin; anyone else → guest/);
  assert.match(lines['API tokens'], /90 days unless chosen, at most 365/);
  const idleOff = Object.fromEntries(A.rulesLines(A.signInRules({ sessionLimits: { idleHours: null, maxHours: 24 } })));
  assert.match(idleOff.Sessions, /never end for being unused/);
  const silent = A.signInRules({});
  assert.equal(silent.minLength, 14, 'the 14-character floor, not the old 8');
  assert.equal(silent.localLogin, 'on');
});

test('a token row shows its end date, and one without carries the notice', () => {
  for (const [at, want] of [[null, /never expires/], [(Date.now() + 5 * DAY) / 1000, /expires in 5 days/]]) {
    const text = A.expiryCell(at).textContent;
    assert.match(text, want);
  }
});

test("changing one's own password sends the current one; resetting someone else's does not", () => {
  assert.deepEqual(A.passwordMessage({ name: 'Admin' }, 'a-new-long-passphrase', 'the-old-one', true),
    { type: 'USER_SET_PASSWORD', name: 'Admin', password: 'a-new-long-passphrase', current: 'the-old-one' });
  assert.deepEqual(A.passwordMessage({ name: 'bob' }, 'a-new-long-passphrase', undefined, false),
    { type: 'USER_SET_PASSWORD', name: 'bob', password: 'a-new-long-passphrase' });
});
