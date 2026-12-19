//! "Your settings": the few choices a person makes about the app itself — the theme and what
//! opens first — kept with the account, so they follow the person to any browser.
//!
//! The theme used to live in each browser's IndexedDB, which meant the laptop and the NOC
//! desk disagreed. This keeps the same values server-side, per account name, in
//! `<data dir>/user-prefs.json` (0600, tmp + rename); no data dir ⇒ in memory for the life
//! of the process.
//!
//! Like the notification history (`notify.rs`) this is gated by identity, not by the write
//! guard: nothing here touches a cluster, and every call names the caller's own account —
//! the user is never read from the message, so nobody reads or sets anybody else's.
//!
//! A value that was never set is `None` and goes out as `null`: the UI then keeps whatever
//! the browser had (its IndexedDB theme, the shipped layout) rather than being told "system"
//! by a store that was never asked. Unknown is not a default.
//!
//! Where the page menu sits was a choice here until 0.3.114 (`menu`: top or left). The menu is
//! static now — down the left, across the top only inside Zabbix — so the key is gone: a stored
//! `menu` is dropped when the file is read (serde skips a field it does not know), and a
//! `PREFS_SET` that still names it (a browser on an older page) has it ignored, not refused,
//! so the theme sent beside it is still kept ([`RETIRED`]).

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The store's file name in the data directory.
pub const FILE: &str = "user-prefs.json";
/// Stops a runaway script filling the file with made-up account names.
pub const MAX_USERS: usize = 5000;

/// Keys a `PREFS_SET` once carried and no longer means anything by: accepted and ignored, never
/// refused (an older page in a browser still sends them, beside a theme it should not lose).
pub const RETIRED: [&str; 1] = ["menu"];
/// The themes, as `ui/js/app.js` THEMES names them. One list on each side; the UI's is the
/// one that draws, this one is what the store accepts.
pub const THEMES: [&str; 5] = ["system", "light", "dark", "dark-blue", "warm"];
/// What the app opens on: the cluster last chosen in this browser, or every cluster.
pub const OPENS_ON: [&str; 2] = ["last", "all"];

/// The keys a `PREFS_SET` may carry, with what each accepts.
const FIELDS: [(&str, &[&str]); 2] = [("theme", &THEMES), ("opensOn", &OPENS_ON)];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens_on: Option<String>,
    /// When this person last changed anything here (ms); 0 = never.
    #[serde(default)]
    pub updated_at: u64,
}

impl Prefs {
    /// As the UI receives it: every field present, `null` where nothing was ever set.
    pub fn public(&self) -> Value {
        json!({
            "theme": self.theme,
            "opensOn": self.opens_on,
        })
    }

    fn is_empty(&self) -> bool {
        self.theme.is_none() && self.opens_on.is_none()
    }
}

/// What a `PREFS_GET`/`PREFS_SET` answer offers besides the values: the choices, so a UI
/// never has to guess which spellings the store takes.
pub fn choices() -> Value {
    json!({ "theme": THEMES, "opensOn": OPENS_ON })
}

