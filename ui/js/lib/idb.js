/** Minimal IndexedDB helper. Stores the config FILE HANDLE, query history, alert
 *  acknowledgements and notes, and UI settings.
 *  It never stores credentials — the config file on disk stays the only place they live. */

import { redactSecrets, redactPath } from './redact.js';
const DB_NAME = 'elasticpro';
const DB_VERSION = 3;
const STORES = { handles: 'handles', queries: 'queries', kv: 'kv', acks: 'acks', repoSize: 'repoSize' };

let dbPromise = null;

function open() {
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve, reject) => {
    const req = indexedDB.open(DB_NAME, DB_VERSION);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(STORES.handles)) db.createObjectStore(STORES.handles);
      if (!db.objectStoreNames.contains(STORES.kv)) db.createObjectStore(STORES.kv);
      if (!db.objectStoreNames.contains(STORES.queries)) {
        const s = db.createObjectStore(STORES.queries, { keyPath: 'id' });
        s.createIndex('ts', 'ts');
        s.createIndex('fav', 'fav');
      }
      // v2: acknowledgements and operator notes against an alert key
      if (!db.objectStoreNames.contains(STORES.acks)) db.createObjectStore(STORES.acks, { keyPath: 'key' });
      // v3: measured snapshot repository bytes, one row per (cluster, repo, snapshot). Not
      // written or read since 0.3.104 (the core keeps the sizes); the store stays so the
      // database version need not move.
      if (!db.objectStoreNames.contains(STORES.repoSize)) {
        const s = db.createObjectStore(STORES.repoSize, { keyPath: 'id' });
        s.createIndex('clusterId', 'clusterId');
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
  return dbPromise;
}

function tx(store, mode, fn) {
  return open().then(
    (db) =>
      new Promise((resolve, reject) => {
        const t = db.transaction(store, mode);
        const os = t.objectStore(store);
        let result;
        try {
          result = fn(os);
        } catch (e) {
          reject(e);
          return;
        }
        t.oncomplete = () => resolve(result instanceof IDBRequest ? result.result : result);
        t.onerror = () => reject(t.error);
        t.onabort = () => reject(t.error);
      })
  );
}

export const idb = {
  getHandle: (k = 'config') => tx(STORES.handles, 'readonly', (os) => os.get(k)),
  setHandle: (h, k = 'config') => tx(STORES.handles, 'readwrite', (os) => os.put(h, k)),
  delHandle: (k = 'config') => tx(STORES.handles, 'readwrite', (os) => os.delete(k)),

  getKV: (k) => tx(STORES.kv, 'readonly', (os) => os.get(k)),
  setKV: (k, v) => tx(STORES.kv, 'readwrite', (os) => os.put(v, k)),

  getAck: (k) => tx(STORES.acks, 'readonly', (os) => os.get(k)),
  putAck: (a) => tx(STORES.acks, 'readwrite', (os) => os.put(a)),
  delAck: (k) => tx(STORES.acks, 'readwrite', (os) => os.delete(k)),
  allAcks: () => tx(STORES.acks, 'readonly', (os) => os.getAll()),

  // Never a secret in browser storage: a body's password/token fields are redacted here,

  // the one place every history write goes through (lib/redact.js).

  putQuery: (q) => { const safe = { ...q, path: redactPath(q.path), body: redactSecrets(q.body) }; return (tx(STORES.queries, 'readwrite', (os) => os.put(safe))); },
  delQuery: (id) => tx(STORES.queries, 'readwrite', (os) => os.delete(id)),
  allQueries: () => tx(STORES.queries, 'readonly', (os) => os.getAll()),
  clearQueries: () => tx(STORES.queries, 'readwrite', (os) => os.clear()),
};
