//! Sealing every secret the core keeps again under the current key: `SECRET_KEY_ROTATE` (an
//! administrator's, audited), and the same re-seal at start when the key ring still holds an
//! older key (a rotation that stopped half way, or the key beside the data being retired once
//! `ELASTICPRO_CLUSTER_SECRET_KEY_FILE` is set). See `cluster_secrets.rs`, "Key ring and rotation".
//!
//! Order and safety: the key file names the new key first and keeps the old one until every
//! store below has been written; any store that fails stops the run with the old key still in
//! the file and in the ring, so everything still opens and a later run (or the next start)
//! finishes the job. A secret no key opens is left as it is and counted.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::auth::Caller;
use crate::bridge::Core;

impl Core {
    /// Seal every kept secret again under the current key, then (all of it written) drop the
    /// older keys. Returns what was done per store.
    pub fn reseal_all_secrets(&self) -> Result<Value, String> {
        let ring = self.cluster_secrets.ring();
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
        let me = self.clone();
        let out = tokio::task::spawn_blocking(move || -> Result<Value, String> {
            let ring = me.cluster_secrets.ring();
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