pub struct UserPrefs {
    path: Option<PathBuf>,
    map: RwLock<BTreeMap<String, Prefs>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl UserPrefs {
    /// Open the store. A file that does not parse is moved aside as
    /// `user-prefs.json.corrupt-<unix>` and said so in the log, so the next save does not
    /// quietly replace everyone's settings with one person's; the store starts empty.
    pub fn open(path: Option<PathBuf>) -> UserPrefs {
        let mut map = BTreeMap::new();
        if let Some(p) = &path {
            if let Ok(text) = std::fs::read_to_string(p) {
                match serde_json::from_str::<BTreeMap<String, Prefs>>(&text) {
                    Ok(m) => map = m,
                    Err(e) if text.trim().is_empty() => {
                        let _ = e;
                    }
                    Err(e) => {
                        let aside = p.with_extension(format!("json.corrupt-{}", now_ms() / 1000));
                        let moved = std::fs::rename(p, &aside);
                        tracing::warn!(target: "audit", file = %p.display(), aside = %aside.display(), moved = moved.is_ok(), error = %e,
                            "user-prefs.json does not parse: set aside, starting with no settings");
                    }
                }
            }
        }
        UserPrefs { path, map: RwLock::new(map) }
    }

    /// This person's settings; `None` when they never set any.
    pub fn get(&self, user: &str) -> Option<Prefs> {
        self.map.read().get(user).cloned()
    }

    /// Apply a patch — `{theme?, opensOn?}`, each a known spelling or `null` to unset — and
    /// return the result. Keys the store does not know, and values it does not accept, are
    /// refused whole: nothing is saved, so the caller cannot end up with half a change. A
    /// [`RETIRED`] key is skipped, whatever its value; a patch of nothing else saves nothing.
    pub fn set(&self, user: &str, patch: &Value) -> Result<Prefs, String> {
        let user = user.trim();
        if user.is_empty() {
            return Err("no account to keep the settings for".into());
        }
        let Some(obj) = patch.as_object() else {
            return Err("PREFS_SET needs a prefs object".into());
        };
        if obj.is_empty() {
            return Err("PREFS_SET changes nothing: the prefs object is empty".into());
        }
        let mut next = self.get(user).unwrap_or_default();
        let mut changed = false;
        for (k, v) in obj {
            if RETIRED.contains(&k.as_str()) {
                continue;
            }
            changed = true;
            let Some((_, allowed)) = FIELDS.iter().find(|(name, _)| name == k) else {
                return Err(format!("unknown setting {k:?}; the settings are {}", FIELDS.iter().map(|f| f.0).collect::<Vec<_>>().join(", ")));
            };
            let value = match v {
                Value::Null => None,
                Value::String(s) => {
                    let s = s.trim();
                    if !allowed.contains(&s) {
                        return Err(format!("{k}: {s:?} is not one of {}", allowed.join(", ")));
                    }
                    Some(s.to_string())
                }
                _ => return Err(format!("{k}: expected one of {}, or null to unset", allowed.join(", "))),
            };
            match k.as_str() {
                "theme" => next.theme = value,
                _ => next.opens_on = value,
            }
        }
        if !changed {
            return Ok(next);
        }
        next.updated_at = now_ms();
        // One lock across mutate, serialise and rename: two people saving at once must not
        // race on the tmp file, nor may a later rename carry an earlier map.
        let mut m = self.map.write();
        if next.is_empty() {
            m.remove(user);
        } else {
            if !m.contains_key(user) && m.len() >= MAX_USERS {
                return Err(format!("the settings store holds {MAX_USERS} accounts already"));
            }
            m.insert(user.to_string(), next.clone());
        }
        Self::save(self.path.as_deref(), &m)?;
        Ok(next)
    }

    fn save(path: Option<&std::path::Path>, map: &BTreeMap<String, Prefs>) -> Result<(), String> {
        let Some(p) = path else { return Ok(()) };
        let body = serde_json::to_vec_pretty(map).map_err(|e| e.to_string())?;
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let tmp = p.with_extension("json.tmp");
        let _ = std::fs::remove_file(&tmp);
        {
            use std::io::Write as _;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o.open(&tmp).map_err(|e| format!("{FILE}.tmp: {e}"))?;
            f.write_all(&body).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, p).map_err(|e| format!("{FILE}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let p = std::env::temp_dir().join(format!("elasticpro-prefs-{tag}-{}", now_ms()));
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unset_is_null_not_a_default() {
        let s = UserPrefs::open(None);
        assert!(s.get("ann").is_none());
        let p = s.set("ann", &json!({ "theme": "warm" })).unwrap();
        assert_eq!(p.public(), json!({ "theme": "warm", "opensOn": null }));
        assert!(p.updated_at > 0);
    }

    #[test]
    fn a_patch_merges_and_null_unsets() {
        let s = UserPrefs::open(None);
        s.set("ann", &json!({ "theme": "dark-blue" })).unwrap();
        let p = s.set("ann", &json!({ "opensOn": "all" })).unwrap();
        assert_eq!(p.public(), json!({ "theme": "dark-blue", "opensOn": "all" }));
        let p = s.set("ann", &json!({ "theme": null })).unwrap();
        assert_eq!(p.theme, None);
        assert_eq!(p.opens_on.as_deref(), Some("all"));
        // Unsetting everything forgets the account.
        s.set("ann", &json!({ "opensOn": null })).unwrap();
        assert!(s.get("ann").is_none());
    }

    #[test]
    fn a_bad_value_or_key_saves_nothing() {
        let s = UserPrefs::open(None);
        s.set("ann", &json!({ "theme": "warm" })).unwrap();
        let e = s.set("ann", &json!({ "opensOn": "all", "theme": "neon" })).unwrap_err();
        assert!(e.contains("neon") && e.contains("system, light, dark"), "{e}");
        assert_eq!(s.get("ann").unwrap().opens_on, None, "the valid half of a refused patch is not kept");
        assert!(s.set("ann", &json!({ "font": "mono" })).unwrap_err().contains("unknown setting"));
        assert!(s.set("ann", &json!({ "opensOn": 3 })).unwrap_err().contains("expected one of"));
        assert!(s.set("ann", &json!({})).unwrap_err().contains("empty"));
        assert!(s.set("ann", &json!("warm")).unwrap_err().contains("prefs object"));
        assert!(s.set("  ", &json!({ "theme": "warm" })).unwrap_err().contains("no account"));
    }

    #[test]
    fn accounts_are_separate_and_the_file_comes_back() {
        let t = Tmp::new("file");
        let path = t.0.join(FILE);
        {
            let s = UserPrefs::open(Some(path.clone()));
            s.set("ann", &json!({ "theme": "warm" })).unwrap();
            s.set("bob", &json!({ "opensOn": "all" })).unwrap();
            assert_eq!(s.get("ann").unwrap().opens_on, None);
            assert_eq!(s.get("bob").unwrap().theme, None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let s = UserPrefs::open(Some(path));
        assert_eq!(s.get("ann").unwrap().theme.as_deref(), Some("warm"));
        assert_eq!(s.get("bob").unwrap().opens_on.as_deref(), Some("all"));
    }

    #[test]
    fn a_corrupt_file_is_set_aside_not_overwritten() {
        let t = Tmp::new("corrupt");
        let path = t.0.join(FILE);
        std::fs::write(&path, "{ this is not json").unwrap();
        let s = UserPrefs::open(Some(path.clone()));
        assert!(s.get("ann").is_none());
        let aside: Vec<_> = std::fs::read_dir(&t.0).unwrap().filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.contains(".corrupt-")).collect();
        assert_eq!(aside.len(), 1, "the unreadable file is kept aside: {aside:?}");
        assert_eq!(std::fs::read_to_string(t.0.join(&aside[0])).unwrap(), "{ this is not json");
        s.set("ann", &json!({ "theme": "warm" })).unwrap();
        let back = UserPrefs::open(Some(path));
        assert_eq!(back.get("ann").unwrap().theme.as_deref(), Some("warm"));
        // An empty file is simply empty.
        let t2 = Tmp::new("empty");
        std::fs::write(t2.0.join(FILE), "").unwrap();
        UserPrefs::open(Some(t2.0.join(FILE)));
        assert!(std::fs::read_dir(&t2.0).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".corrupt-")));
    }

    #[test]
    fn concurrent_saves_do_not_collide() {
        let t = Tmp::new("race");
        let s = std::sync::Arc::new(UserPrefs::open(Some(t.0.join(FILE))));
        let threads: Vec<_> = (0..8).map(|i| {
            let s = s.clone();
            std::thread::spawn(move || {
                for j in 0..25 {
                    let theme = THEMES[(i + j) % THEMES.len()];
                    s.set(&format!("user{i}"), &json!({ "theme": theme })).unwrap_or_else(|e| panic!("save failed: {e}"));
                }
            })
        }).collect();
        for th in threads {
            th.join().unwrap();
        }
        let back = UserPrefs::open(Some(t.0.join(FILE)));
        for i in 0..8 {
            assert!(back.get(&format!("user{i}")).is_some(), "user{i} lost");
        }
        assert!(!t.0.join("user-prefs.json.tmp").exists(), "no tmp file left behind");
    }

    /// 0.3.114: the menu position is gone. A file that still has it reads, and drops it on the next
    /// save; a patch that still names it keeps the rest, and one of it alone saves nothing.
    #[test]
    fn the_retired_menu_key_is_ignored_not_refused() {
        let t = Tmp::new("retired");
        let path = t.0.join(FILE);
        std::fs::write(&path, r#"{"ann":{"menu":"top","theme":"warm","updatedAt":5},"bob":{"menu":"left","updatedAt":6}}"#).unwrap();
        let s = UserPrefs::open(Some(path.clone()));
        assert_eq!(s.get("ann").unwrap().public(), json!({ "theme": "warm", "opensOn": null }));
        assert_eq!(s.get("bob").unwrap().public(), json!({ "theme": null, "opensOn": null }));
        let p = s.set("ann", &json!({ "menu": "left", "theme": "dark" })).unwrap();
        assert_eq!(p.public(), json!({ "theme": "dark", "opensOn": null }));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("menu"), "the next save drops it");
        let before = s.get("ann").unwrap();
        let p = s.set("ann", &json!({ "menu": 3 })).unwrap();
        assert_eq!(p, before, "a patch of the retired key alone changes nothing, whatever its value");
        assert!(s.set("cy", &json!({ "menu": null })).unwrap().public() == json!({ "theme": null, "opensOn": null }));
        assert!(s.get("cy").is_none(), "nothing kept for a patch that changed nothing");
    }

    #[test]
    fn the_choices_are_the_lists() {
        let c = choices();
        assert_eq!(c["theme"], json!(THEMES));
        assert!(c.get("menu").is_none(), "the menu is not a choice since 0.3.114");
        assert_eq!(c["opensOn"], json!(["last", "all"]));
    }
}
