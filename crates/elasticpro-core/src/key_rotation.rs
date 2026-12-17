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
//! keys are dropped, every file that may hold a sealed value is read again: if any still names
//! a key being retired, the older keys are kept and the rotation reports it.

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
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if !p.file_name().and_then(|f| f.to_str()).is_some_and(|f| f.ends_with(crate::backup::EXT)) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&p) else { continue };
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
            let export = std::env::var(crate::backup::core::EXPORT_DIR_ENV).ok().filter(|v| !v.trim().is_empty()).map(std::path::PathBuf::from);
            let dirs: Vec<&std::path::Path> = self.data_dir().into_iter().chain(self.backup.dir()).collect();
            let still = files_naming_keys(&dirs, export.as_deref(), &older);
            if !still.is_empty() {
                return Err(format!("{} file(s) still hold a value sealed under a key being retired ({}); the older key is kept, so everything \
                                    still opens. A copy kept by hand (a .bak, an old backup) keeps the old key in use: move it out of the \
                                    data and backup directories (to BACKUP_EXPORT_DIR, or off the host with the old key), then rotate again",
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

/// Files under `dirs` (recursively; `skip` and what is under it left out) that hold a value
/// sealed under one of `kids` (`enc:v1:kid:<id>:`). Read whole; files over 64 MiB that are not
/// backups are skipped (reports and exports, which hold no sealed value).
pub fn files_naming_keys(dirs: &[&std::path::Path], skip: Option<&std::path::Path>, kids: &[String]) -> Vec<String> {
    let needles: Vec<Vec<u8>> = kids.iter().map(|k| format!("{}{k}:", crate::crypto::KID_PREFIX).into_bytes()).collect();
    let mut found = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<std::path::PathBuf> = dirs.iter().map(|d| d.to_path_buf()).collect();
    while let Some(d) = stack.pop() {
        if skip.is_some_and(|s| d.starts_with(s)) || !seen.insert(d.clone()) {
            continue;
        }
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(p);
                continue;
            }
            if !t.is_file() || skip.is_some_and(|s| p.starts_with(s)) {
                continue;
            }
            let big = e.metadata().map(|m| m.len() > 64 << 20).unwrap_or(true);
            let backup = p.to_string_lossy().ends_with(crate::backup::EXT);
            if big && !backup {
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else { continue };
            if needles.iter().any(|n| bytes.windows(n.len()).any(|w| w == n.as_slice())) {
                found.push(p.display().to_string());
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_still_naming_a_retired_key_is_found_wherever_it_is() {
        let d = std::env::temp_dir().join(format!("ep-kidscan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("keys")).unwrap();
        std::fs::create_dir_all(d.join("export")).unwrap();
        std::fs::write(d.join("cluster-secrets.json"), r#"{"a":{"sealed":"enc:v1:kid:aaaaaaaa:n:c"}}"#).unwrap();
        std::fs::write(d.join("keys").join("jump1"), "enc:v1:kid:bbbbbbbb:n:c").unwrap();
        std::fs::write(d.join("export").join("x.epbak"), "enc:v1:kid:bbbbbbbb:n:c").unwrap();
        let kids = vec!["bbbbbbbb".to_string()];
        let found = files_naming_keys(&[&d], Some(&d.join("export")), &kids);
        assert_eq!(found, vec![d.join("keys").join("jump1").display().to_string()], "the export copy is meant to keep the old key");
        assert!(files_naming_keys(&[&d], Some(&d.join("export")), &["cccccccc".to_string()]).is_empty());
        // A key id that is a prefix of another's text is not mistaken for it: the colon ends it.
        std::fs::write(d.join("other"), "enc:v1:kid:bbbbbbbbX").unwrap();
        assert_eq!(files_naming_keys(&[&d], Some(&d.join("export")), &kids).len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }
}
