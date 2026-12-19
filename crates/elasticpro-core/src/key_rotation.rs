//! Sealing every secret the core keeps again under the current key: `SECRET_KEY_ROTATE` (an
//! administrator's, audited), and the same re-seal at start when the key ring still holds an
//! older key (a rotation that stopped half way, or the key beside the data being retired once
//! `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` is set). See `cluster_secrets.rs`, "Key ring and rotation".
//!
//! Order and safety: the key file names the new key first and keeps the old one until every
//! store below has been written; any store that fails stops the run with the old key still in
//! the file and in the ring, so everything still opens and a later run (or the next start)
//! finishes the job. A secret no key opens is left as it is and counted.
//!
//! Concurrency: a rotation holds the key ring's rotation lock exclusively from its first step
//! to its last (`KeyRing::rotation`; a second rotation is refused), and the backup lock, so no
//! backup is made or restored meanwhile. Everything else that seals a value and stores it holds
//! the same lock shared (`KeyRing::sealing`), so it either finishes before the rotation starts
//! — and the rotation seals it again — or starts after it, under the new key. Before the older
//! keys are dropped, every store that keeps a sealed value (and any copy beside it, and the
//! backups) is read again: if one still holds a well-formed value under a key being retired,
//! the older keys are kept and the rotation reports it. Nothing else is read, so words a person
//! typed (a login name in the activity log) cannot keep an old key in use.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::auth::Caller;
use crate::bridge::Core;

