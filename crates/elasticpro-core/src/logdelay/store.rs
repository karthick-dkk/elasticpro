//! The built-in store: what the server keeps itself, whatever else the run writes to
//! (docs/LOGDELAY.md "Where it is kept").
//!
//! ```text
//!   <data>/logdelay.json                       settings (levels, fields, silence limit)
//!   <data>/logdelay/clusters.json              directory name → cluster id
//!   <data>/logdelay/<cluster>/tracker.json     the memory between runs (state.rs)
//!   <data>/logdelay/<cluster>/daily.json       day → totals
//!   <data>/logdelay/<cluster>/m/YYYY-MM-DD.ndjson   one line per device per run
//!   <data>/logdelay/findings.json              the recommended fixes, as last matched
//! ```
//!
//! Every page and every report reads from here. The history store (or a sink cluster) gets
//! the same records as a mirror, under its own gates; the local files are the working copy,
//! as the volume record's month files are. Kept 90 days (`state::KEEP_MS`); the prune runs
//! after every measurement.
//!
//! A tracker is parsed once and kept in memory (`Arc`): the pages read it on every call, the
//! run rewrites it every two hours. The copy is checked against the file on every read (its
//! modified time, length and inode), because the run and the reports are not always the same
//! process: with the worker split, measurements run in the core and reports build in the
//! worker, and a copy refreshed only by its own process's writes goes stale in the other.

use super::state::{Daily, Tracker, KEEP_MS};
use crate::volume::store::{write_atomic, write_atomic_with};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub const SETTINGS_FILE: &str = "logdelay.json";
/// `<cluster>/t/`: the scheduled measurement's tries (0.3.106).
pub const TRIES_DIR: &str = "t";
/// `<cluster>/digest/`: the reports' day digests (late_io.rs).
pub const DIGEST_DIR: &str = "digest";
pub const DIR: &str = "logdelay";
const INDEX: &str = "clusters.json";

/// What identifies one version of a file on disk: modified time, length and (on Unix) the
/// inode, which `write_atomic`'s rename replaces on every write. `None`: no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
    ino: u64,
}

fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let ino = 0;
    Some(Stamp { modified: m.modified().ok(), len: m.len(), ino })
}

