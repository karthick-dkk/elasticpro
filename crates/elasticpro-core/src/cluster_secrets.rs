//! Elasticsearch passwords the Zabbix module hands over.
//!
//! Zabbix keeps a cluster's password as the Secret macro `{$ELASTICSEARCH.PASSWORD}` — on the
//! cluster host (that cluster's own), or as a global macro (the default every cluster shares).
//! Nothing can read a Secret macro back through the Zabbix API, this core included, so a cluster
//! whose password was kept that way used to be added with no usable credential and polled into a
//! 401 on every interval. When an admin types the password in Cluster Management, the module now
//! also sends it here (`POST /sso/zabbix/cluster-secret`, signed like the role lookup; see
//! `zbx_sso::SecretPush`). This keeps it:
//!
//! * per cluster, keyed by the cluster host's technical name — what the Zabbix sync knows the
//!   cluster by — and `"*"` for the default;
//! * encrypted at rest with AES-256-GCM, the cluster's name bound in as associated data, in
//!   `cluster-secrets.json` in the data directory (mode 0600);
//! * under a key from `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` (or `ELASTICPRO_CLUSTER_SECRET_KEY`):
//!   64 hex characters, or any other string of at least 32 characters, hashed to 32 bytes. With
//!   neither set the key is made once, at random, in `cluster-secrets.key` beside the file
//!   (0600) and a warning says so: still encrypted, but a copy of the data directory then
//!   carries both halves. Deployments put the key outside it.
//!
//! What is never possible: reading a password back out through any message. The status is who
//! set it and when.
//!
//! **Key ring and rotation (0.3.113).** The key is held in a [`KeyRing`]: the current key, and
//! older ones only while a rotation or a migration is under way. Every value is sealed under the
//! current key with its id written in front (`crypto::seal_with_kid`); a value sealed before ids
//! existed (`enc:v1:key:`) is opened by trying each key. The key file may hold several keys, one
//! per line, the current one first. `SECRET_KEY_ROTATE` makes a new key, writes the file as
//! "new, then old" (so both open everything if anything stops half way), seals every secret the
//! core keeps again under the new key (this file, `mail.json`, `history-store.json`,
//! `zabbix-link.json`, the uploaded jump-host keys, the worker token, the kept backups), and only
//! then writes the file with the new key alone. The same re-seal runs at start when the ring
//! holds an older key — the key that used to sit beside this file (`cluster-secrets.key`) once a
//! key file outside the data directory is configured: it is used to open, everything is sealed
//! again under the configured key, and the file beside the data is deleted.
//!
//! Since 0.3.42 the hosted core keeps every credential of its own config clusters here too, not
//! only the ones Zabbix hands over: an admin types a cluster's password once (or the default
//! once, `"*"`, which every cluster without its own uses), and it is kept under
//! `cfg:<cluster id>` — the prefix keeps those apart from Zabbix host names. A credential that
//! is not a username and password (an API key, a bearer token) is kept as its whole
//! `Authorization` header, with `HEADER_USER` in place of a username; `header_for` turns either
//! kind into the header a request carries. Nothing outside this process ever sees one.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "cluster-secrets.json";
pub const KEY_FILE: &str = "cluster-secrets.key";
/// The name the default credential is kept under.
pub const DEFAULT: &str = "*";
/// The longest password accepted.
pub const MAX_PASSWORD: usize = 1024;
/// The prefix of a config cluster's entry: `cfg:<cluster id>`.
pub const CONFIG_PREFIX: &str = "cfg:";
/// In place of a username: the entry is a whole `Authorization` header (API key, bearer token).
pub const HEADER_USER: &str = "(authorization header)";

/// The entry name of a config cluster.
pub fn config_key(id: &str) -> String {
    format!("{CONFIG_PREFIX}{id}")
}

/// One entry as a status line shows it: never the secret.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub name: String,
    /// The username, or `None` for a header entry (API key or bearer token).
    pub user: Option<String>,
    pub set_by: String,
    pub set_at: u64,
    /// The destination it is bound to; empty when unbound.
    pub bound: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct Entry {
    user: String,
    /// `crypto::seal_with_key`, the cluster name as associated data.
    sealed: String,
    set_by: String,
    set_at: u64,
    /// The destination a config cluster's credential was kept for (address, route, certificate
    /// setting — `bridge::destination_of`). It is handed out for that destination only, so an
    /// entry left behind by a removed cluster cannot follow its name to another address. Empty
    /// for the default and for Zabbix's entries, which are not tied to one address.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    bound: String,
}

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    v: u32,
    clusters: BTreeMap<String, Entry>,
    /// The default was forgotten on purpose: by whom, and when. While it stands nothing but an
    /// explicit act (CREDENTIAL_SET or CREDENTIAL_PROMOTE of `"*"`) makes a default again — a
    /// browser that still carries a shared credential does not quietly put the forgotten one
    /// back (`bridge::keep_offered_credentials`). Setting a default removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_cleared: Option<Cleared>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cleared {
    pub by: String,
    pub at: u64,
}

/// A held credential. Its Debug never shows the password.
#[derive(Clone, PartialEq)]
pub struct Held {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Held").field("user", &self.user).field("password", &"<redacted>").finish()
    }
}

pub struct ClusterSecrets {
    path: Option<PathBuf>,
    ring: std::sync::Arc<KeyRing>,
    stored: RwLock<Stored>,
}

/// Where the key came from: it decides whether it can be rotated, and whether it sits beside
/// what it seals.
#[derive(Clone, Debug, PartialEq)]
pub enum KeySource {
    /// Made in memory for this process (tests, the desktop editions): nothing outlives it.
    Memory,
    /// `ELASTICPRO_CLUSTER_SECRET_KEY`: cannot be rotated from here.
    Env,
    /// `ELASTICPRO_CLUSTER_SECRET_KEY_FILE`.
    File(PathBuf),
    /// `cluster-secrets.key` in the data directory, beside the encrypted file (the fallback).
    Beside(PathBuf),
}

struct Keys {
    current: [u8; 32],
    /// Keys still accepted for opening: the one being rotated away from, a retired key beside
    /// the data being migrated away from. Empty in the steady state.
    older: Vec<[u8; 32]>,
}

/// The key (and, during a rotation, the keys) every secret the core keeps is sealed under.
/// Shared by everything that seals: `ClusterSecrets` itself, the Zabbix link file, the uploaded
/// jump-host keys, the worker token, backups.
pub struct KeyRing {
    keys: RwLock<Keys>,
    source: KeySource,
    /// The retired key beside the data, being migrated away from (deleted once done).
    legacy_beside: Option<PathBuf>,
    /// The data directory: a key file inside it is beside what it seals.
    data_dir: Option<PathBuf>,
    /// Why nothing can be kept (a configured key that is too short, a key file that could not be
    /// made), or None.
    problem: RwLock<Option<String>>,
    /// Held exclusively by a rotation from its first step to its last ([`KeyRing::rotation`]);
    /// shared by everything that seals a value and stores it ([`KeyRing::sealing`]), so no value
    /// is sealed under a key that the rotation then retires before the value is on disk.
    rotation: RwLock<()>,
    /// One rotation at a time: a second one is refused, not queued.
    rotating: parking_lot::Mutex<()>,
    /// The thread running the rotation: what it seals needs no shared hold (it has the lock).
    rotator: parking_lot::Mutex<Option<std::thread::ThreadId>>,
}