impl Core {
    /// Seal every kept secret again under the current key, then (all of it written) drop the
    /// older keys. Returns what was done per store. Only inside a rotation (`KeyRing::rotation`
    /// held on this thread).
    pub fn reseal_all_secrets(&self) -> Result<Value, String> {
        let ring = self.cluster_secrets.ring();
        if !ring.in_rotation() {
            return Err("sealing everything again needs the rotation lock".into());
        }
        let mut report = serde_json::Map::new();
        let step = |name: &str, r: Result<Value, String>, report: &mut serde_json::Map<String, Value>| -> Result<(), String> {
            match r {
                Ok(v) => { report.insert(name.into(), v); Ok(()) }
                Err(e) => Err(format!("{name}: {e}")),
            }
        };
        // 1. the cluster credentials
        step("clusterSecrets", self.cluster_secrets.reseal_entries().map(|(d, x)| json!({ "sealedAgain": d, "unopenable": x })), &mut report)?;
        // 2. the mail server's password
        step("mail", (|| {
            // Under the settings lock, as a save takes it (after the rotation lock).
            let _g = self.reports.settings_lock.lock();
            let mut f: crate::report::mail::MailFile = self.reports.read_json(crate::report::mail::FILE);
            let (Some(sealed), Some(dest)) = (f.password.clone(), f.password_for.clone()) else { return Ok(json!(0)) };
            if !ring.needs_reseal(&sealed) {
                return Ok(json!(0));
            }
            match ring.reseal(&crate::report::mail::seal_aad(&dest), &sealed) {
                None => Ok(json!("unopenable")),
                Some(r) => {
                    f.password = Some(r?);
                    self.reports.write_json(crate::report::mail::FILE, &f)?;
                    Ok(json!(1))
                }
            }
        })(), &mut report)?;
        // 3. the history store's credential
        step("historyStore", self.history_store.reseal_secret(&ring).map(|b| json!(u8::from(b))), &mut report)?;
        // 4. the Zabbix link: its token and pairing secret are written sealed under the current key
        step("zabbixLink", self.zbx_link.reseal().map(|b| json!(u8::from(b))), &mut report)?;
        // 5. uploaded jump-host keys
        step("jumpHostKeys", self.keys.reseal().map(|n| json!(n)), &mut report)?;
        // 6. the worker's shared token
        step("workerToken", self.data_dir().map(|d| crate::worker::reseal_token(d, &ring).map(|b| json!(u8::from(b))))
            .unwrap_or(Ok(json!(0))), &mut report)?;
        // 7. kept backups sealed under the server key
        step("backups", (|| {
            let Some(dir) = self.backup.dir() else { return Ok(json!(0)) };
            let mut n = 0;
            // A backup that cannot be read stops the run: it may be under the older key.
            let entries = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!(0)),
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            };
            for e in entries {
                let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
                let p = e.path();
                if !p.file_name().and_then(|f| f.to_str()).is_some_and(|f| f.ends_with(crate::backup::EXT)) {
                    continue;
                }
                let text = match std::fs::read_to_string(&p) {
                    Ok(t) => t,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("{}: {e}", p.display())),
                };
                let needs = |s: &str| ring.needs_reseal(s);
                let reseal = |aad: &str, s: &str| ring.reseal(aad, s);
                if let Some(new) = crate::backup::reseal_server_credentials(&text, &needs, &reseal)? {
                    crate::cluster_secrets::write_private(&p, new.as_bytes()).map_err(|e| format!("{}: {e}", p.display()))?;
                    n += 1;
                }
            }
            Ok(json!(n))
        })(), &mut report)?;
        // 8. nothing may still name a key about to be dropped
        let older = ring.older_ids();
        if !older.is_empty() {
            let export = std::env::var(crate::backup::core::EXPORT_DIR_ENV).ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from);
            let still = files_naming_keys(self.data_dir(), self.backup.dir(), export.as_deref(), &older)
                .map_err(|e| format!("could not read every file to check that none still needs the older key ({e}); the older key is kept, \
                                      so everything still opens — fix the cause and rotate again"))?;
            if !still.is_empty() {
                return Err(format!("{} file(s) still hold a value sealed under a key being retired, or under no named key ({}); the older key is kept, so everything \
                                    still opens. A copy of a store kept beside it by hand (cluster-secrets.json.bak) or in the backup \
                                    directory keeps the old key in use: move it out (to BACKUP_EXPORT_DIR, or off the host with the old \
                                    key), then rotate again",
                                   still.len(), still.iter().take(5).cloned().collect::<Vec<_>>().join(", ")));
            }
        }
        let retired = ring.finish()?;
        report.insert("retiredKeyIds".into(), json!(retired));
        report.insert("keyId".into(), json!(ring.current_id()));
        Ok(Value::Object(report))
    }

    /// At start (core role only): finish a migration or a rotation that stopped half way.
    pub fn reseal_at_start(&self) {
        let ring = self.cluster_secrets.ring();
        if ring.older_ids().is_empty() || ring.problem().is_some() {
            return;
        }
        // At start nothing else holds these; should something, the next start tries again.
        let Ok(_backups) = self.backup.busy.try_lock() else { return };
        let Ok(_rotation) = ring.rotation() else { return };
        match self.reseal_all_secrets() {
            Ok(r) => {
                tracing::warn!(target: "audit", result = %r, "cluster secrets: every secret sealed again under the configured key");
                let mut ev = crate::activity::ActivityEvent::system("secret_key_migrated", self.edition(), None, None, None,
                    "every kept secret sealed again under the current key; older keys retired".into());
                ev.detail = Some(r);
                self.record_system_event(ev);
            }
            Err(e) => tracing::warn!(target: "audit", error = %e, "cluster secrets: sealing again under the configured key stopped; the older key is kept and the next start tries again"),
        }
    }

    /// `SECRET_KEY_ROTATE` and `SECRET_KEY_STATUS` (admin; the gate checked the role).
    pub(crate) async fn secret_key_msg(self: &Arc<Self>, t: &str, caller: Option<&Caller>) -> Value {
        let ring = self.cluster_secrets.ring();
        if t == "SECRET_KEY_STATUS" {
            return json!({ "ok": true, "key": ring.status() });
        }
        if caller.is_some_and(Caller::limited) {
            return json!({ "ok": false, "kind": "forbidden", "message": "an administrator limited to some clusters cannot rotate the server's key" });
        }
        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
        // No backup is made or restored while the keys change (its credentials are sealed).
        let Ok(_backups) = self.backup.busy.try_lock() else {
            return json!({ "ok": false, "kind": "busy", "key": ring.status(),
                           "message": "a backup, a restore or another key rotation is running; rotate the key when it has finished" });
        };
        let me = self.clone();
        let out = tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let ring = me.cluster_secrets.ring();
            // One rotation at a time, and nothing sealed and stored meanwhile but by it.
            let _rotation = ring.rotation()?;
            let new_id = ring.begin_rotation()?;
            tracing::warn!(target: "audit", user = %by, key_id = %new_id, "cluster secrets: key rotation begun");
            me.reseal_all_secrets()
        }).await.map_err(|e| e.to_string()).and_then(|r| r);
        match out {
            Ok(r) => json!({ "ok": true, "result": r, "key": ring.status(),
                             "note": "Every secret is sealed under the new key. Backups exported before now still need the old key: keep it with them, or make new ones." }),
            Err(e) => json!({ "ok": false, "kind": "key_rotation_failed", "key": ring.status(),
                              "message": format!("the key was not fully rotated: {e}. The old key is still in the key file, so everything still opens; fix the cause and rotate again") }),
        }
    }
}