/// Parsed trackers by file path, with the stamp they were parsed at, process-wide (a test
/// runs many cores on many directories).
type Cached = (Option<Stamp>, Arc<Tracker>);
fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Bytes on disk by kind, for Data › Backend and the settings page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sizes {
    pub bytes: u64,
    pub trackers_bytes: u64,
    pub daily_bytes: u64,
    pub day_files_bytes: u64,
    pub day_files: u64,
    pub clusters: u64,
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(data_dir: &Path) -> Store {
        Store { root: data_dir.join(DIR) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dir_name(cluster: &str) -> String {
        crate::report::build::file_part(cluster)
    }

    fn cluster_dir(&self, cluster: &str) -> PathBuf {
        self.root.join(Self::dir_name(cluster))
    }

    fn index(&self) -> BTreeMap<String, String> {
        read_json(&self.root.join(INDEX)).unwrap_or_default()
    }

    /// Every cluster id with a tracker on disk, from the index (a directory name is a
    /// file-safe rendering of the id, not the id).
    pub fn clusters(&self) -> Vec<String> {
        let index = self.index();
        let Ok(rd) = std::fs::read_dir(&self.root) else { return vec![] };
        let mut out: Vec<String> = rd.flatten()
            .filter(|e| e.path().join("tracker.json").is_file())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .map(|dir| index.get(&dir).cloned().unwrap_or(dir))
            .collect();
        out.sort();
        out
    }

    /// The cluster's tracker: the parsed copy while the file is the one it was parsed from,
    /// else parsed again (another process — the worker, the core — may have written it).
    pub fn read_tracker(&self, cluster: &str) -> Arc<Tracker> {
        let path = self.cluster_dir(cluster).join("tracker.json");
        let now = stamp(&path);
        {
            let mut kept = cache().lock();
            match kept.get(&path) {
                Some((at, t)) if *at == now => return t.clone(),
                // The old copy goes before the file is parsed again: never two of a large one.
                Some(_) => drop(kept.remove(&path)),
                None => {}
            }
        }
        let t: Arc<Tracker> = Arc::new(read_json(&path).unwrap_or_default());
        // A file changed between the stamp and the read is stamped as it was before: the next
        // read sees a different stamp and parses again, never keeps the newer copy as older.
        cache().lock().insert(path, (now, t.clone()));
        t
    }

    pub fn write_tracker(&self, cluster: &str, t: &Tracker) -> Result<(), String> {
        self.put_tracker(cluster, t.clone())
    }

    /// The tracker, taken: written as it is serialised (a 25 000-device one is hundreds of MB of
    /// text, never held) and kept as the parsed copy.
    pub fn put_tracker(&self, cluster: &str, t: Tracker) -> Result<(), String> {
        let dir = self.cluster_dir(cluster);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("tracker.json");
        write_atomic_with(&path, |f| serde_json::to_writer(f, &t).map_err(|e| e.to_string()))?;
        let at = stamp(&path);
        cache().lock().insert(path, (at, Arc::new(t)));
        let mut index = self.index();
        if index.get(&Self::dir_name(cluster)).map(String::as_str) != Some(cluster) {
            index.insert(Self::dir_name(cluster), cluster.to_string());
            write_atomic(&self.root.join(INDEX), &serde_json::to_vec(&index).map_err(|e| e.to_string())?)?;
        }
        Ok(())
    }

    pub fn read_daily(&self, cluster: &str) -> BTreeMap<String, Daily> {
        read_json(&self.cluster_dir(cluster).join("daily.json")).unwrap_or_default()
    }

    /// Keep one day's totals, dropping days older than the retention.
    pub fn put_daily(&self, cluster: &str, d: &Daily, now_ms: i64) -> Result<(), String> {
        let dir = self.cluster_dir(cluster);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut all = self.read_daily(cluster);
        all.insert(d.day.clone(), d.clone());
        let oldest = oldest_kept_day(now_ms);
        all.retain(|k, _| k.as_str() >= oldest.as_str());
        write_atomic(&dir.join("daily.json"), &serde_json::to_vec(&all).map_err(|e| e.to_string())?)
    }

    /// Append one run's measurement lines to the day's file.
    pub fn append_measurements(&self, cluster: &str, day: &str, lines: impl Iterator<Item = Value>) -> Result<(), String> {
        use std::io::Write as _;
        let mut lines = lines.peekable();
        if lines.peek().is_none() {
            return Ok(());
        }
        let dir = self.cluster_dir(cluster).join("m");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{day}.ndjson"))).map_err(|e| e.to_string())?;
        let mut f = std::io::BufWriter::with_capacity(1 << 18, f);
        for l in lines {
            writeln!(f, "{l}").map_err(|e| e.to_string())?;
        }
        f.flush().map_err(|e| e.to_string())
    }

    /// The measurement lines of one device between two days inclusive (`YYYY-MM-DD`), oldest
    /// first. Reads only the day files in range; `None` for a device filter reads every line.
    pub fn read_measurements(&self, cluster: &str, device: Option<&str>, from_day: &str, to_day: &str, max: usize) -> (Vec<Value>, bool) {
        let mut out = vec![];
        for d in self.measured_days(cluster, from_day, to_day) {
            if !self.read_day(cluster, device, &d, max, &mut out) {
                return (out, true);
            }
        }
        (out, false)
    }

    /// The same for one device, the newest days first until `max_bytes` of day files were read: the
    /// lines oldest first, and the oldest day read when that was not all of them.
    pub fn read_newest(&self, cluster: &str, device: &str, from_day: &str, to_day: &str, max_bytes: u64) -> (Vec<Value>, Option<String>) {
        let mut days: Vec<Vec<Value>> = vec![];
        let (mut bytes, mut oldest) = (0u64, None);
        let mut cut = None;
        for d in self.measured_days(cluster, from_day, to_day).into_iter().rev() {
            bytes += std::fs::metadata(self.day_file(cluster, &d)).map(|m| m.len()).unwrap_or(0);
            if bytes > max_bytes {
                cut = oldest.or(Some(to_day.to_string()));
                break;
            }
            let mut lines = vec![];
            self.read_day(cluster, Some(device), &d, usize::MAX, &mut lines);
            days.push(lines);
            oldest = Some(d);
        }
        (days.into_iter().rev().flatten().collect(), cut)
    }

    fn day_file(&self, cluster: &str, day: &str) -> PathBuf {
        self.cluster_dir(cluster).join("m").join(format!("{day}.ndjson"))
    }

    fn measured_days(&self, cluster: &str, from_day: &str, to_day: &str) -> Vec<String> {
        let mut days: Vec<String> = match std::fs::read_dir(self.cluster_dir(cluster).join("m")) {
            Ok(rd) => rd.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".ndjson")).map(String::from))
                .filter(|d| d.as_str() >= from_day && d.as_str() <= to_day).collect(),
            Err(_) => vec![],
        };
        days.sort();
        days
    }

    /// One day file's lines, read a line at a time (a large cluster's is hundreds of MB). `false`
    /// once `max` lines are held and there is another.
    fn read_day(&self, cluster: &str, device: Option<&str>, day: &str, max: usize, out: &mut Vec<Value>) -> bool {
        use std::io::BufRead as _;
        let Ok(f) = std::fs::File::open(self.day_file(cluster, day)) else { return true };
        let needle = device.map(|d| format!("\"device\":{}", serde_json::to_string(d).unwrap_or_default()));
        let mut r = std::io::BufReader::with_capacity(1 << 18, f);
        let mut line = vec![];
        loop {
            line.clear();
            match r.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return true,
                Ok(_) => {}
            }
            let Ok(line) = std::str::from_utf8(&line) else { continue };
            if needle.as_ref().is_some_and(|n| !line.contains(n.as_str())) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            if device.is_some_and(|dv| v.get("device").and_then(Value::as_str) != Some(dv)) {
                continue;
            }
            if out.len() >= max {
                return false;
            }
            out.push(v);
        }
    }

    /// Delete day files older than the retention, every cluster. Returns how many went.
    pub fn prune(&self, now_ms: i64) -> usize {
        let oldest = oldest_kept_day(now_ms);
        let mut n = 0;
        let Ok(rd) = std::fs::read_dir(&self.root) else { return 0 };
        for c in rd.flatten().filter(|e| e.path().is_dir()) {
            // The day files, the tries (0.3.106) and the reports' digests (late_io.rs): each named
            // by its day, `YYYY-MM-DD…`; the digests' own indexes (steps.json, weeks.json) are not.
            for sub in ["m", TRIES_DIR, DIGEST_DIR] {
                let Ok(files) = std::fs::read_dir(c.path().join(sub)) else { continue };
                for e in files.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    let day = name.get(..10).filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok());
                    let keep = day.is_none_or(|d| d >= oldest.as_str());
                    if !keep && std::fs::remove_file(e.path()).is_ok() {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    /// The cluster's directory, for the reports' digests (late_io.rs).
    pub fn cluster_path(&self, cluster: &str) -> PathBuf {
        self.cluster_dir(cluster)
    }

    /// The day files (`m/`) that can hold a measurement stamped in `[from_ms, to_ms)`: a day file
    /// is the process's local day, which need not be IST's (late.rs reads IST days).
    pub fn day_files_between(&self, cluster: &str, from_ms: i64, to_ms: i64) -> Vec<PathBuf> {
        local_days_between(from_ms, to_ms).into_iter().map(|d| self.day_file(cluster, &d)).filter(|p| p.is_file()).collect()
    }

    /// One try of the scheduled measurement at a cluster (0.3.106): kept so the reports can say how
    /// many tries a cluster with no reading had, and why they failed. `<cluster>/t/<day>.ndjson`.
    pub fn append_try(&self, cluster: &str, at_ms: i64, ok: bool, devices: u64, error: Option<&str>) -> Result<(), String> {
        use std::io::Write as _;
        let dir = self.cluster_dir(cluster).join(TRIES_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let day = super::time::local_day_key(at_ms);
        let line = serde_json::json!({ "at": at_ms, "ok": ok, "devices": devices, "error": error.map(|e| e.chars().take(300).collect::<String>()) });
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{day}.ndjson"))).map_err(|e| e.to_string())?;
        writeln!(f, "{line}").map_err(|e| e.to_string())
    }

    /// The tries kept for `[from_ms, to_ms)`, oldest first: `(at, ok, error)`.
    pub fn read_tries(&self, cluster: &str, from_ms: i64, to_ms: i64) -> Vec<(i64, bool, Option<String>)> {
        let mut out = vec![];
        for d in local_days_between(from_ms, to_ms) {
            let Ok(text) = std::fs::read_to_string(self.cluster_dir(cluster).join(TRIES_DIR).join(format!("{d}.ndjson"))) else { continue };
            for l in text.lines() {
                let Ok(v) = serde_json::from_str::<Value>(l) else { continue };
                let Some(at) = v.get("at").and_then(Value::as_i64).filter(|a| *a >= from_ms && *a < to_ms) else { continue };
                out.push((at, v.get("ok").and_then(Value::as_bool) == Some(true), v.get("error").and_then(Value::as_str).map(String::from)));
            }
        }
        out.sort_by_key(|t| t.0);
        out
    }

    pub fn read_findings(&self) -> Value {
        read_json(&self.root.join("findings.json")).unwrap_or(Value::Null)
    }

    pub fn write_findings(&self, v: &Value) -> Result<(), String> {
        std::fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        write_atomic(&self.root.join("findings.json"), &serde_json::to_vec(v).map_err(|e| e.to_string())?)
    }

    /// Bytes on disk under the store, by kind.
    pub fn sizes(&self) -> Sizes {
        let mut s = Sizes::default();
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let Ok(rd) = std::fs::read_dir(&self.root) else { return s };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                s.bytes += size(&p);
                continue;
            }
            s.clusters += 1;
            s.trackers_bytes += size(&p.join("tracker.json"));
            s.daily_bytes += size(&p.join("daily.json"));
            if let Ok(files) = std::fs::read_dir(p.join("m")) {
                for f in files.flatten() {
                    s.day_files += 1;
                    s.day_files_bytes += size(&f.path());
                }
            }
        }
        s.bytes += s.trackers_bytes + s.daily_bytes + s.day_files_bytes;
        s
    }

    /// Bytes on disk under the store.
    pub fn size_bytes(&self) -> u64 {
        self.sizes().bytes
    }
}

/// The oldest local day the store keeps, as a key.
/// The process-local days (`YYYY-MM-DD`) an instant in `[from_ms, to_ms)` can fall on.
pub fn local_days_between(from_ms: i64, to_ms: i64) -> Vec<String> {
    let (a, b) = (super::time::local_date(from_ms), super::time::local_date((to_ms - 1).max(from_ms)));
    let mut out = vec![];
    let mut d = a;
    while d <= b && out.len() < 400 {
        out.push(d.format("%Y-%m-%d").to_string());
        d = d.succ_opt().unwrap_or(b + chrono::Duration::days(1));
    }
    out
}

pub fn oldest_kept_day(now_ms: i64) -> String {
    super::time::local_day_key(now_ms - KEEP_MS)
}

fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    // Read as it is parsed: the text of a large tracker is not held beside it.
    serde_json::from_reader(std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(p).ok()?)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("elasticpro-logdelay-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn day_files_are_appended_read_by_device_and_pruned() {
        let dir = tmp("store");
        let s = Store::new(&dir);
        s.write_tracker("prod", &Tracker::default()).unwrap();
        s.append_measurements("prod", "2026-11-04", [json!({ "device": "fw-1", "delay_minutes": 41 }), json!({ "device": "fw-2", "delay_minutes": 1 })].into_iter()).unwrap();
        s.append_measurements("prod", "2026-11-05", [json!({ "device": "fw-1", "delay_minutes": 5 })].into_iter()).unwrap();
        s.append_measurements("prod", "2020-01-01", [json!({ "device": "fw-1", "delay_minutes": 5 })].into_iter()).unwrap();
        let (rows, truncated) = s.read_measurements("prod", Some("fw-1"), "2026-11-01", "2026-11-30", 100);
        assert_eq!(rows.len(), 2);
        assert!(!truncated);
        assert_eq!(rows[0]["delay_minutes"], 41);
        let (all, _) = s.read_measurements("prod", None, "2026-11-04", "2026-11-04", 100);
        assert_eq!(all.len(), 2);
        let (capped, truncated) = s.read_measurements("prod", None, "2000-01-01", "2030-01-01", 2);
        assert_eq!((capped.len(), truncated), (2, true));
        assert_eq!(s.clusters(), vec!["prod".to_string()]);
        let sizes = s.sizes();
        assert_eq!((sizes.clusters, sizes.day_files), (1, 3));
        assert!(sizes.day_files_bytes > 0 && sizes.trackers_bytes > 0 && sizes.bytes >= sizes.day_files_bytes + sizes.trackers_bytes);
        // The 2020 file is older than 90 days: pruned; the November ones stay.
        let now = crate::delay_sink::parse_rfc3339_ms("2026-11-07T10:00:00Z").unwrap();
        assert_eq!(s.prune(now), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cluster_id_that_is_not_a_file_name_comes_back_as_itself_and_the_cache_follows_writes() {
        let dir = tmp("index");
        let s = Store::new(&dir);
        let id = "Client A/prod (EU)";
        s.write_tracker(id, &Tracker::default()).unwrap();
        assert_eq!(s.clusters(), vec![id.to_string()], "the directory name is not the id");
        let first = s.read_tracker(id);
        assert!(first.devices.is_empty());
        let t = Tracker { last_run_ms: Some(42), ..Default::default() };
        s.write_tracker(id, &t).unwrap();
        assert_eq!(s.read_tracker(id).last_run_ms, Some(42), "a write replaces the cached copy");
        assert!(Arc::ptr_eq(&s.read_tracker(id), &s.read_tracker(id)), "reads share one parsed copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tracker_written_by_another_store_is_read_fresh_not_from_the_cached_copy() {
        // Two Store instances on one directory stand for the core (which measures) and the
        // worker (which builds reports): each keeps the parsed copy, the file is the truth.
        let dir = tmp("two-stores");
        let core = Store::new(&dir);
        let worker = Store::new(&dir);
        core.write_tracker("prod", &Tracker { last_run_ms: Some(1), ..Default::default() }).unwrap();
        assert_eq!(worker.read_tracker("prod").last_run_ms, Some(1));
        // The cache entry is replaced behind the worker's back, as another process's write
        // would leave it: the file changes, this process's copy does not.
        let path = dir.join(DIR).join("prod").join("tracker.json");
        let newer = Tracker { last_run_ms: Some(1_000_000), ..Default::default() };
        write_atomic(&path, &serde_json::to_vec(&newer).unwrap()).unwrap();
        assert_eq!(worker.read_tracker("prod").last_run_ms, Some(1_000_000), "the newer file is read, not the cached copy");
        core.write_tracker("prod", &Tracker { last_run_ms: Some(7), ..Default::default() }).unwrap();
        assert_eq!(worker.read_tracker("prod").last_run_ms, Some(7));
        // A deleted file is no tracker, not the last one seen.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(worker.read_tracker("prod").last_run_ms, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_totals_keep_ninety_days() {
        let dir = tmp("daily");
        let s = Store::new(&dir);
        let now = crate::delay_sink::parse_rfc3339_ms("2026-11-07T10:00:00Z").unwrap();
        s.put_daily("prod", &Daily { day: "2026-05-01".into(), ..Daily::default() }, now).unwrap();
        s.put_daily("prod", &Daily { day: "2026-11-06".into(), devices: 3, ..Daily::default() }, now).unwrap();
        let all = s.read_daily("prod");
        assert_eq!(all.keys().cloned().collect::<Vec<_>>(), vec!["2026-11-06".to_string()]);
        assert_eq!(all["2026-11-06"].devices, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_devices_lines_are_read_newest_first_up_to_a_size_and_it_is_said() {
        let d = std::env::temp_dir().join(format!("elasticpro-ld-newest-{}", std::process::id()));
        let s = Store::new(&d);
        for day in ["2026-11-01", "2026-11-02", "2026-11-03"] {
            s.append_measurements("prod", day, (0..2).flat_map(|k| ["fw-1", "fw-10"].map(|n| json!({ "device": n, "measured_at": k, "day": day })))).unwrap();
        }
        s.append_measurements("prod", "2026-11-04", std::iter::empty()).unwrap();
        let (all, cut) = s.read_newest("prod", "fw-1", "2026-11-01", "2026-11-09", u64::MAX);
        assert_eq!((all.len(), cut, all[0]["day"].clone(), all[5]["day"].clone()), (6, None, json!("2026-11-01"), json!("2026-11-03")), "oldest first, that device alone");
        let one = std::fs::metadata(s.day_file("prod", "2026-11-01")).unwrap().len();
        let (some, cut) = s.read_newest("prod", "fw-1", "2026-11-01", "2026-11-09", one * 2 + 1);
        assert_eq!((some.len(), cut.as_deref()), (4, Some("2026-11-02")), "not from the 1st: said");
        assert_eq!(s.read_newest("prod", "fw-1", "2026-11-01", "2026-11-09", 1), (vec![], Some("2026-11-09".into())));
        let _ = std::fs::remove_dir_all(&d);
    }
}
