/**
 * People's comments on log availability periods (owner, 2026-11-29): what somebody wrote about
 * a run of days ("DC-2 shipper stopped after an OS patch"), kept on the server and shown with
 * their name and time beside what ElasticPro worked out — never mixed into it.
 *
 * The core keeps them (LOGMAP_NOTE_LIST / _SET / _CLEAR): a note names the cluster, the
 * pattern as shown (`family`, e.g. "logstash-*"), the days it was written for (`from`, `to`)
 * and its text; an edit keeps the earlier text in `history`. Everyone who can see the cluster
 * reads them; an operator or an admin writes them.
 *
 * A list that could not be read is said so — never shown as "no comments".
 */

import { bridge } from './transport.js';

/** The longest comment the core takes. */
export const NOTE_MAX = 1000;

/**
 * Whether this caller is offered Add / Edit: an operator or an admin, never a display link.
 * `caller` is WHOAMI's `{name, role}`; null is the portable build, its own administrator.
 * Only what is offered — the core refuses the rest either way.
 */
export function mayWriteNotes(caller) {
  if (caller == null) return true;
  if (caller.playOnly || caller.scope === 'play_only') return false;
  return caller.role === 'operator' || caller.role === 'admin';
}

/** What a failed answer means, in words. */
export function notesError(res) {
  if (!res) return 'no answer from the server';
  if (res.kind === 'bad_message') return 'this ElasticPro server does not keep comments yet (its core is older than this page)';
  if (res.kind === 'forbidden') return 'your account may not read or write the comments of this cluster';
  if (res.kind === 'not_found') return 'that comment is not there any more (somebody removed it)';
  if (res.kind === 'bad_request') return res.message || 'the server did not take it (at most 1000 characters; dates From ≤ To)';
  return res.message || res.kind || 'no answer from the server';
}

/** `{ok: true, notes}` or `{ok: false, why}` for one cluster. */
export async function listNotes(cluster) {
  let res;
  try { res = await bridge({ type: 'LOGMAP_NOTE_LIST', cluster }); } catch (e) { res = { ok: false, message: e && e.message }; }
  if (res && res.ok && Array.isArray(res.notes)) return { ok: true, notes: res.notes };
  return { ok: false, why: notesError(res) };
}

/** Add (no id) or edit (id) a comment. The answer carries the cluster's notes as they are now. */
export async function setNote({ cluster, family, from, to, text, id = null }) {
  const msg = { type: 'LOGMAP_NOTE_SET', cluster, family, from, to, text };
  if (id) msg.id = id;
  let res;
  try { res = await bridge(msg); } catch (e) { res = { ok: false, message: e && e.message }; }
  return res && res.ok ? { ok: true, note: res.note, notes: Array.isArray(res.notes) ? res.notes : null } : { ok: false, why: notesError(res) };
}

export async function clearNote(id) {
  let res;
  try { res = await bridge({ type: 'LOGMAP_NOTE_CLEAR', id }); } catch (e) { res = { ok: false, message: e && e.message }; }
  return res && res.ok ? { ok: true, notes: Array.isArray(res.notes) ? res.notes : null } : { ok: false, why: notesError(res) };
}

const t = (iso) => Date.parse(`${iso}T00:00:00Z`);
/** Days two inclusive ranges share; 0 when they do not touch. */
export function overlapDays(a, b) {
  const lo = Math.max(t(a.from), t(b.from)), hi = Math.min(t(a.to), t(b.to));
  return hi < lo ? 0 : Math.round((hi - lo) / 86400000) + 1;
}

/**
 * Which period each comment belongs to: matched by cluster + pattern + from + to. When no
 * period has exactly those days any more (the days moved since it was written), it goes on
 * the period that shares the most days with it, marked `changed`; one that shares none is an
 * orphan, listed apart and never dropped.
 *
 * @returns {{ byPeriod: Map<number, Array<{note, changed}>>, orphans: Array<note> }}
 *          keyed by the period's index in `periods`.
 */
export function matchNotes(notes, periods, { cluster, family }) {
  const byPeriod = new Map();
  const orphans = [];
  const put = (i, note, changed) => { const a = byPeriod.get(i) || []; a.push({ note, changed }); byPeriod.set(i, a); };
  for (const note of Array.isArray(notes) ? notes : []) {
    if (!note || note.cluster !== cluster || note.family !== family) continue;
    const exact = periods.findIndex((p) => p.from === note.from && p.to === note.to);
    if (exact >= 0) { put(exact, note, false); continue; }
    let best = -1, most = 0;
    periods.forEach((p, i) => { const n = overlapDays(p, note); if (n > most) { most = n; best = i; } });
    if (best >= 0) put(best, note, true); else orphans.push(note);
  }
  for (const a of byPeriod.values()) a.sort((x, y) => (x.note.at || 0) - (y.note.at || 0));
  return { byPeriod, orphans };
}

/** One comment as a line for Copy table / CSV: "text — by, time", with the days it was written for when they changed. */
export function noteLine({ note, changed }, when = (ms) => new Date(Number(ms)).toISOString().replace('T', ' ').slice(0, 16) + ' UTC') {
  const tail = changed ? ` [written for ${note.from} → ${note.to}; the period has changed since]` : '';
  return `${note.text} — ${note.by || 'unknown'}, ${note.at ? when(note.at) : 'time not known'}${tail}`;
}
