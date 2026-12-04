//! The reports' day digests, on disk and in memory (late.rs is the arithmetic).
//!
//! ```text
//!   <data>/logdelay/<cluster>/digest/YYYY-MM-DD.json         DayDigest of a settled IST day
//!   <data>/logdelay/<cluster>/digest/YYYY-MM-DD.masks.json   its devices' hourly masks
//!   <data>/logdelay/<cluster>/digest/steps.json              day → StepCounts (settled days)
//!   <data>/logdelay/<cluster>/digest/weeks.json              Thursday → Count (settled weeks)
//! ```
//!
//! A settled day (`late::SETTLE_MS` after it ends) is read from its measurement lines once and
//! kept; the day still being measured is read as it grows, from where the last read stopped
//! (the day files are append-only), and never kept. Every file here is a cache of the day files:
//! deleting one costs a read, never a figure. Pruned with the day files (store.rs, 90 days).
//! Both processes may write a settled day's digest; they write the same bytes.

use super::late::{self, Count, DayDigest, DigestBuilder, Masks, StepCounts, DIGEST_VERSION};
use super::levels::Levels;
use super::store::{Store, DIGEST_DIR};
use chrono::NaiveDate;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// One cluster's day: the digest, and the masks when asked for.
#[derive(Clone, Debug, Default)]
pub struct Day {
    pub digest: DayDigest,
    pub masks: Option<Masks>,
}

/// How long one answer may spend reading day files it has no digest of yet; past it, the days
/// left are "still being read" (`None`), never zero.
pub struct Budget {
    until: Option<Instant>,
    pub pending: u32,
}

impl Budget {
    pub fn unlimited() -> Budget {
        Budget { until: None, pending: 0 }
    }
    pub fn for_ms(ms: u64) -> Budget {
        Budget { until: Some(Instant::now() + std::time::Duration::from_millis(ms)), pending: 0 }
    }
    fn may_read(&mut self) -> bool {
        let ok = self.until.is_none_or(|u| Instant::now() < u);
        if !ok {
            self.pending += 1;
        }
        ok
    }
}

fn dir(st: &Store, cluster: &str) -> PathBuf {
    st.cluster_path(cluster).join(DIGEST_DIR)
}

fn key(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

pub fn settled(day: NaiveDate, now: i64) -> bool {
    now >= late::day_bounds(day).1 + late::SETTLE_MS
}

fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    serde_json::from_reader(std::io::BufReader::with_capacity(1 << 18, std::fs::File::open(p).ok()?)).ok()
}

fn write_json<T: serde::Serialize>(p: &Path, v: &T) {
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let res = serde_json::to_vec(v).map_err(|e| e.to_string()).and_then(|b| crate::volume::store::write_atomic(p, &b));
    if let Err(e) = res {
        tracing::warn!(path = %p.display(), error = %e, "log delay reports: a digest could not be kept (it is read again next time)");
    }
}

/// Feed every complete line of `path` from byte `from`; the offset after the last complete line.
fn feed_file(b: &mut DigestBuilder, path: &Path, from: u64) -> u64 {
    use std::io::{BufRead as _, Seek as _};
    let Ok(mut f) = std::fs::File::open(path) else { return from };
    if f.seek(std::io::SeekFrom::Start(from)).is_err() {
        return from;
    }
    let mut r = std::io::BufReader::with_capacity(1 << 18, f);
    let mut at = from;
    let mut line = Vec::new();
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // A line still being written: read next time, whole.
                if line.last() != Some(&b'\n') {
                    break;
                }
                at += n as u64;
                if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                    b.feed(&v);
                }
            }
        }
    }
    at
}

/// Whether the store has any day file that can hold the day.
pub fn has_files(st: &Store, cluster: &str, day: NaiveDate) -> bool {
    let (from, to) = late::day_bounds(day);
    !st.day_files_between(cluster, from, to).is_empty()
}

fn build(st: &Store, cluster: &str, day: NaiveDate, levels: Levels) -> DigestBuilder {
    let (from, to) = late::day_bounds(day);
    let mut b = DigestBuilder::new(day, levels);
    for p in st.day_files_between(cluster, from, to) {
        feed_file(&mut b, &p, 0);
    }
    b
}

/* ------------------------------------ the day being measured ------------------------------------ */

struct Live {
    builder: DigestBuilder,
    offsets: HashMap<PathBuf, u64>,
}

