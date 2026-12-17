/**
 * The forced password change sends the current password (0.3.113): typed on this screen when
 * the person arrives already signed in, carried over from the sign-in they just made otherwise.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const ROOT = path.resolve(import.meta.dirname, '../..');
const { JSDOM } = await import('jsdom');
const dom = new JSDOM('<!doctype html><html><body><div id="root"></div></body></html>', { url: 'https://ep.test/' });
for (const k of ['window', 'document', 'Node', 'Element', 'HTMLElement', 'KeyboardEvent', 'Event', 'CustomEvent', 'localStorage', 'sessionStorage', 'navigator']) {
  try { globalThis[k] = k === 'window' ? dom.window : dom.window[k]; } catch (_) { /* read-only in this Node */ }
}
const sent = [];
globalThis.fetch = async (_url, init) => {
  const m = JSON.parse(init.body);
  sent.push(m);
  const reply = m.type === 'LOGIN' ? { ok: true, cookie: true, caller: { name: 'bob', role: 'user', mustChange: true } } : { ok: true };
  return { ok: true, status: 200, headers: { get: () => null }, json: async () => reply, text: async () => JSON.stringify(reply) };
};
const { loginScreen } = await import(pathToFileURL(path.join(ROOT, 'ui/js/ui/login.js')).href);
const tick = () => new Promise((r) => setTimeout(r, 120));
const enter = (el) => el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
const NEW = 'a-long-new-passphrase';

test('arriving fenced: the current password is asked for and sent', async () => {
  loginScreen(document.getElementById('root'), { mode: 'change', hint: { name: 'bob', role: 'user', mustChange: true } });
  assert.ok(document.getElementById('login-cur'), 'a current-password field');
  document.getElementById('login-pw').value = NEW;
  document.getElementById('login-pw2').value = NEW;
  enter(document.getElementById('login-pw2'));
  await tick();
  assert.equal(sent.length, 0, 'nothing sent without the current password');
  document.getElementById('login-cur').value = 'the-old-password';
  document.getElementById('login-pw').value = NEW;
  document.getElementById('login-pw2').value = NEW;
  enter(document.getElementById('login-pw2'));
  await tick();
  const m = sent.at(-1);
  assert.deepEqual([m.type, m.name, m.password, m.current], ['USER_SET_PASSWORD', 'bob', NEW, 'the-old-password']);
});

test('straight after signing in: the password just typed is the current one, not asked again', async () => {
  sent.length = 0;
  loginScreen(document.getElementById('root'));
  document.getElementById('login-name').value = 'bob';
  document.getElementById('login-pw').value = 'typed-at-sign-in';
  enter(document.getElementById('login-pw'));
  await tick();
  assert.equal(document.getElementById('login-cur'), null);
  document.getElementById('login-pw').value = NEW;
  document.getElementById('login-pw2').value = NEW;
  enter(document.getElementById('login-pw2'));
  await tick();
  assert.equal(sent.at(-1).type, 'USER_SET_PASSWORD');
  assert.equal(sent.at(-1).current, 'typed-at-sign-in');
});