/// The stores under the data directory that keep a value sealed under the server's key — the
/// cluster credentials, the mail and history store passwords, the Zabbix link, the worker
/// token — besides the uploaded keys (`vault_files::KEYS_DIR`) and the backups.
pub const SEALED_STORES: &[&str] = &[
    crate::cluster_secrets::FILE, crate::report::mail::FILE, crate::history_store::FILE,
    crate::zbx_link::LINK_FILE, crate::worker::TOKEN_FILE,
];

/// The files a value sealed under the server's key can be in: each of `SEALED_STORES` and any
/// copy beside it (a name that begins with the store's, `cluster-secrets.json.bak`), every
/// uploaded key, and everything in the backup directory; `skip` and what is under it left out.
/// Nothing else is read — not the activity log, notes or anything else a person's words reach —
/// so text that only looks sealed cannot keep an older key in use.
pub fn sealed_store_files(data: Option<&Path>, backups: Option<&Path>, skip: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let skipped = |p: &Path| skip.is_some_and(|s| p.starts_with(s));
    let mut files = vec![];
    if let Some(d) = data {
        for store in SEALED_STORES {
            let at = d.join(store);
            let (Some(dir), Some(base)) = (at.parent(), at.file_name().and_then(|b| b.to_str())) else { continue };
            let entries = match std::fs::read_dir(dir) {
                Ok(rd) => rd,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            };
            for e in entries {
                let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
                let p = e.path();
                if e.file_name().to_str().is_some_and(|n| n.starts_with(base)) && !skipped(&p) {
                    match e.file_type() {
                        Ok(t) if t.is_file() => files.push(p),
                        Ok(_) => {}
                        Err(err) if gone(&err) => {}
                        Err(err) => return Err(format!("{}: {err}", p.display())),
                    }
                }
            }
        }
    }
    let mut stack: Vec<PathBuf> = data.map(|d| d.join(crate::vault_files::KEYS_DIR)).into_iter().chain(backups.map(Path::to_path_buf)).collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(d) = stack.pop() {
        if skipped(&d) || !seen.insert(d.clone()) {
            continue;
        }
        let entries = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(format!("{}: {e}", d.display())),
        };
        for e in entries {
            let e = e.map_err(|e| format!("{}: {e}", d.display()))?;
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() && !skipped(&p) => files.push(p),
                Ok(_) => {}
                Err(err) if gone(&err) => {}
                Err(err) => return Err(format!("{}: {err}", p.display())),
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Of `sealed_store_files`, those that hold a well-formed sealed value (`crypto::sealed_values_in`)
/// naming one of `kids`, or — when `kids` is not empty — one sealed before key ids, which may be
/// under any of them (no key id says which, and opening it needs the store's own binding). In a
/// backup — a `.epbak` file in the backup directory with the format's marker (`format:
/// elasticpro-backup`) and a `sections` object — only its `credentials` are looked at, none when
/// it has none: the rest is what was backed up, and nothing there is sealed under this key.
/// Every other file there is read whole, a JSON object of another shape included.
/// Anything that cannot be listed or read, other than a file that went away meanwhile, is an
/// error naming it: what was not read may still need an older key.
pub fn files_naming_keys(data: Option<&Path>, backups: Option<&Path>, skip: Option<&Path>, kids: &[String]) -> Result<Vec<String>, String> {
    if kids.is_empty() {
        return Ok(vec![]);
    }
    let mut found = vec![];
    for p in sealed_store_files(data, backups, skip)? {
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        // A backup — in the backup directory, its name ending `.epbak`, and the format's own
        // marker and sections in it: its credentials only, nothing when it has none. Anything
        // else there (a copy of a store, a renamed backup) is read whole.
        let is_backup_file = backups.is_some_and(|b| p.starts_with(b))
            && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(crate::backup::EXT));
        let credentials = is_backup_file.then(|| serde_json::from_slice::<Value>(&bytes).ok()).flatten()
            .filter(|v| v.get("format").and_then(Value::as_str) == Some(crate::backup::FORMAT) && v.get("sections").is_some_and(Value::is_object))
            .map(|v| v.get("credentials").map(Value::to_string).unwrap_or_default());
        let text = credentials.as_ref().map_or(bytes.as_slice(), |c| c.as_bytes());
        if crate::crypto::sealed_values_in(text).iter().any(|kid| kid.as_ref().is_none_or(|k| kids.contains(k))) {
            found.push(p.display().to_string());
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{key_id, seal_with_key, seal_with_kid};

    fn fresh(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ep-kidscan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["keys", "worker", "backups/export"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        d
    }

    #[test]
    fn a_store_still_holding_a_value_under_a_retired_key_is_found() {
        let d = fresh("stores");
        let (old, cur) = ([7u8; 32], [9u8; 32]);
        let kids = vec![key_id(&old)];
        let under = |k: &[u8; 32]| seal_with_kid("pw", k, "aad").unwrap();
        let scan = |kids: &[String]| files_naming_keys(Some(&d), Some(&d.join("backups")), Some(&d.join("backups/export")), kids).unwrap();
        let name = |p: PathBuf| p.display().to_string();

        std::fs::write(d.join("cluster-secrets.json"), format!(r#"{{"a":{{"sealed":"{}"}}}}"#, under(&cur))).unwrap();
        std::fs::write(d.join("keys").join("jump1"), under(&old)).unwrap();
        std::fs::write(d.join("backups/export").join("x.epbak"), under(&old)).unwrap();
        assert_eq!(scan(&kids), vec![name(d.join("keys").join("jump1"))], "the export copy is meant to keep the old key");
        assert!(scan(&[key_id(&[1u8; 32])]).is_empty(), "no store names that key");
        assert!(scan(&[]).is_empty(), "no older key, nothing to keep");

        // A copy of a store beside it is a store; a file of another name is not read at all.
        std::fs::write(d.join("cluster-secrets.json.bak"), under(&old)).unwrap();
        std::fs::write(d.join("elsewhere.json"), under(&old)).unwrap();
        assert_eq!(scan(&kids), vec![name(d.join("cluster-secrets.json.bak")), name(d.join("keys").join("jump1"))]);
        // Text that only begins like a sealed value is not one.
        std::fs::write(d.join("zabbix-link.json"), format!(r#"{{"apiToken":"enc:v1:kid:{}:n:c","x":"enc:v1:key:"}}"#, kids[0])).unwrap();
        assert_eq!(scan(&kids).len(), 2);
        // A value sealed before key ids may be under any older key: it keeps them.
        std::fs::write(d.join("mail.json"), format!(r#"{{"password":"{}"}}"#, seal_with_key("pw", &cur, "aad").unwrap())).unwrap();
        std::fs::write(d.join("worker").join("token"), under(&old)).unwrap();
        assert_eq!(scan(&kids), vec![name(d.join("cluster-secrets.json.bak")), name(d.join("keys").join("jump1")),
                                     name(d.join("mail.json")), name(d.join("worker").join("token"))]);

        // A backup: only its credentials count, not what it carries.
        let backup = d.join("backups").join("elasticpro-backup-1.epbak");
        let note = seal_with_key("note", &old, "x").unwrap();
        let doc = |sealed: &str| json!({ "format": crate::backup::FORMAT, "formatVersion": 1, "sections": { "notes": note },
                                         "credentials": { "scheme": "server", "sealed": sealed } }).to_string();
        std::fs::write(&backup, doc(&under(&cur))).unwrap();
        assert!(!scan(&kids).contains(&name(backup.clone())), "sealed text in a backed-up note is not the backup's credential");
        std::fs::write(&backup, json!({ "format": crate::backup::FORMAT, "sections": { "notes": note } }).to_string()).unwrap();
        assert!(!scan(&kids).contains(&name(backup.clone())), "a backup made without credentials: nothing in it is sealed under this key");
        std::fs::write(&backup, doc(&under(&old))).unwrap();
        assert!(scan(&kids).contains(&name(backup.clone())));
        std::fs::write(&backup, doc(&under(&cur))).unwrap();
        // Anything else in the backup directory is read whole.
        std::fs::write(d.join("backups").join("copy.bin"), under(&old)).unwrap();
        assert!(scan(&kids).contains(&name(d.join("backups").join("copy.bin"))));
        // 0.3.113 review: a copy of a store moved into the backup directory is a JSON object
        // too, but not a backup: it is read whole and keeps the old key. So is one named like a
        // backup, and a backup's text under another name.
        let secrets_copy = format!(r#"{{"cfg:a":{{"user":"u","sealed":"{}","bound":""}}}}"#, under(&old));
        for (file, text) in [("cluster-secrets.json", secrets_copy.clone()), ("cluster-secrets.epbak", secrets_copy.clone()),
                             ("no-marker.epbak", json!({ "sections": {}, "x": under(&old) }).to_string()),
                             // read whole: its note, sealed before key ids, now counts
                             ("elasticpro-backup-2.epbak.bak", doc(&under(&cur)))] {
            let p = d.join("backups").join(file);
            std::fs::write(&p, text).unwrap();
            assert!(scan(&kids).contains(&name(p.clone())), "{file} in the backup directory keeps the old key");
        }

        // What cannot be read is an error that names it, never "nothing found".
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("keys").join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // root reads anything; the check only means something for another user.
            if std::fs::read_dir(&locked).is_err() {
                let e = files_naming_keys(Some(&d), Some(&d.join("backups")), None, &kids).unwrap_err();
                assert!(e.contains("locked"), "{e}");
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// 0.3.113 review: words a person typed cannot keep an old key in use. The activity log, its
    /// rotated copies and its link file are never read, whatever they say.
    #[test]
    fn a_login_name_that_looks_sealed_in_the_activity_log_keeps_no_key() {
        let d = fresh("activity");
        let old = [7u8; 32];
        let kids = vec![key_id(&old)];
        let forged = seal_with_kid("x", &old, "y").unwrap();
        let line = |n: &str| format!("{}\n", json!({ "user": { "name": n }, "event": { "action": "login" } }));
        for f in ["activity.jsonl", "activity.jsonl.1", "activity.jsonl.link"] {
            std::fs::write(d.join(f), line("enc:v1:key:") + &line(&forged) + &line("enc:v1:key:AAAAAAAAAAAAAAAA:AAAAAAAAAAAAAAAAAAAAAA")).unwrap();
        }
        assert!(files_naming_keys(Some(&d), Some(&d.join("backups")), None, &kids).unwrap().is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn only_a_well_formed_sealed_value_counts() {
        let k = [3u8; 32];
        let id = key_id(&k);
        let kid = seal_with_kid("secret", &k, "a").unwrap();
        let legacy = seal_with_key("secret", &k, "a").unwrap();
        assert_eq!(crate::crypto::sealed_values_in(format!(r#"{{"a":"{kid}","b":"{legacy}"}}"#).as_bytes()), vec![Some(id.clone()), None]);
        for not in ["enc:v1:key:", "enc:v1:key:bm9uY2U=:Y3Q=", "enc:v1:key:AAAAAAAAAAAAAAAA:", "enc:v1:key:AAAAAAAAAAAA:AAAAAAAAAAAAAAAAAAAAAA",
                    "enc:v1:key:AAAAAAAAAAAAAAAA:AAAA", "enc:v1:kid:XYZ:AAAAAAAAAAAAAAAA:AAAAAAAAAAAAAAAAAAAAAA",
                    "enc:v1:kid:abcdef0:AAAAAAAAAAAAAAAA:AAAAAAAAAAAAAAAAAAAAAA", "enc:v1:kid:ABCDEF01:AAAAAAAAAAAAAAAA:AAAAAAAAAAAAAAAAAAAAAA"] {
            assert!(crate::crypto::sealed_values_in(not.as_bytes()).is_empty(), "{not}");
        }
        // At the very end of the text, and after a false start.
        assert_eq!(crate::crypto::sealed_values_in(format!("enc:v1:key:{legacy}").as_bytes()), vec![None]);
    }
}