/// A rotation in progress ([`KeyRing::rotation`]). Dropping it ends the rotation.
pub struct Rotation<'a> {
    ring: &'a KeyRing,
    _one: parking_lot::MutexGuard<'a, ()>,
    _all: parking_lot::RwLockWriteGuard<'a, ()>,
}

impl Drop for Rotation<'_> {
    fn drop(&mut self) {
        *self.ring.rotator.lock() = None;
    }
}

/// Keys from a key file's text: one per line (blank lines and `#` comments skipped), the
/// current one first. At least one.
pub fn keys_from(text: &str) -> Result<Vec<[u8; 32]>, String> {
    let keys = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(key_from).collect::<Result<Vec<_>, _>>()?;
    if keys.is_empty() {
        return Err("the cluster secret key file is empty".into());
    }
    Ok(keys)
}

/// A key file's text for these keys: hex, one per line, the current one first.
fn keys_text(current: &[u8; 32], older: &[[u8; 32]]) -> String {
    std::iter::once(current).chain(older.iter()).map(|k| hex::encode(k) + "\n").collect()
}

impl KeyRing {
    fn memory() -> KeyRing {
        let mut key = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut key);
        KeyRing { keys: RwLock::new(Keys { current: key, older: vec![] }), source: KeySource::Memory, legacy_beside: None, data_dir: None,
                  problem: RwLock::new(None), rotation: RwLock::new(()), rotating: Default::default(), rotator: Default::default() }
    }

    /// The current key's id (`crypto::key_id`).
    pub fn current_id(&self) -> String {
        crate::crypto::key_id(&self.keys.read().current)
    }

    /// Ids of the older keys still accepted for opening.
    pub fn older_ids(&self) -> Vec<String> {
        self.keys.read().older.iter().map(crate::crypto::key_id).collect()
    }

    pub fn source(&self) -> &KeySource {
        &self.source
    }

    pub fn problem(&self) -> Option<String> {
        self.problem.read().clone()
    }

    /// Whether values sealed now outlive the process: a key from the environment or a file.
    pub fn persisted(&self) -> bool {
        self.source != KeySource::Memory
    }

    /// The key sits where a copy of the data directory carries it too.
    pub fn beside_data(&self) -> bool {
        match &self.source {
            KeySource::Beside(_) => true,
            KeySource::File(p) => self.data_dir.as_ref().is_some_and(|d| {
                let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
                canon(p).starts_with(canon(d))
            }),
            _ => false,
        }
    }

    /// Start a rotation: refused while another one runs; waits for every seal-and-store in
    /// progress to finish, and holds every new one off until the returned guard is dropped.
    pub fn rotation(&self) -> Result<Rotation<'_>, String> {
        let one = self.rotating.try_lock().ok_or_else(|| "a key rotation is already running; wait for it to finish".to_string())?;
        let all = self.rotation.write();
        *self.rotator.lock() = Some(std::thread::current().id());
        Ok(Rotation { ring: self, _one: one, _all: all })
    }

    /// Whether this thread runs the rotation in progress.
    pub fn in_rotation(&self) -> bool {
        *self.rotator.lock() == Some(std::thread::current().id())
    }

    /// Hold this from before sealing a value until it is stored: a rotation waits for it, and
    /// it waits for a rotation. `None` on the rotation's own thread (it holds the lock already).
    /// Never held across an `.await`.
    pub fn sealing(&self) -> Option<parking_lot::RwLockReadGuard<'_, ()>> {
        if self.in_rotation() {
            return None;
        }
        // Recursive: a caller that already holds it (put → seal) is never stopped by a
        // rotation that is waiting for it.
        Some(self.rotation.read_recursive())
    }

    /// Seal under the current key, its id in front.
    pub fn seal(&self, aad: &str, plain: &str) -> Result<String, String> {
        let _sealing = self.sealing();
        if let Some(p) = self.problem() {
            return Err(p);
        }
        crate::crypto::seal_with_kid(plain, &self.keys.read().current, aad)
    }

    /// Open with the key the value names, or (a value sealed before key ids) any key held.
    pub fn open(&self, aad: &str, sealed: &str) -> Option<String> {
        let k = self.keys.read();
        let all = std::iter::once(&k.current).chain(k.older.iter());
        match crate::crypto::sealed_key_id(sealed) {
            Some(id) => all.into_iter().find(|key| crate::crypto::key_id(key) == id)
                .and_then(|key| crate::crypto::open_with_key(sealed, key, aad).ok()),
            None => all.into_iter().find_map(|key| crate::crypto::open_with_key(sealed, key, aad).ok()),
        }
    }

    /// Whether a sealed value is under anything but the current key (or names no key).
    pub fn needs_reseal(&self, sealed: &str) -> bool {
        crate::crypto::sealed_key_id(sealed) != Some(self.current_id().as_str())
    }

    /// Open under any key held and seal again under the current one. `None`: it does not open.
    pub fn reseal(&self, aad: &str, sealed: &str) -> Option<Result<String, String>> {
        let plain = self.open(aad, sealed)?;
        Some(self.seal(aad, &plain))
    }

    /// The file the key is kept in, when it can be written from here.
    fn file(&self) -> Option<&Path> {
        match &self.source {
            KeySource::File(p) | KeySource::Beside(p) => Some(p),
            _ => None,
        }
    }

    /// Write the key file: atomically beside itself when its directory can be written, else in
    /// place (a key file bind-mounted on its own cannot be renamed over).
    fn write_file(&self, text: &str) -> Result<(), String> {
        let Some(p) = self.file() else {
            return Err("the key comes from ELASTICPRO_CLUSTER_SECRET_KEY (an environment value), which cannot be changed from here: \
                        put it in a file and name it in ELASTICPRO_CLUSTER_SECRET_KEY_FILE to rotate it".into());
        };
        if write_private(p, text.as_bytes()).is_ok() {
            return Ok(());
        }
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(p)
            .map_err(|e| format!("cannot write the key file {}: {e} — it must be writable by the core to rotate (docs/HANDBOOK.md \"Key rotation\")", p.display()))?;
        f.write_all(text.as_bytes()).and_then(|_| f.sync_all()).map_err(|e| format!("cannot write the key file {}: {e}", p.display()))
    }

    /// Step one of a rotation: a new key becomes current, the old one stays for opening, and the
    /// file says both (new first) before anything is sealed under the new one.
    pub fn begin_rotation(&self) -> Result<String, String> {
        if let Some(p) = self.problem() {
            return Err(p);
        }
        if self.source == KeySource::Memory {
            return Err("this edition keeps no key at rest, so there is nothing to rotate".into());
        }
        let mut new = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut new);
        let (cur, mut older) = { let k = self.keys.read(); (k.current, k.older.clone()) };
        older.insert(0, cur);
        self.write_file(&keys_text(&new, &older))?;
        *self.keys.write() = Keys { current: new, older };
        Ok(crate::crypto::key_id(&new))
    }

    /// The last step: every secret is sealed under the current key, so the file keeps it alone,
    /// the older keys are forgotten and a retired key beside the data is deleted.
    pub fn finish(&self) -> Result<Vec<String>, String> {
        let retired = self.older_ids();
        if !retired.is_empty() && self.file().is_some() {
            let cur = self.keys.read().current;
            self.write_file(&keys_text(&cur, &[]))?;
        }
        self.keys.write().older.clear();
        if let Some(b) = &self.legacy_beside {
            if b.exists() {
                std::fs::remove_file(b).map_err(|e| format!("cannot delete the retired key {}: {e}", b.display()))?;
                tracing::warn!(target: "audit", file = %b.display(), "cluster secrets: the key that sat beside the data was retired and deleted");
            }
        }
        Ok(retired)
    }

    /// Read the key file again (the report worker, after the core rotated). Keeps what is held
    /// when the file cannot be read.
    pub fn reload(&self) {
        let Some(p) = self.file() else { return };
        match std::fs::read_to_string(p).map_err(|e| e.to_string()).and_then(|t| keys_from(&t)) {
            Ok(mut ks) => {
                let current = ks.remove(0);
                let mut k = self.keys.write();
                // Keys this process held stay accepted for opening until it ends: a value it
                // read before the rotation finished may still be under one of them.
                let mut older: Vec<[u8; 32]> = ks;
                for o in std::iter::once(k.current).chain(k.older.iter().copied()) {
                    if o != current && !older.contains(&o) {
                        older.push(o);
                    }
                }
                *k = Keys { current, older };
            }
            Err(e) => tracing::warn!(error = %e, "cluster secrets: the key file could not be read again; keeping the key held"),
        }
    }

    /// For SECRET_KEY_STATUS and the security state: never a key.
    pub fn status(&self) -> serde_json::Value {
        let (source, file) = match &self.source {
            KeySource::Memory => ("memory", None),
            KeySource::Env => ("environment", None),
            KeySource::File(p) => ("file", Some(p.display().to_string())),
            KeySource::Beside(p) => ("beside-data", Some(p.display().to_string())),
        };
        serde_json::json!({
            "source": source, "file": file, "keyId": self.current_id(), "olderKeyIds": self.older_ids(),
            "besideData": self.beside_data(), "rotatable": self.file().is_some() && self.problem().is_none(),
            "migrating": self.legacy_beside.as_ref().is_some_and(|b| b.exists()), "problem": self.problem(),
        })
    }
}

