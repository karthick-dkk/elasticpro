//! Busy clusters (docs/JOBS.md "Busy clusters"): ONE definition of when a cluster is too
//! loaded for background work, built from the signals the product already has.
//!
//! A cluster is busy when any of these holds:
//!
//! * **pool** — its search thread pool queue is over half full, or it rejected more searches
//!   since the last reading (`report::control::pool_pressure`, which reads
//!   `_cat/thread_pool/search`); a reading older than `POOL_FRESH_MS` says nothing any more,
//!   and a calm one ends it;
//! * **slow** — its answers take longer than `fleet::scheduler::SLOW_MS` (8 s): the poller's
//!   `Slowed`, or an answer this process sent for somebody else than a job — a page, the
//!   poller, the task reaper. A job's own searches (volume, log delay, reports: a request sent
//!   from a job's lane) never mark it slow: they are heavy by design, and a job that deferred for
//!   its own slowness never sent the quick answers that end it (0.3.103). Three quick answers end
//!   it, and so does `SLOW_EXPIRE_MS` (10 min) with no fresh slow answer;
//! * **429** — it answered 429 Too Many Requests: the poller's `Throttle` (a backoff), or a
//!   background answer of this process's own, held for its `Retry-After` or `HOLD_429_MS`.
//!
//! `busy` is the predicate; `LoadView` holds what this process saw itself. The poller's state
//! lives in the core: the core publishes its busy clusters to `<data>/job-runs/busy.json`
//! (`PUBLISHED`), which the worker reads, and the worker's own come back in its heartbeat — so
//! each process judges by every signal. Only background work consults this: a person's own
//! request is never held back by it.

use crate::fleet::scheduler::{Slowed, Throttle, ThrottleKind, QUICK_TO_RECOVER, SLOW_MS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// A pool reading older than this says nothing.
pub const POOL_FRESH_MS: u64 = 5 * 60_000;
/// A 429 without `Retry-After` holds the cluster busy this long.
pub const HOLD_429_MS: u64 = 60_000;
/// A slow signal with no fresh slow answer for this long says nothing any more (0.3.103): while a
/// cluster is busy the jobs leave it alone, so the quick answers that would end it may never
/// come from them — before, a cluster slow at 09:00 stayed "busy" for the rest of the day.
pub const SLOW_EXPIRE_MS: u64 = 10 * 60_000;
/// `<data>/job-runs/busy.json`: the core's view, for the worker. Older than this, ignored.
pub const PUBLISHED: &str = "busy.json";
pub const PUBLISHED_FRESH_MS: u64 = 3 * 60_000;

/// One busy cluster, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Busy {
    pub cluster: String,
    /// `pool`, `slow` or `429`.
    pub signal: String,
    pub reason: String,
    /// Unix ms the signal began, when known; null when it is not (a poller backoff).
    pub since: Option<u64>,
}

#[derive(Clone, Debug, Default)]
struct Pool {
    reason: Option<String>,
    since: Option<u64>,
    at: u64,
}

#[derive(Clone, Debug, Default)]
struct Own {
    /// (since, reason, the last slow answer).
    slow: Option<(u64, String, u64)>,
    quick: u32,
    held_429: Option<(u64, u64, String)>,
}

/// What this process saw itself: pool readings and its own background answers.
#[derive(Default)]
pub struct LoadView {
    pool: parking_lot::Mutex<HashMap<String, Pool>>,
    own: parking_lot::Mutex<HashMap<String, Own>>,
}

impl LoadView {
    /// A pool reading: `reason` from `pool_pressure`, `None` for a calm one.
    pub fn note_pool(&self, cluster: &str, reason: Option<String>, now: u64) {
        let mut m = self.pool.lock();
        let p = m.entry(cluster.to_string()).or_default();
        p.since = match (&reason, p.reason.is_some()) {
            (Some(_), true) => p.since,
            (Some(_), false) => Some(now),
            (None, _) => None,
        };
        p.reason = reason;
        p.at = now;
    }