type LiveMap = HashMap<(PathBuf, NaiveDate), Arc<Mutex<Live>>>;
fn live_cache() -> &'static Mutex<LiveMap> {
    static C: OnceLock<Mutex<LiveMap>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn live(st: &Store, cluster: &str, day: NaiveDate, levels: Levels, now: i64) -> (DayDigest, Masks) {
    let entry = {
        let mut map = live_cache().lock();
        // Days that settled since: their digest is kept on disk now; let the copy go.
        map.retain(|(_, d), _| !settled(*d, now));
        map.entry((st.cluster_path(cluster), day))
            .or_insert_with(|| Arc::new(Mutex::new(Live { builder: DigestBuilder::new(day, levels), offsets: HashMap::new() })))
            .clone()
    };
    let mut e = entry.lock();
    if e.builder.levels() != levels {
        *e = Live { builder: DigestBuilder::new(day, levels), offsets: HashMap::new() };
    }
    let (from, to) = late::day_bounds(day);
    for p in st.day_files_between(cluster, from, to) {
        let at = e.offsets.get(&p).copied().unwrap_or(0);
        // A file shorter than what was read was replaced (pruned and begun again): from the start.
        let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        let start = if len < at { 0 } else { at };
        if len == start {
            continue;
        }
        let next = feed_file(&mut e.builder, &p, start);
        e.offsets.insert(p, next);
    }
    e.builder.finish(false)
}

/* ------------------------------------------ reading ------------------------------------------ */

/// One cluster's IST day: its digest (and masks when `masks`), from disk when settled and kept,
/// else read. `None` when it would have to be read and the budget is spent.
pub fn load(st: &Store, cluster: &str, day: NaiveDate, levels: Levels, now: i64, masks: bool, budget: &mut Budget) -> Option<Day> {
    let (from, _) = late::day_bounds(day);
    let empty = || DayDigest { v: DIGEST_VERSION, day: key(day), delay_from: levels.delay_from, ..DayDigest::default() };
    if from > now {
        return Some(Day { digest: empty(), masks: masks.then(Masks::new) });
    }
    if !settled(day, now) {
        if !has_files(st, cluster, day) {
            return Some(Day { digest: empty(), masks: masks.then(Masks::new) });
        }
        let (d, m) = live(st, cluster, day, levels, now);
        return Some(Day { digest: d, masks: masks.then_some(m) });
    }
    let d_path = dir(st, cluster).join(format!("{}.json", key(day)));
    let m_path = dir(st, cluster).join(format!("{}.masks.json", key(day)));
    let kept: Option<DayDigest> = read_json(&d_path).filter(|d: &DayDigest| d.v == DIGEST_VERSION && d.delay_from == levels.delay_from && d.settled);
    if let Some(d) = kept {
        if !masks {
            return Some(Day { digest: d, masks: None });
        }
        if let Some(m) = read_json::<Masks>(&m_path) {
            return Some(Day { digest: d, masks: Some(m) });
        }
    }
    if !has_files(st, cluster, day) {
        // Nothing was measured that day (or its files are past the 90 days kept): an empty digest, not kept.
        return Some(Day { digest: empty(), masks: masks.then(Masks::new) });
    }
    if !budget.may_read() {
        return None;
    }
    let (d, m) = build(st, cluster, day, levels).finish(true);
    write_json(&d_path, &d);
    write_json(&m_path, &m);
    put_steps(st, cluster, day, &late::step_counts(&m), now);
    Some(Day { digest: d, masks: masks.then_some(m) })
}

fn put_steps(st: &Store, cluster: &str, day: NaiveDate, s: &StepCounts, now: i64) {
    let p = dir(st, cluster).join("steps.json");
    let mut all: BTreeMap<String, StepCounts> = read_json(&p).unwrap_or_default();
    all.insert(key(day), s.clone());
    let oldest = super::store::oldest_kept_day(now);
    all.retain(|k, _| k.as_str() >= oldest.as_str());
    write_json(&p, &all);
}

/// Every settled day's step counts the cluster keeps (`steps.json`), by day.
pub fn kept_steps(st: &Store, cluster: &str) -> BTreeMap<String, StepCounts> {
    read_json(&dir(st, cluster).join("steps.json")).unwrap_or_default()
}

/// A day's step counts: kept for a settled day, else read. `None`: not read within the budget.
pub fn steps(st: &Store, cluster: &str, day: NaiveDate, levels: Levels, now: i64, kept: &BTreeMap<String, StepCounts>, budget: &mut Budget) -> Option<StepCounts> {
    if settled(day, now) {
        if let Some(s) = kept.get(&key(day)) {
            // Kept under another delay line: read again (the late masks depend on it).
            let fresh: Option<DayDigest> = read_json(&dir(st, cluster).join(format!("{}.json", key(day))));
            if fresh.is_some_and(|d| d.delay_from == levels.delay_from && d.v == DIGEST_VERSION) {
                return Some(s.clone());
            }
        }
    }
    let d = load(st, cluster, day, levels, now, true, budget)?;
    Some(late::step_counts(d.masks.as_ref().unwrap_or(&Masks::new())))
}