/// A key from configuration: 64 hex characters as they are, anything else of 32+ characters hashed.
pub fn key_from(text: &str) -> Result<[u8; 32], String> {
    let t = text.trim();
    if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut k = [0u8; 32];
        hex::decode_to_slice(t, &mut k).map_err(|e| e.to_string())?;
        return Ok(k);
    }
    if t.len() < 32 {
        return Err(format!("the cluster secret key is {} characters; at least 32 are required", t.len()));
    }
    Ok(Sha256::digest(t.as_bytes()).into())
}

/// A temp name of its own beside `path`: `<file>.<pid>.<nonce>.tmp`, so two writers never share one.
fn temp_name(path: &Path) -> PathBuf {
    let file = path.file_name().and_then(|f| f.to_str()).unwrap_or("secret");
    path.with_file_name(format!("{file}.{}.{}.tmp", std::process::id(), crate::auth::random_hex(8)))
}

/// Write `bytes` to `path` so that no other user can read them at any moment: the temp file is
/// created 0600 before a byte goes in (never written first and chmodded after, which left it
/// readable per the umask in between), created new (an existing file of that name is an error,
/// not something to write through), synced, then renamed over the target. A failed write leaves
/// no temp file behind. The one private writer: the accounts, tokens, cluster secrets and Play
/// files all go through it (or [`write_atomic_mode`] for a mode of the file's own).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_mode(path, bytes, 0o600)
}