    /// One answer from the cluster: its HTTP status (0 when none), how long it took, and its
    /// `Retry-After` in ms. `own_job`: the request was a job's own (sent from its lane): a 429
    /// still holds the cluster and a quick answer still counts, but its slowness is the job's
    /// heavy search, not the cluster's load, and marks nothing.
    pub fn note_answer(&self, cluster: &str, status: u64, took_ms: u64, retry_after_ms: Option<u64>, own_job: bool, now: u64) {
        if cluster.is_empty() {
            return;
        }
        let mut m = self.own.lock();
        let o = m.entry(cluster.to_string()).or_default();
        if status == 429 {
            let until = now + retry_after_ms.unwrap_or(HOLD_429_MS);
            let since = o.held_429.as_ref().filter(|(_, u, _)| *u > now).map(|(s, _, _)| *s).unwrap_or(now);
            o.held_429 = Some((since, until, "the cluster answered 429 Too Many Requests".into()));
        }
        // Gone stale: a slow answer now starts a new spell, not the old one's.
        if o.slow.as_ref().is_some_and(|(_, _, last)| now.saturating_sub(*last) > SLOW_EXPIRE_MS) {
            o.slow = None;
            o.quick = 0;
        }
        if took_ms > SLOW_MS && !own_job {
            let since = o.slow.as_ref().map(|(s, _, _)| *s).unwrap_or(now);
            o.slow = Some((since, format!("an answer took {:.1} s (over {} s)", took_ms as f64 / 1000.0, SLOW_MS / 1000), now));
            o.quick = 0;
        } else if took_ms <= SLOW_MS && status != 0 && status != 429 && o.slow.is_some() {
            o.quick += 1;
            if o.quick >= QUICK_TO_RECOVER {
                o.slow = None;
                o.quick = 0;
            }
        }
    }

    /// Forget a cluster's own signals (it eased, or for the tests).
    pub fn clear(&self, cluster: &str) {
        self.own.lock().remove(cluster);
        self.pool.lock().remove(cluster);
    }

    /// This process's own signals, as `Busy` lines.
    pub fn own_busy(&self, now: u64) -> Vec<Busy> {
        let mut out = vec![];
        for (c, p) in self.pool.lock().iter() {
            if let Some(r) = p.reason.as_ref().filter(|_| now.saturating_sub(p.at) <= POOL_FRESH_MS) {
                out.push(Busy { cluster: c.clone(), signal: "pool".into(), reason: r.clone(), since: p.since });
            }
        }
        for (c, o) in self.own.lock().iter() {
            if let Some((since, until, r)) = &o.held_429 {
                if *until > now {
                    out.push(Busy { cluster: c.clone(), signal: "429".into(), reason: r.clone(), since: Some(*since) });
                }
            }
            if let Some((since, r, _)) = o.slow.as_ref().filter(|(_, _, last)| now.saturating_sub(*last) <= SLOW_EXPIRE_MS) {
                out.push(Busy { cluster: c.clone(), signal: "slow".into(), reason: r.clone(), since: Some(*since) });
            }
        }
        out
    }
}

/// The one definition: every busy cluster, from the poller's `Slowed` (while its last slow
/// answer is under `SLOW_EXPIRE_MS` old) and `Throttle` (a backoff only: a spent budget is the
/// poller's own appetite, not the cluster's load), and from `others` (this process's own lines,
/// the other process's published ones). One line per cluster: the first signal in the order
/// pool, 429, slow; the earliest `since` known.
pub fn busy(slowed: &HashMap<String, Slowed>, throttle: &HashMap<String, Throttle>, others: &[Busy], now: u64) -> BTreeMap<String, Busy> {
    let mut all: Vec<Busy> = others.to_vec();
    for (c, t) in throttle {
        if t.kind == ThrottleKind::Backoff && t.until > now && t.reason.contains("429") {
            all.push(Busy { cluster: c.clone(), signal: "429".into(), reason: t.reason.clone(), since: None });
        }
    }
    for (c, s) in slowed.iter().filter(|(_, s)| now.saturating_sub(s.last_at) <= SLOW_EXPIRE_MS) {
        all.push(Busy { cluster: c.clone(), signal: "slow".into(), reason: s.reason.clone(), since: Some(s.since) });
    }
    let rank = |s: &str| match s {
        "pool" => 0,
        "429" => 1,
        _ => 2,
    };
    all.sort_by(|a, b| (a.cluster.as_str(), rank(&a.signal)).cmp(&(b.cluster.as_str(), rank(&b.signal))));
    let mut out: BTreeMap<String, Busy> = BTreeMap::new();
    for b in all {
        match out.get_mut(&b.cluster) {
            None => {
                out.insert(b.cluster.clone(), b);
            }
            Some(first) => {
                if let Some(s) = b.since {
                    first.since = Some(first.since.map_or(s, |f| f.min(s)));
                }
            }
        }
    }
    out
}