/// A week's devices late and measured, distinct (`late::union_count`); kept once all seven
/// days are settled. `None`: not read within the budget.
pub fn week_count(st: &Store, cluster: &str, thu: NaiveDate, levels: Levels, now: i64, budget: &mut Budget) -> Option<Count> {
    let days = late::week_days(thu);
    let all_settled = days.iter().all(|d| settled(*d, now));
    let p = dir(st, cluster).join("weeks.json");
    let wkey = format!("{}|{}", key(thu), levels.delay_from);
    if all_settled {
        let kept: BTreeMap<String, Count> = read_json(&p).unwrap_or_default();
        if let Some(c) = kept.get(&wkey) {
            return Some(*c);
        }
    }
    let mut masks = vec![];
    for d in days {
        masks.push(load(st, cluster, d, levels, now, true, budget)?.masks.unwrap_or_default());
    }
    let c = late::union_count(masks.iter());
    if all_settled {
        let mut kept: BTreeMap<String, Count> = read_json(&p).unwrap_or_default();
        kept.insert(wkey, c);
        let oldest = super::store::oldest_kept_day(now);
        kept.retain(|k, _| k.get(..10).is_some_and(|d| d >= oldest.as_str()));
        write_json(&p, &kept);
    }
    Some(c)
}

/// Settled days within the last 90 that have day files and no digest yet, oldest first: what the
/// schedule's tick reads ahead of time, a few at a tick, so the trend's 90 days are ready.
pub fn undigested(st: &Store, cluster: &str, now: i64, levels: Levels, max: usize) -> Vec<NaiveDate> {
    let today = late::ist_date(now);
    let mut out = vec![];
    for back in (1..=89).rev() {
        let d = today - chrono::Duration::days(back);
        if !settled(d, now) {
            continue;
        }
        let kept: Option<DayDigest> = read_json(&dir(st, cluster).join(format!("{}.json", key(d))));
        if kept.is_some_and(|k| k.v == DIGEST_VERSION && k.delay_from == levels.delay_from) || !has_files(st, cluster, d) {
            continue;
        }
        out.push(d);
        if out.len() >= max {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("elasticpro-late-io-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn a_settled_day_is_read_once_and_kept_the_day_being_measured_grows() {
        let dir = tmp("digest");
        let st = Store::new(&dir);
        let lv = Levels::default();
        let day = late::parse_day("2026-12-03").unwrap();
        let (from, to) = late::day_bounds(day);
        let mk = |at: i64, dev: &str, raw: f64| json!({ "measured_at": at, "device": dev, "state": if raw >= 30.0 { "delay" } else { "no_delay" }, "raw_gap_minutes": raw, "extras": {} });
        // Written as the store writes them: one file per process-local day.
        for (at, dev, raw) in [(from + 3_600_000, "a", 40.0), (from + 7_200_000, "b", 1.0)] {
            st.append_measurements("c1", &crate::logdelay::time::local_day_key(at), [mk(at, dev, raw)].into_iter()).unwrap();
        }
        // While the day is being measured: read as it grows.
        let now = from + 3 * 3_600_000;
        let d1 = load(&st, "c1", day, lv, now, true, &mut Budget::unlimited()).unwrap();
        assert_eq!((d1.digest.lines, d1.digest.late.len(), d1.digest.settled), (2, 1, false));
        let at = from + 4 * 3_600_000;
        st.append_measurements("c1", &crate::logdelay::time::local_day_key(at), [mk(at, "b", 50.0)].into_iter()).unwrap();
        let d2 = load(&st, "c1", day, lv, now + 3_600_000, true, &mut Budget::unlimited()).unwrap();
        assert_eq!((d2.digest.lines, d2.digest.late.len()), (3, 2), "only the new line was read");
        // Settled: read whole once and kept; a budget that is spent leaves it pending, not zero.
        let later = to + late::SETTLE_MS;
        assert!(load(&st, "c1", day, lv, later, false, &mut Budget::for_ms(0)).is_none());
        let d3 = load(&st, "c1", day, lv, later, true, &mut Budget::unlimited()).unwrap();
        assert!(d3.digest.settled && d3.digest.measured == 2);
        assert!(st.cluster_path("c1").join("digest").join("2026-12-03.json").is_file());
        let kept = kept_steps(&st, "c1");
        assert_eq!(kept.get("2026-12-03").map(|s| s.day), Some(Count { late: 2, measured: 2 }));
        // A day with no file: empty, nothing kept.
        let none = load(&st, "c1", day - chrono::Duration::days(1), lv, later, false, &mut Budget::unlimited()).unwrap();
        assert_eq!(none.digest.lines, 0);
        let w = week_count(&st, "c1", late::week_of(day), lv, later, &mut Budget::unlimited()).unwrap();
        assert_eq!(w, Count { late: 2, measured: 2 });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