/// [`write_private`] with the final file's mode given: set on the temp file before a byte is
/// written (the umask can only have made it narrower at creation, and is undone here), and a
/// failure to set it is the write's failure, never ignored. For a file whose mode is someone
/// else's to choose — the hosted cluster config is shared with the host user's group.
pub(crate) fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = temp_name(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode & 0o600);
    }
    let written = (|| {
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        if mode & 0o777 != 0o600 {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

impl ClusterSecrets {
    /// In memory only, under a random key: what tests and the portable build get.
    pub fn in_memory() -> ClusterSecrets {
        ClusterSecrets { path: None, ring: std::sync::Arc::new(KeyRing::memory()), stored: RwLock::new(Stored { v: 1, ..Default::default() }) }
    }

    /// The store in `dir`, its key from the environment or (failing that) beside it.
    pub fn open(dir: Option<&Path>) -> ClusterSecrets {
        let env = std::env::var("ELASTICPRO_CLUSTER_SECRET_KEY").ok().filter(|v| !v.trim().is_empty());
        let file = std::env::var("ELASTICPRO_CLUSTER_SECRET_KEY_FILE").ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from);
        ClusterSecrets::open_from(dir, env.as_deref(), file.as_deref())
    }

    /// `open`, with the configured key given rather than read from the environment (tests).
    pub fn open_with(dir: Option<&Path>, configured_key: Option<&str>) -> ClusterSecrets {
        ClusterSecrets::open_from(dir, configured_key, None)
    }

    /// The store in `dir` with its key from `env_key` (a value), else `key_file` (made there, 0600,
    /// when missing), else `cluster-secrets.key` beside the data (made when missing).
    pub fn open_from(dir: Option<&Path>, env_key: Option<&str>, key_file: Option<&Path>) -> ClusterSecrets {
        let Some(dir) = dir else { return ClusterSecrets::in_memory() };
        let mut problem = None;
        let beside = dir.join(KEY_FILE);
        let make = |p: &Path| -> Result<Vec<[u8; 32]>, String> {
            let mut k = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut k);
            // The core and the report worker may start at once on a fresh volume: one key is
            // made, and both use it (docs/WORKER.md).
            let b = crate::worker::create_once(p, || (hex::encode(k) + "\n").into_bytes()).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            keys_from(&String::from_utf8_lossy(&b)).map_err(|why| format!("{}: {why}", p.display()))
        };
        // A key file made just now (first start with ELASTICPRO_CLUSTER_SECRET_KEY_FILE set).
        let mut made_file = false;
        let (source, loaded) = match (env_key, key_file) {
            (Some(t), _) => (KeySource::Env, keys_from(t)),
            // Set means configured: a file that is there but cannot be read, or is empty, is a
            // configuration error that stops sealing and the start — never "no key", and never
            // a fall-back to a key beside the data. Only a file that does not exist yet, in a
            // directory that does, is made (the first start); see the orphan check below.
            (None, Some(f)) => {
                let got = match std::fs::read_to_string(f) {
                    Ok(t) => keys_from(&t).map_err(|why| format!("ELASTICPRO_CLUSTER_SECRET_KEY_FILE={}: {why}", f.display())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => match f.parent().filter(|d| !d.as_os_str().is_empty() && !d.is_dir()) {
                        Some(d) => Err(format!("ELASTICPRO_CLUSTER_SECRET_KEY_FILE={}: its directory {} does not exist (is the key volume mounted?)", f.display(), d.display())),
                        None => { made_file = true; make(f) }
                    },
                    Err(e) => Err(format!("ELASTICPRO_CLUSTER_SECRET_KEY_FILE={}: cannot be read: {e}", f.display())),
                };
                (KeySource::File(f.to_path_buf()), got)
            }
            (None, None) => {
                let got = match std::fs::read_to_string(&beside) {
                    Ok(t) => match keys_from(&t) {
                        Ok(k) => Ok(k),
                        // An unreadable key beside the data is replaced, as before 0.3.113.
                        Err(_) => {
                            let mut k = [0u8; 32];
                            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut k);
                            write_private(&beside, hex::encode(k).as_bytes()).map(|_| vec![k]).map_err(|e| format!("cannot write {}: {e}", beside.display()))
                        }
                    },
                    Err(_) => make(&beside),
                };
                (KeySource::Beside(beside.clone()), got)
            }
        };
        let mut keys = match loaded {
            Ok(k) => k,
            Err(why) => {
                tracing::warn!("cluster secrets: {why}; the passwords Zabbix hands over cannot be kept");
                problem = Some(why);
                vec![[0u8; 32]]
            }
        };
        let current = keys.remove(0);
        let mut older = keys;
        // A key file outside the data is configured, and the key that used to sit beside the
        // data is still there: it opens what was sealed before, until the start-up re-seal
        // (`Core::reseal_all_secrets`) has sealed everything again and deletes it.
        let mut legacy_beside = None;
        if source != KeySource::Beside(beside.clone()) {
            if let Ok(old) = std::fs::read_to_string(&beside).map_err(|e| e.to_string()).and_then(|t| keys_from(&t)) {
                for k in old {
                    if k != current && !older.contains(&k) {
                        older.push(k);
                    }
                }
                legacy_beside = Some(beside.clone());
                tracing::warn!(key = %beside.display(), "cluster secrets: the key beside the data is being retired — everything is sealed again under the configured key, then it is deleted");
            }
        }
        let ring = KeyRing { keys: RwLock::new(Keys { current, older }), source, legacy_beside, data_dir: Some(dir.to_path_buf()), problem: RwLock::new(problem),
                             rotation: RwLock::new(()), rotating: Default::default(), rotator: Default::default() };
        if ring.problem().is_none() && ring.beside_data() {
            tracing::warn!(key = ?ring.file(),
                "cluster secrets: the key sits in the data directory, beside what it seals — a copy of the volume carries both halves; \
                 set ELASTICPRO_CLUSTER_SECRET_KEY_FILE to a file outside it (deploy.sh does, in deploy/secrets/)");
        }
        let path = dir.join(FILE);
        let stored = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Stored>(&b).ok()).unwrap_or(Stored { v: 1, ..Default::default() });
        // A key file made just now while secrets sealed under a key id nobody holds are kept:
        // the real key file is missing (a mount that did not happen), not new. Making a key then
        // would orphan every secret, so it is undone and the start refused.
        if made_file {
            let held: Vec<String> = std::iter::once(ring.current_id()).chain(ring.older_ids()).collect();
            let orphan = stored.clusters.values().filter_map(|e| crate::crypto::sealed_key_id(&e.sealed)).find(|id| !held.iter().any(|h| h.as_str() == *id));
            if let (Some(id), KeySource::File(f)) = (orphan, &ring.source) {
                let _ = std::fs::remove_file(f);
                *ring.problem.write() = Some(format!(
                    "ELASTICPRO_CLUSTER_SECRET_KEY_FILE={} did not exist, but {} holds secrets sealed under key {id}: \
                     the key file is missing (not mounted?), not new — put it back; a new key would make them unreadable",
                    f.display(), path.display()));
            }
        }
        if let Some(p) = ring.problem() {
            tracing::error!(target: "audit", "cluster secrets: {p}");
        }
        let s = ClusterSecrets { path: Some(path), ring: std::sync::Arc::new(ring), stored: RwLock::new(stored) };
        // A key that opens none of what is kept is said once, at start: the file is left as it is.
        let bad = s.stored.read().clusters.iter().filter(|(n, e)| s.ring.open(n, &e.sealed).is_none()).count();
        if bad > 0 {
            tracing::warn!(entries = bad, "cluster secrets: the key does not open {bad} kept password(s) — was the key changed?");
        }
        s
    }

    /// The key ring, for everything else that seals a secret of the core's own.
    pub fn ring(&self) -> std::sync::Arc<KeyRing> {
        self.ring.clone()
    }

    /// The ring when values sealed under it outlive the process (hosted, a working key): what
    /// the Zabbix link, the uploaded keys and the worker token seal with. `None` elsewhere, and
    /// they keep their files as before.
    pub fn sealer(&self) -> Option<std::sync::Arc<KeyRing>> {
        (self.can_seal_own().is_ok()).then(|| self.ring.clone())
    }

    /// Read the kept passwords again (the report worker, after the core changed one), and the
    /// key file with them (a rotation writes both).
    pub fn reload(&self) {
        self.ring.reload();
        let Some(p) = &self.path else { return };
        match std::fs::read(p) {
            Ok(b) => match serde_json::from_slice::<Stored>(&b) {
                Ok(s) => *self.stored.write() = s,
                Err(e) => tracing::warn!(error = %e, "cluster secrets: the file could not be read again; keeping what is held"),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => *self.stored.write() = Stored { v: 1, ..Default::default() },
            Err(e) => tracing::warn!(error = %e, "cluster secrets: the file could not be read again; keeping what is held"),
        }
    }

    /// Seal every entry again under the current key. Returns (sealed again, left as they were
    /// because no key opens them).
    pub fn reseal_entries(&self) -> Result<(usize, usize), String> {
        let mut st = self.stored.write();
        let (mut done, mut dead) = (0, 0);
        let mut next = st.clusters.clone();
        for (name, e) in next.iter_mut() {
            if !self.ring.needs_reseal(&e.sealed) {
                continue;
            }
            match self.ring.reseal(name, &e.sealed) {
                Some(r) => { e.sealed = r?; done += 1; }
                None => dead += 1,
            }
        }
        if done > 0 {
            if let Some(p) = &self.path {
                let shadow = Stored { v: 1, clusters: next.clone(), default_cleared: st.default_cleared.clone() };
                let bytes = serde_json::to_vec_pretty(&shadow).map_err(|e| e.to_string())?;
                write_private(p, &bytes).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            }
            st.clusters = next;
        }
        Ok((done, dead))
    }

    fn valid_name(cluster: &str) -> bool {
        let c = cluster.trim();
        !c.is_empty() && c.len() <= 128 && !c.chars().any(char::is_control) && c == cluster
    }

    /// Keep a password for `cluster` (`"*"` for the default). Replaces what was there.
    pub fn set(&self, cluster: &str, user: &str, password: &str, by: &str, now: u64) -> Result<(), String> {
        self.put(cluster, user, password, "", by, now)
    }

    fn put(&self, cluster: &str, user: &str, password: &str, bound: &str, by: &str, now: u64) -> Result<(), String> {
        if let Some(p) = self.ring.problem() {
            return Err(p);
        }
        if !ClusterSecrets::valid_name(cluster) {
            return Err("the cluster name is empty, too long or has control characters".into());
        }
        if password.is_empty() || password.len() > MAX_PASSWORD {
            return Err(format!("the password must be 1–{MAX_PASSWORD} bytes"));
        }
        // Sealed and stored under one hold of the rotation lock and the store's own: a rotation
        // either sees this entry when it seals everything again, or runs before it is sealed.
        let _sealing = self.ring.sealing();
        let mut st = self.stored.write();
        let sealed = self.ring.seal(cluster, password)?;
        st.v = 1;
        if cluster == DEFAULT {
            st.default_cleared = None;
        }
        st.clusters.insert(cluster.to_string(), Entry { user: user.trim().to_string(), sealed, set_by: by.to_string(), set_at: now, bound: bound.to_string() });
        if let Some(p) = &self.path {
            let bytes = serde_json::to_vec_pretty(&*st).map_err(|e| e.to_string())?;
            write_private(p, &bytes).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
        }
        Ok(())
    }

    /// The credential held for exactly this cluster name — no fallback here; see `for_cluster`.
    pub fn get(&self, cluster: &str) -> Option<Held> {
        let st = self.stored.read();
        let e = st.clusters.get(cluster)?;
        let password = self.ring.open(cluster, &e.sealed)?;
        Some(Held { user: e.user.clone(), password })
    }

    /// The credential for a cluster host: its own when its password macro is on the host (an
    /// override), else the default — the order Zabbix itself resolves the macro in.
    pub fn for_cluster(&self, host: &str, password_on_host: bool) -> Option<Held> {
        if password_on_host { self.get(host) } else { self.get(DEFAULT) }
    }

    /// Who set it and when, never the password.
    pub fn status(&self, cluster: &str) -> Option<(String, u64)> {
        self.stored.read().clusters.get(cluster).map(|e| (e.set_by.clone(), e.set_at))
    }

    /// Keep a whole `Authorization` header for `cluster` (an API key or a bearer token, or a
    /// header a browser built). Replaces what was there.
    pub fn set_header(&self, cluster: &str, header: &str, by: &str, now: u64) -> Result<(), String> {
        let h = header.trim();
        if h.is_empty() || h.chars().any(char::is_control) {
            return Err("the credential is empty or has control characters".into());
        }
        self.set(cluster, HEADER_USER, h, by, now)
    }

    /// The `Authorization` header for exactly this entry: `Basic` from a username and
    /// password, or the header itself when that is what was kept.
    pub fn header_for(&self, cluster: &str) -> Option<String> {
        let held = self.get(cluster)?;
        if held.user == HEADER_USER {
            return Some(held.password);
        }
        use base64::Engine as _;
        Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", held.user, held.password))))
    }

    /// `set`, the entry bound to one destination: handed out by `header_at` for that one only.
    pub fn set_bound(&self, cluster: &str, user: &str, password: &str, bound: &str, by: &str, now: u64) -> Result<(), String> {
        self.put(cluster, user, password, bound, by, now)
    }

    /// `set_header`, bound to one destination.
    pub fn set_header_bound(&self, cluster: &str, header: &str, bound: &str, by: &str, now: u64) -> Result<(), String> {
        let h = header.trim();
        if h.is_empty() || h.chars().any(char::is_control) {
            return Err("the credential is empty or has control characters".into());
        }
        self.set_bound(cluster, HEADER_USER, h, bound, by, now)
    }

    /// The header for this entry when it may go to `destination`: an entry bound to another
    /// destination gives nothing (an unbound one goes anywhere — the default, Zabbix's).
    pub fn header_at(&self, cluster: &str, destination: &str) -> Option<String> {
        let ok = self.stored.read().clusters.get(cluster).is_some_and(|e| e.bound.is_empty() || e.bound == destination);
        if ok { self.header_for(cluster) } else { None }
    }

    /// The destination an entry is bound to (empty: unbound), or `None` without an entry.
    pub fn bound_of(&self, cluster: &str) -> Option<String> {
        self.stored.read().clusters.get(cluster).map(|e| e.bound.clone())
    }

    /// Bind an existing entry to a new destination (an admin moved the cluster deliberately).
    pub fn rebind(&self, cluster: &str, destination: &str, by: &str, now: u64) -> Result<bool, String> {
        let Some(held) = self.get(cluster) else { return Ok(false) };
        self.set_bound(cluster, &held.user, &held.password, destination, by, now).map(|_| true)
    }

    /// Move an entry to another name (a cluster renamed), keeping its binding. The secret is
    /// sealed again: the name is its associated data.
    pub fn rename(&self, from: &str, to: &str) -> Result<bool, String> {
        let Some(held) = self.get(from) else { return Ok(false) };
        let (by, bound) = {
            let st = self.stored.read();
            let e = st.clusters.get(from).cloned().unwrap_or_default();
            (e.set_by, e.bound)
        };
        let at = self.stored.read().clusters.get(from).map(|e| e.set_at).unwrap_or(0);
        self.set_bound(to, &held.user, &held.password, &bound, &by, at)?;
        self.remove(from)
    }

    /// Copy one entry's credential to another name, unbound — what makes an existing entry the
    /// default (`"*"`) without anybody typing its password again. The secret is opened and sealed
    /// again under the new name (the name is its associated data); it never leaves this process.
    /// `Ok(false)` when `from` holds nothing this key opens.
    pub fn copy(&self, from: &str, to: &str, by: &str, now: u64) -> Result<bool, String> {
        let Some(held) = self.get(from) else { return Ok(false) };
        self.set(to, &held.user, &held.password, by, now).map(|_| true)
    }

    /// Entries other than the default whose secret this key opens: what could become the
    /// default. Never the secret.
    pub fn promotable(&self) -> Vec<Listed> {
        self.list().into_iter().filter(|l| l.name != DEFAULT && self.get(&l.name).is_some()).collect()
    }

    /// Forget one entry. Returns whether there was one.
    pub fn remove(&self, cluster: &str) -> Result<bool, String> {
        self.remove_marked(cluster, None)
    }

    /// Forget the default on purpose: removed, and marked as forgotten by `by` at `now`, so
    /// that only an explicit act makes one again (`default_cleared`). Returns whether there
    /// was one; the mark is kept either way.
    pub fn forget_default(&self, by: &str, now: u64) -> Result<bool, String> {
        self.remove_marked(DEFAULT, Some(Cleared { by: by.to_string(), at: now }))
    }

    /// Who forgot the default and when, while no default has been set since.
    pub fn default_cleared(&self) -> Option<Cleared> {
        self.stored.read().default_cleared.clone()
    }

    fn remove_marked(&self, cluster: &str, mark: Option<Cleared>) -> Result<bool, String> {
        if let Some(p) = self.ring.problem() {
            return Err(p);
        }
        let mut st = self.stored.write();
        let had = st.clusters.remove(cluster).is_some();
        if mark.is_some() {
            st.default_cleared = mark;
        } else if !had {
            return Ok(false);
        }
        if let Some(p) = &self.path {
            let bytes = serde_json::to_vec_pretty(&*st).map_err(|e| e.to_string())?;
            write_private(p, &bytes).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
        }
        Ok(had)
    }

    /// Every entry, by name, without its secret.
    pub fn list(&self) -> Vec<Listed> {
        self.stored.read().clusters.iter().map(|(name, e)| Listed {
            name: name.clone(),
            user: if e.user == HEADER_USER { None } else { Some(e.user.clone()) },
            set_by: e.set_by.clone(),
            set_at: e.set_at,
            bound: e.bound.clone(),
        }).collect()
    }

    /// Whether a secret of the core's own (the mail server's password, `report::mail`) can be
    /// kept sealed under this key: only where the store has a file and a working key. The
    /// desktop editions keep the store in memory under a key that dies with the process, so
    /// a password sealed there would not open after a restart — refused, with the reason.
    pub fn can_seal_own(&self) -> Result<(), String> {
        if self.path.is_none() || !self.ring.persisted() {
            return Err("this edition keeps no key for secrets at rest (the hosted server does), so a password cannot be stored here; use a mail server without authentication".into());
        }
        match self.problem() {
            Some(p) => Err(p),
            None => Ok(()),
        }
    }

    /// Seal one of the core's own secrets under this store's key, `aad` bound in.
    pub fn seal_own(&self, aad: &str, plain: &str) -> Result<String, String> {
        self.can_seal_own()?;
        if plain.is_empty() || plain.len() > MAX_PASSWORD {
            return Err(format!("the password must be 1–{MAX_PASSWORD} bytes"));
        }
        self.ring.seal(aad, plain)
    }

    /// Seal something larger than a password under the server's key (a backup's credentials
    /// blob, `backup`). Same key and sealing as `seal_own`, without its password-sized cap.
    pub(crate) fn seal_blob(&self, aad: &str, plain: &str) -> Result<String, String> {
        self.can_seal_own()?;
        self.ring.seal(aad, plain)
    }

    /// Every entry, opened: for a backup's credentials blob, and nowhere else. `bound` is the
    /// destination each is tied to (empty: unbound). Entries the key does not open are skipped.
    pub(crate) fn export(&self) -> Vec<(String, Held, String)> {
        let st = self.stored.read();
        st.clusters.iter().filter_map(|(name, e)| {
            let password = self.ring.open(name, &e.sealed)?;
            Some((name.clone(), Held { user: e.user.clone(), password }, e.bound.clone()))
        }).collect()
    }

    /// The inverse of `seal_own`; `None` when it does not open (another key, another `aad`).
    pub fn open_own(&self, aad: &str, sealed: &str) -> Option<String> {
        self.ring.open(aad, sealed)
    }

    /// Why nothing can be kept (a configured key that is too short, a key file that could not be
    /// written), or `None` when the store works.
    pub fn problem(&self) -> Option<String> {
        self.ring.problem()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("ep-cs-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn the_private_writer_sets_the_final_mode_first_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        write_private(&d.join("a.json"), b"one").unwrap();
        assert_eq!(mode(&d.join("a.json")), 0o600);
        // A mode of the file's own (the shared cluster config), whatever the umask says.
        write_atomic_mode(&d.join("b.json"), b"two", 0o660).unwrap();
        assert_eq!(mode(&d.join("b.json")), 0o660);
        assert_eq!(std::fs::read(d.join("b.json")).unwrap(), b"two");
        // A write that fails is an error and leaves nothing beside the target.
        std::fs::create_dir(d.join("c.json")).unwrap();
        assert!(write_private(&d.join("c.json"), b"x").is_err(), "a directory cannot be replaced by a file");
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".tmp")).collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn kept_encrypted_and_read_back_after_a_restart() {
        let d = dir();
        let key = "k".repeat(40);
        let s = ClusterSecrets::open_with(Some(&d), Some(&key));
        s.set("prod-es", "elastic", "hunter2", "alice", 100).unwrap();
        let raw = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!raw.contains("hunter2"), "never in plain text on disk");
        assert!(raw.contains("prod-es") && raw.contains("alice"));
        let again = ClusterSecrets::open_with(Some(&d), Some(&key));
        assert_eq!(again.get("prod-es"), Some(Held { user: "elastic".into(), password: "hunter2".into() }));
        assert_eq!(again.status("prod-es"), Some(("alice".into(), 100)));
        let wrong = ClusterSecrets::open_with(Some(&d), Some(&"x".repeat(40)));
        assert_eq!(wrong.get("prod-es"), None, "another key opens nothing");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn config_clusters_keep_passwords_and_headers_and_can_forget_them() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        s.set(&config_key("alpha"), "elastic", "pw", "admin", 5).unwrap();
        s.set_header(&config_key("beta"), "ApiKey abc==", "admin", 6).unwrap();
        s.set(DEFAULT, "ops", "default-pw", "admin", 7).unwrap();
        assert_eq!(s.header_for(&config_key("alpha")).as_deref(), Some("Basic ZWxhc3RpYzpwdw=="));
        assert_eq!(s.header_for(&config_key("beta")).as_deref(), Some("ApiKey abc=="));
        assert_eq!(s.header_for(&config_key("gamma")), None, "no fallback inside header_for");
        let raw = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!raw.contains("ApiKey abc") && !raw.contains("default-pw"), "headers are sealed like passwords");
        let listed = s.list();
        assert_eq!(listed.iter().find(|l| l.name == "cfg:beta").unwrap().user, None, "a header entry lists no username");
        assert_eq!(listed.iter().find(|l| l.name == "cfg:alpha").unwrap().user.as_deref(), Some("elastic"));
        assert!(s.set_header("cfg:x", "  ", "a", 1).is_err());
        assert_eq!(s.remove(&config_key("alpha")), Ok(true));
        assert_eq!(s.remove(&config_key("alpha")), Ok(false));
        let again = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        assert_eq!(again.header_for(&config_key("alpha")), None, "the removal was written");
        assert_eq!(again.header_for(&config_key("beta")).as_deref(), Some("ApiKey abc=="));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_bound_entry_goes_to_its_destination_only_and_moves_with_a_rename() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        s.set_bound("cfg:a", "u", "p", "https://a:9200||auto", "admin", 1).unwrap();
        assert!(s.header_at("cfg:a", "https://a:9200||auto").is_some());
        assert_eq!(s.header_at("cfg:a", "https://evil:9200||auto"), None, "not to another address");
        s.set(DEFAULT, "d", "dp", "admin", 1).unwrap();
        assert!(s.header_at(DEFAULT, "anywhere").is_some(), "the default is not bound");
        assert_eq!(s.rename("cfg:a", "cfg:b"), Ok(true));
        assert_eq!(s.header_for("cfg:a"), None);
        assert_eq!(s.bound_of("cfg:b").as_deref(), Some("https://a:9200||auto"), "the binding moved with it");
        assert_eq!(s.rebind("cfg:b", "https://a2:9200||auto", "admin", 2), Ok(true));
        assert!(s.header_at("cfg:b", "https://a2:9200||auto").is_some());
        let again = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        assert_eq!(again.header_at("cfg:b", "https://a:9200||auto"), None, "the binding is kept on disk");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn an_entry_copied_to_the_default_is_unbound_and_listed_as_promotable_before() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        s.set("Local-ES-Cluster", "zabbix", "zbx-pw", "alice", 1).unwrap();
        s.set_header_bound("cfg:alpha", "ApiKey abc==", "https://a:9200||auto", "admin", 2).unwrap();
        let names: Vec<String> = s.promotable().into_iter().map(|l| l.name).collect();
        assert_eq!(names, vec!["Local-ES-Cluster".to_string(), "cfg:alpha".to_string()]);
        assert_eq!(s.copy("nothing-here", DEFAULT, "bob", 3), Ok(false));
        assert_eq!(s.copy("Local-ES-Cluster", DEFAULT, "bob", 3), Ok(true));
        assert_eq!(s.get(DEFAULT), Some(Held { user: "zabbix".into(), password: "zbx-pw".into() }));
        assert_eq!(s.bound_of(DEFAULT).as_deref(), Some(""), "the default is bound to nothing");
        assert_eq!(s.status(DEFAULT), Some(("bob".into(), 3)));
        assert!(s.get("Local-ES-Cluster").is_some(), "the source stays where it was");
        assert!(s.promotable().iter().all(|l| l.name != DEFAULT));
        // A header entry stays a header, and its binding does not come along.
        s.copy("cfg:alpha", DEFAULT, "bob", 4).unwrap();
        assert_eq!(s.header_at(DEFAULT, "https://elsewhere:9200||auto").as_deref(), Some("ApiKey abc=="));
        let raw = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!raw.contains("zbx-pw") && !raw.contains("ApiKey abc"));
        // A key that opens nothing offers nothing.
        let wrong = ClusterSecrets::open_with(Some(&d), Some(&"x".repeat(40)));
        assert!(wrong.promotable().is_empty());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_forgotten_default_is_marked_until_a_default_is_set_again_and_the_mark_survives_a_restart() {
        let d = dir();
        let key = "k".repeat(40);
        let s = ClusterSecrets::open_with(Some(&d), Some(&key));
        assert_eq!(s.default_cleared(), None);
        s.set(DEFAULT, "fleet", "pw", "admin", 1).unwrap();
        assert_eq!(s.forget_default("alice", 5), Ok(true));
        assert_eq!(s.default_cleared(), Some(Cleared { by: "alice".into(), at: 5 }));
        assert_eq!(s.forget_default("bob", 6), Ok(false), "nothing left to forget; the mark is renewed");
        let again = ClusterSecrets::open_with(Some(&d), Some(&key));
        assert_eq!(again.default_cleared(), Some(Cleared { by: "bob".into(), at: 6 }), "kept on disk");
        assert_eq!(again.remove("cfg:x"), Ok(false));
        again.set("cfg:x", "u", "p", "admin", 7).unwrap();
        assert!(again.default_cleared().is_some(), "a cluster's own does not lift it");
        again.copy("cfg:x", DEFAULT, "carol", 8).unwrap();
        assert_eq!(again.default_cleared(), None, "an explicit default lifts it");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn without_a_configured_key_one_is_made_beside_it_once() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), None);
        s.set("*", "elastic", "def", "bob", 1).unwrap();
        assert!(d.join(KEY_FILE).exists());
        assert_eq!(ClusterSecrets::open_with(Some(&d), None).get("*").map(|h| h.password), Some("def".into()));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn an_override_is_the_host_s_own_and_the_rest_take_the_default() {
        let s = ClusterSecrets::in_memory();
        s.set("*", "svc", "default-pw", "a", 1).unwrap();
        s.set("prod-es", "elastic", "own-pw", "a", 1).unwrap();
        assert_eq!(s.for_cluster("prod-es", true).unwrap().password, "own-pw");
        assert_eq!(s.for_cluster("other-es", false).unwrap().password, "default-pw");
        assert_eq!(s.for_cluster("other-es", true), None, "an override the core was never given is not replaced by the default");
    }

    #[test]
    fn a_short_key_is_refused_and_nothing_is_kept() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some("short"));
        assert!(s.set("prod-es", "e", "p", "a", 1).is_err());
        assert!(!d.join(FILE).exists());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn bad_names_and_sizes_are_refused_and_debug_hides_the_password() {
        let s = ClusterSecrets::in_memory();
        assert!(s.set("", "e", "p", "a", 1).is_err());
        assert!(s.set("a\nb", "e", "p", "a", 1).is_err());
        assert!(s.set("ok", "e", "", "a", 1).is_err());
        assert!(s.set("ok", "e", &"p".repeat(MAX_PASSWORD + 1), "a", 1).is_err());
        let h = Held { user: "u".into(), password: "secret!".into() };
        assert!(!format!("{h:?}").contains("secret!"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_0600_from_the_moment_it_exists() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir();
        // A permissive umask would have made the old write-then-chmod readable in between.
        let tmp = temp_name(&d.join(FILE));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let f = opts.open(&tmp).unwrap();
        assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600, "0600 before anything is written");
        drop(f);
        std::fs::remove_file(&tmp).unwrap();
        write_private(&d.join(FILE), b"x").unwrap();
        assert_eq!(std::fs::metadata(d.join(FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(std::fs::read_dir(&d).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp")), "no temp file left behind");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn two_writers_never_share_a_temp_name() {
        let d = dir();
        let target = d.join(FILE);
        let names: std::collections::HashSet<PathBuf> = (0..64).map(|_| temp_name(&target)).collect();
        assert_eq!(names.len(), 64);
        let handles: Vec<_> = (0..8).map(|i| {
            let t = target.clone();
            std::thread::spawn(move || {
                for _ in 0..20 {
                    write_private(&t, format!("writer {i}").as_bytes()).unwrap();
                }
            })
        }).collect();
        for h in handles {
            h.join().expect("a writer collided");
        }
        assert!(std::fs::read_to_string(&target).unwrap().starts_with("writer "));
        assert!(std::fs::read_dir(&d).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn own_secrets_need_a_kept_key() {
        let mem = ClusterSecrets::in_memory();
        assert!(mem.seal_own("mail.json:password", "pw").unwrap_err().contains("cannot be stored"), "desktop: refused, with the reason");
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        let sealed = s.seal_own("mail.json:password", "hunter2").unwrap();
        assert!(!sealed.contains("hunter2"));
        let again = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        assert_eq!(again.open_own("mail.json:password", &sealed).as_deref(), Some("hunter2"), "opens after a restart");
        assert_eq!(again.open_own("other", &sealed), None, "bound to its name");
        assert!(ClusterSecrets::open_with(Some(&d), Some("short")).seal_own("a", "b").is_err(), "a broken key keeps nothing");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn key_text_hex_or_long_string() {
        assert_eq!(key_from(&"ab".repeat(32)).unwrap(), [0xab; 32]);
        assert!(key_from(&"z".repeat(32)).is_ok());
        assert!(key_from("too short").is_err());
    }

    #[test]
    fn a_rotation_keeps_both_keys_until_it_finishes_and_then_only_the_new_one() {
        let d = dir();
        let kf = d.join("keydir").join("cluster_secret.key");
        std::fs::create_dir_all(kf.parent().unwrap()).unwrap();
        let s = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        assert!(kf.exists(), "a configured key file that is missing is made");
        assert!(!d.join(KEY_FILE).exists(), "and nothing beside the data");
        s.set("prod-es", "elastic", "hunter2", "alice", 1).unwrap();
        let own = s.seal_own("mail.json:password:x", "mailpw").unwrap();
        let old_id = s.ring().current_id();
        assert_eq!(crate::crypto::sealed_key_id(&own), Some(old_id.as_str()), "sealed values name their key");
        let new_id = s.ring().begin_rotation().unwrap();
        assert_ne!(new_id, old_id);
        assert_eq!(keys_from(&std::fs::read_to_string(&kf).unwrap()).unwrap().len(), 2, "both keys on disk while it runs");
        // Half way: another process opening the store sees both and opens everything.
        let other = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        assert_eq!(other.get("prod-es").unwrap().password, "hunter2");
        assert_eq!(s.reseal_entries().unwrap(), (1, 0));
        assert!(std::fs::read_to_string(d.join(FILE)).unwrap().contains(&format!("enc:v1:kid:{new_id}:")));
        let own2 = s.ring().reseal("mail.json:password:x", &own).unwrap().unwrap();
        assert_eq!(s.ring().finish().unwrap(), vec![old_id.clone()]);
        assert_eq!(keys_from(&std::fs::read_to_string(&kf).unwrap()).unwrap().len(), 1, "the old key is gone from the file");
        let again = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        assert_eq!(again.get("prod-es").unwrap().password, "hunter2");
        assert_eq!(again.open_own("mail.json:password:x", &own2).as_deref(), Some("mailpw"));
        assert_eq!(again.open_own("mail.json:password:x", &own), None, "what was not sealed again no longer opens");
        // The worker re-reads the key file and opens what the core sealed since.
        other.reload();
        assert_eq!(other.get("prod-es").unwrap().password, "hunter2");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_password_saved_during_a_rotation_is_sealed_under_the_key_that_stays() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = dir();
        let kf = d.join("keydir").join("cluster_secret.key");
        std::fs::create_dir_all(kf.parent().unwrap()).unwrap();
        let s = std::sync::Arc::new(ClusterSecrets::open_from(Some(&d), None, Some(&kf)));
        s.set("a", "elastic", "before", "x", 1).unwrap();
        let old_id = s.ring().current_id();
        let begun = std::sync::Arc::new(AtomicBool::new(false));
        let put_done = std::sync::Arc::new(AtomicBool::new(false));
        let rot = {
            let (s, begun, put_done) = (s.clone(), begun.clone(), put_done.clone());
            std::thread::spawn(move || {
                let ring = s.ring();
                let _r = ring.rotation().unwrap();
                let new_id = ring.begin_rotation().unwrap();
                begun.store(true, Ordering::SeqCst);
                // The save on the other thread is under way now; it must wait for this rotation.
                std::thread::sleep(std::time::Duration::from_millis(300));
                assert!(!put_done.load(Ordering::SeqCst), "a save went through in the middle of a rotation");
                // A second rotation is refused while this one runs.
                let s2 = s.clone();
                let second = std::thread::spawn(move || s2.ring().rotation().err()).join().unwrap();
                assert!(second.is_some_and(|e| e.contains("already running")));
                s.reseal_entries().unwrap();
                ring.finish().unwrap();
                new_id
            })
        };
        while !begun.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        s.set("b", "elastic", "during", "y", 2).unwrap();
        put_done.store(true, Ordering::SeqCst);
        let new_id = rot.join().unwrap();
        assert!(s.ring().older_ids().is_empty(), "the old key is gone");
        let st = std::fs::read_to_string(d.join(FILE)).unwrap();
        assert!(!st.contains(&format!("enc:v1:kid:{old_id}:")), "nothing left under the retired key: {st}");
        // Both open after a restart, with the new key alone.
        let again = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        assert_eq!(again.ring().current_id(), new_id);
        assert_eq!(again.get("a").unwrap().password, "before");
        assert_eq!(again.get("b").unwrap().password, "during");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn the_key_beside_the_data_is_retired_once_a_key_file_is_configured() {
        let d = dir();
        let old = ClusterSecrets::open_with(Some(&d), None);
        assert!(old.ring().beside_data());
        old.set("*", "elastic", "def", "bob", 1).unwrap();
        let kf = d.join("..").join(format!("ep-key-{}", rand::random::<u32>()));
        let s = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        assert!(!s.ring().beside_data());
        assert_eq!(s.get("*").unwrap().password, "def", "the retired key still opens what it sealed");
        assert_eq!(s.ring().status()["migrating"], true);
        s.reseal_entries().unwrap();
        s.ring().finish().unwrap();
        assert!(!d.join(KEY_FILE).exists(), "deleted after everything was sealed again");
        assert_eq!(ClusterSecrets::open_from(Some(&d), None, Some(&kf)).get("*").unwrap().password, "def");
        std::fs::remove_file(&kf).ok();
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_configured_key_file_that_cannot_be_used_is_an_error_never_a_fall_back() {
        let d = dir();
        // Present but empty.
        let kf = d.join("empty.key");
        std::fs::write(&kf, "\n").unwrap();
        let s = ClusterSecrets::open_from(Some(&d), None, Some(&kf));
        let p = s.ring().problem().expect("an empty key file is an error");
        assert!(p.contains("ELASTICPRO_CLUSTER_SECRET_KEY_FILE") && p.contains("empty.key"), "{p}");
        assert!(s.sealer().is_none() && s.can_seal_own().is_err() && s.set("a", "u", "p", "x", 1).is_err(), "nothing is sealed");
        assert!(!d.join(KEY_FILE).exists(), "and no key is made beside the data");
        // Present but not readable as a file (a directory stands in for a broken mount).
        let not_file = d.join("dir.key");
        std::fs::create_dir_all(&not_file).unwrap();
        let p = ClusterSecrets::open_from(Some(&d), None, Some(&not_file)).ring().problem().expect("unreadable is an error");
        assert!(p.contains("cannot be read") && p.contains("dir.key"), "{p}");
        // Its directory missing: the key volume is not mounted.
        let p = ClusterSecrets::open_from(Some(&d), None, Some(&d.join("nope").join("k"))).ring().problem().expect("no directory is an error");
        assert!(p.contains("does not exist"), "{p}");
        assert!(!d.join(KEY_FILE).exists());
        // Missing, while secrets sealed under another key are kept: refused, and no key is left made.
        let kd = d.join("keys");
        std::fs::create_dir_all(&kd).unwrap();
        let first = ClusterSecrets::open_from(Some(&d), None, Some(&kd.join("k1")));
        assert!(first.ring().problem().is_none());
        first.set("prod", "elastic", "pw", "x", 1).unwrap();
        std::fs::remove_file(kd.join("k1")).unwrap();
        let lost = ClusterSecrets::open_from(Some(&d), None, Some(&kd.join("k1")));
        let p = lost.ring().problem().expect("a vanished key file is not a new one");
        assert!(p.contains("missing"), "{p}");
        assert!(!kd.join("k1").exists(), "the key made in error is removed again");
        // Unset: the documented fall-back beside the data still works.
        assert!(ClusterSecrets::open_from(Some(&dir()), None, None).ring().problem().is_none());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_key_from_the_environment_cannot_be_rotated_from_here() {
        let d = dir();
        let s = ClusterSecrets::open_with(Some(&d), Some(&"k".repeat(40)));
        assert!(s.ring().begin_rotation().unwrap_err().contains("ELASTICPRO_CLUSTER_SECRET_KEY_FILE"));
        assert_eq!(s.ring().status()["rotatable"], false);
        assert!(ClusterSecrets::in_memory().ring().begin_rotation().is_err());
        std::fs::remove_dir_all(d).ok();
    }
}