/// What the core publishes for the worker.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    pub at: u64,
    pub busy: Vec<Busy>,
    /// The clusters the health check cannot reach, with since when (epoch ms): the worker's timers
    /// leave them alone too (docs/JOBS.md "Unreachable clusters"). A file from before 0.3.105 has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unreachable: BTreeMap<String, u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_definition_of_busy() {
        let v = LoadView::default();
        let now = 1_000_000;
        v.note_answer("a", 429, 50, Some(1_000), false, now);
        v.note_answer("b", 200, 9_000, None, false, now);
        v.note_pool("c", Some("n1's search queue is 600 of 1000".into()), now);
        v.note_pool("d", None, now);
        let own = v.own_busy(now);
        let mut slowed = HashMap::new();
        slowed.insert("e".to_string(), Slowed { since: 5, reason: "a request took 9.2 s".into(), level: 1, quick: 0, last_at: now });
        let mut throttle = HashMap::new();
        throttle.insert("f".to_string(), Throttle { kind: ThrottleKind::Backoff, until: now + 5, level: 1, reason: "the cluster answered 429 Too Many Requests; backing off 60 s".into() });
        throttle.insert("g".to_string(), Throttle { kind: ThrottleKind::Budget, until: now + 5, level: 0, reason: "budget".into() });
        let b = busy(&slowed, &throttle, &own, now);
        let names: Vec<&str> = b.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["a", "b", "c", "e", "f"], "a spent budget is not the cluster's load; a calm pool is not busy");
        assert_eq!((b["a"].signal.as_str(), b["a"].since), ("429", Some(now)));
        assert_eq!(b["c"].signal, "pool");
        assert_eq!(b["f"].since, None, "not known, not a guess");
        // The 429 passes with its Retry-After; the slow one after three quick answers.
        assert!(!busy(&HashMap::new(), &HashMap::new(), &v.own_busy(now + 1_001), now + 1_001).contains_key("a"));
        for _ in 0..3 {
            v.note_answer("b", 200, 10, None, false, now);
        }
        assert!(v.own_busy(now).iter().all(|x| x.cluster != "b"));
        // A pool reading too old says nothing.
        assert!(v.own_busy(now + POOL_FRESH_MS + 1).iter().all(|x| x.cluster != "c"));
    }

    /// 0.3.103: production's daytime clusters stayed "busy" all day. A slow spell ends by itself
    /// after `SLOW_EXPIRE_MS` with no fresh slow answer, whether this process's own or the poller's.
    #[test]
    fn slow_expires_without_fresh_evidence() {
        let v = LoadView::default();
        let t0 = 5_000_000;
        v.note_answer("b", 200, 9_000, None, false, t0);
        assert!(v.own_busy(t0 + SLOW_EXPIRE_MS).iter().any(|x| x.cluster == "b" && x.signal == "slow"), "still fresh at the limit");
        assert!(v.own_busy(t0 + SLOW_EXPIRE_MS + 1).iter().all(|x| x.cluster != "b"), "no quick answer came, and it passed anyway");
        // Fresh evidence keeps it, and its `since` is the spell's start.
        v.note_answer("c", 200, 9_000, None, false, t0);
        v.note_answer("c", 200, 9_500, None, false, t0 + 9 * 60_000);
        let c = v.own_busy(t0 + 15 * 60_000).into_iter().find(|x| x.cluster == "c").expect("still slow");
        assert_eq!(c.since, Some(t0));
        // After it lapsed, a slow answer starts a new spell.
        v.note_answer("c", 200, 9_000, None, false, t0 + 40 * 60_000);
        assert_eq!(v.own_busy(t0 + 40 * 60_000).into_iter().find(|x| x.cluster == "c").and_then(|x| x.since), Some(t0 + 40 * 60_000));
        // The poller's Slowed lapses the same way in the one definition.
        let mut slowed = HashMap::new();
        slowed.insert("p".to_string(), Slowed { since: t0, reason: "a request took 9.2 s".into(), level: 1, quick: 0, last_at: t0 });
        assert!(busy(&slowed, &HashMap::new(), &[], t0 + SLOW_EXPIRE_MS).contains_key("p"));
        assert!(!busy(&slowed, &HashMap::new(), &[], t0 + SLOW_EXPIRE_MS + 1).contains_key("p"));
    }

    /// A job's own heavy search (volume, log delay, a report) never marks its cluster slow; a 429
    /// it gets still holds the cluster, and its quick answers still end a spell.
    #[test]
    fn a_jobs_own_searches_do_not_mark_slow() {
        let v = LoadView::default();
        let now = 7_000_000;
        v.note_answer("j", 200, 45_000, None, true, now);
        assert!(v.own_busy(now).is_empty(), "a 45 s job search is the job's, not the cluster's load");
        v.note_answer("j", 429, 50, None, true, now);
        assert_eq!(v.own_busy(now).first().map(|b| b.signal.as_str()), Some("429"), "a 429 is the cluster's own word");
        // A page's slow answer marks it; the job's quick ones end it.
        v.note_answer("k", 200, 9_000, None, false, now);
        for _ in 0..QUICK_TO_RECOVER {
            v.note_answer("k", 200, 300, None, true, now);
        }
        assert!(v.own_busy(now).iter().all(|b| b.cluster != "k"));
        // And a slow job answer does not count as a quick one either.
        v.note_answer("m", 200, 9_000, None, false, now);
        for _ in 0..QUICK_TO_RECOVER {
            v.note_answer("m", 200, 20_000, None, true, now);
        }
        assert!(v.own_busy(now).iter().any(|b| b.cluster == "m"));
    }
}
