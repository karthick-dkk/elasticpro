/**
 * When a credential stops working, in words: API tokens (Accounts) and display links
 * (Config-Management › Play). One definition for both tables.
 *
 * A token or link expiring within `warnDays` (the core's EXPIRY_WARN_DAYS, 14, sent as
 * `expiryWarnDays` in USER_LIST) is flagged; one with no expiry at all — permanent by an
 * administrator's explicit choice, or made before 0.3.113 — carries a standing notice for as
 * long as it stands, because a credential that never expires is the exception, not the rule.
 */

export const EXPIRY_WARN_DAYS = 14;

const DAY = 86400000;

/** Milliseconds from seconds or milliseconds (the core sends tokens in s, links in ms). */
export function toMs(t) {
  if (t == null || t === '' || !Number.isFinite(Number(t))) return null;
  const n = Number(t);
  return n < 1e12 ? n * 1000 : n;
}

/**
 * `{state, tone, text, title}` for an expiry time (s or ms; null = never).
 * state: 'never' | 'expired' | 'soon' | 'ok'.
 */
export function expiryState(expiresAt, now = Date.now(), warnDays = EXPIRY_WARN_DAYS) {
  const at = toMs(expiresAt);
  if (at == null) {
    return { state: 'never', tone: 'yellow', text: 'never expires',
      title: 'No expiry: it works until it is revoked. Replace it with one that expires.' };
  }
  const left = at - now;
  const date = new Date(at).toISOString().slice(0, 10);
  if (left <= 0) return { state: 'expired', tone: 'red', text: `expired ${date}`, title: 'No longer accepted.' };
  const days = Math.ceil(left / DAY);
  if (days <= warnDays) {
    return { state: 'soon', tone: 'yellow', text: days <= 1 ? 'expires within a day' : `expires in ${days} days`,
      title: `Expires ${date}. Make a new one before then.` };
  }
  return { state: 'ok', tone: 'green', text: `expires ${date}`, title: `${days} days left` };
}

/** How many of these expire soon or never — the page's one-line warning. */
export function expiryCounts(list, now = Date.now(), warnDays = EXPIRY_WARN_DAYS, pick = (x) => x.expiresAt) {
  const out = { soon: 0, never: 0, expired: 0 };
  for (const x of list || []) {
    const s = expiryState(pick(x), now, warnDays).state;
    if (s in out) out[s]++;
  }
  return out;
}
