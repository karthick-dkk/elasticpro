//! Deciding what to fetch next. Pure bookkeeping over times in milliseconds, with no
//! I/O and no clock of its own, so every rule here — priority, limits, the unreachable
//! and idle rules, the boot spread — is tested by handing it a `now`.

use super::asks::{Answered, AskCounts};
use super::catalogue::{self, Class, Dataset, ALL};
use super::entry::{Body, Entry, Outcome, Reach, ReachState, Status};
use super::policy::{Mode, PlaySchedule, Policy, AUTO_HYBRID_ABOVE};
use std::collections::{HashMap, HashSet};
use tokio::sync::oneshot;

pub type Key = (String, Dataset);

/// Nothing asked for fleet state for this long: only health is polled.
pub const IDLE_MS: u64 = 10 * 60_000;
/// What the Clusters page shows — health and the node figures (disk, heap, CPU) — once read is
/// kept at most this old in the background, whatever the mode and whether anybody is looking (the
/// owner, 0.3.80: the page opened on hour-old figures under hybrid / Client basis with 71
/// clusters). The other datasets keep the mode's rules. The Clusters page itself asks for these
/// every 2 min while it is open (ui/js/pages/clusters.js); 5 min is Play's own pace too.
pub const KEEP_FRESH: [Dataset; 2] = [Dataset::Health, Dataset::Nodes];
pub const KEEP_FRESH_MS: u64 = 5 * 60_000;
/// One person may ask for the same dataset of the same cluster once in this long.
pub const REFRESH_EVERY_MS: u64 = 10_000;
/// A write is followed by a re-read this long after it, so the cluster has applied it.
pub const AFTER_WRITE_MS: u64 = 3_000;
/// How long Play counts as watching a cluster's datasets after its last ask. Play asks at
/// least once a minute (ui/js/pages/play.js `minute`), so three missed asks end it.
pub const PLAY_WATCH_MS: u64 = 3 * 60_000;
/// A reading may be stamped this far after `now` (two clocks on one host) and still hold the gap.
pub const CLOCK_SLACK_MS: u64 = 1_000;

pub const PRIO_USER: u8 = 0;
pub const PRIO_DUE: u8 = 1;
pub const PRIO_BACKGROUND: u8 = 2;

/// The policy as the scheduler runs it: `Policy` resolved to numbers, plus the cache
/// bound, which is a property of this process rather than of the fleet.
#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    pub health_secs: u64,
    pub intervals: HashMap<Dataset, u64>,
    pub watch_ms: u64,
    pub timeout_ms: u64,
    pub tunnel_timeout_ms: u64,
    /// 0 = no cap.
    pub budget_per_min: u64,
    pub global: usize,
    pub per_cluster: usize,
    pub per_jump: usize,
    /// The emergency stop: asked for, and when it lifts itself (see `stopped`).
    pub paused_all: bool,
    pub paused_until: u64,
    /// Every body the cache holds, together, at most: `memory::budget().cache_bytes`.
    pub cache_bytes: usize,
    /// Duplicate requests: a dataset answered less than this long ago is not fetched again
    /// (`State::gap_until`). The policy's `minGapSec`.
    pub gap_ms: u64,
    /// What Play keeps going while a display watches (`State::play_watched`).
    pub play: PlaySchedule,
}

impl Config {
    pub fn from_env() -> Config {
        Config::from_policy(&Policy::shipped())
    }

    /// The policy as it runs: with what config.txt manages put over it (`Policy::with_managed`).
    pub fn from_policy(p: &Policy) -> Config {
        let p = p.clone().with_managed(crate::settings::get()).0;
        Config {
            mode: p.mode,
            health_secs: p.interval_secs(Dataset::Health),
            intervals: ALL.iter().map(|d| (*d, p.interval_secs(*d))).collect(),
            watch_ms: p.watch_minutes * 60_000,
            timeout_ms: p.timeout_ms,
            tunnel_timeout_ms: p.tunnel_timeout_ms,
            budget_per_min: p.budget_per_cluster_per_min,
            global: p.concurrency.global,
            per_cluster: p.concurrency.per_cluster,
            per_jump: p.concurrency.tunnel,
            paused_all: p.paused.all,
            paused_until: p.paused.until,
            cache_bytes: crate::memory::budget().cache_bytes,
            gap_ms: p.min_gap_sec * 1000,
            play: p.play,
        }
    }

    pub fn interval(&self, ds: Dataset) -> u64 {
        self.intervals.get(&ds).copied().unwrap_or_else(|| ds.default_interval_secs(self.health_secs))
    }

    pub fn stale_after_ms(&self, ds: Dataset) -> u64 {
        ds.stale_after_ms(self.interval(ds))
    }

    /// The mode actually running for a core that knows `clusters` clusters: `auto` is
    /// background for a small fleet and hybrid above `AUTO_HYBRID_ABOVE`; any other mode
    /// is itself. Never `Auto`.
    pub fn resolved_mode(&self, clusters: usize) -> Mode {
        match self.mode {
            Mode::Auto if clusters > AUTO_HYBRID_ABOVE => Mode::Hybrid,
            Mode::Auto => Mode::Background,
            m => m,
        }
    }

    /// How the mode treats a dataset: fetched on the schedule, or only while watched.
    pub fn effective_class(&self, ds: Dataset, clusters: usize) -> Class {
        match self.resolved_mode(clusters) {
            Mode::Auto | Mode::Background => ds.class(),
            Mode::Hybrid if ds == Dataset::Health => Class::Background,
            Mode::Hybrid | Mode::OnDemand => Class::OnDemand,
        }
    }

    /// Whether the emergency stop holds at `now`. It has an end, and past it nothing is
    /// stopped even before the policy is rewritten to say so.
    pub fn stopped(&self, now: u64) -> bool {
        self.paused_all && now < self.paused_until
    }
}

/// A cluster the poller is holding back from, and why. `Budget`: it had its minute's worth
/// of requests, so due fetches wait for the window to pass. `Backoff`: it answered 429 or
/// timed out, so it is left alone for a minute, doubling each time, up to ten. A person's
/// ask still goes either way — the cap is on the poller's own appetite.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Throttle {
    pub kind: ThrottleKind,
    pub until: u64,
    pub reason: String,
    pub level: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ThrottleKind {
    Budget,
    Backoff,
}

/// One request answered in more than this, a timeout, or a 429 marks a cluster slowed.
pub const SLOW_MS: u64 = 8_000;
/// This many quick answers in a row and a slowed cluster is back to normal.
pub const QUICK_TO_RECOVER: u32 = 3;
/// A slowed cluster's intervals double per level (2×, 4×, …), but stretch no further than
/// this — or than the interval itself, when that is already longer.
pub const SLOW_INTERVAL_MAX_MS: u64 = 10 * 60_000;
/// The gate counts as busy when a request has waited this long for a slot…
pub const BUSY_WAIT_MS: u64 = 5_000;

/// A cluster that answers slowly, handled without anybody deciding to: one request at a
/// time, its intervals stretched, and pages served what the cache holds instead of being
/// held for a fresh answer. `QUICK_TO_RECOVER` quick answers in a row end it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Slowed {
    pub since: u64,
    pub reason: String,
    pub level: u32,
    pub quick: u32,
    /// The last slow answer: the busy rule (`jobs::load::busy`) stops counting it
    /// `jobs::load::SLOW_EXPIRE_MS` after this.
    pub last_at: u64,
}

pub const BACKOFF_FIRST_MS: u64 = 60_000;
pub const BACKOFF_MAX_MS: u64 = 10 * 60_000;
pub const BUDGET_WINDOW_MS: u64 = 60_000;

/// What the planner needs to know about a cluster.
#[derive(Clone, Debug)]
pub struct SpecLite {
    pub id: String,
    pub via: Option<String>,
    /// Datasets switched off for this cluster (Edit cluster › Collection, `collection.rs`): never
    /// fetched, neither by the poller nor for a person's ask.
    pub off: Vec<Dataset>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Candidate {
    pub prio: u8,
    pub due: u64,
    pub cluster: String,
    pub dataset: Dataset,
}

#[derive(Default)]
pub struct State {
    pub seq: u64,
    pub entries: HashMap<Key, Entry>,
    pub reach: HashMap<String, Reach>,
    /// Last time somebody asked for an on-demand dataset.
    pub watched: HashMap<Key, u64>,
    /// Asked for by a person (or made stale by a write): run at priority 0, not before.
    pub pending: HashMap<Key, u64>,
    /// Running now, with the jump host each goes through, so finishing can give back
    /// that jump host's slot.
    pub inflight: HashMap<Key, Option<String>>,
    pub waiters: HashMap<Key, Vec<oneshot::Sender<()>>>,
    pub running: usize,
    pub running_cluster: HashMap<String, usize>,
    pub running_jump: HashMap<String, usize>,
    /// When a cluster's datasets first come due, from the boot spread.
    pub first_due: HashMap<String, u64>,
    pub last_activity: u64,
    /// Whether any cluster has been known yet. Until one is, nothing is pruned: the
    /// desktop app starts unprimed, and its restored cache must survive until it is.
    pub seen_clusters: bool,
    pub refresh_rl: HashMap<(String, String, Dataset), u64>,
    /// Clusters the poller is holding back from; see `Throttle`.
    pub throttle: HashMap<String, Throttle>,
    /// When the poller started fetches on each cluster in the budget window, with the
    /// number of requests each fetch costs — the dataset's query count, so a repository
    /// listing counts as one though it fans out per repository; an estimate, said so.
    pub starts: HashMap<String, std::collections::VecDeque<(u64, u64)>>,
    /// Clusters answering slowly; see `Slowed`.
    pub slowed: HashMap<String, Slowed>,
    /// Since when the gate has been busy enough that the poller's own work waits, so the
    /// people asking go first. `None`: not busy.
    pub busy_since: Option<u64>,
    /// Last time a Play display asked for this dataset (`REFRESH {watcher: "play"}`): Play
    /// watches it for `PLAY_WATCH_MS`, at the policy's Play interval.
    pub play_watched: HashMap<Key, u64>,
    /// Re-reads a write asked for (`fleet_invalidate`): the reading the cache holds predates
    /// the write, so the gap does not hold them. Gone when the re-read starts.
    pub after_write: HashSet<Key>,
    /// What every ask came to over the last hour (Request Centre): sent, answered from a
    /// reading inside the gap, joined one already on its way, or served what was held.
    pub asks: AskCounts,
}

/// What `State::housekeep` removed (or, on a dry run, would).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StateSweep {
    pub throttles: usize,
    pub budget_windows: usize,
    pub watched: usize,
    pub refresh_limits: usize,
    pub running_counters: usize,
}

/// Whether a failure is the cluster asking to be left alone: 429, or a timeout.
pub fn backoff_reason(err: &serde_json::Value) -> Option<&'static str> {
    if err.get("status").and_then(serde_json::Value::as_u64) == Some(429) {
        return Some("the cluster answered 429 Too Many Requests");
    }
    let kind = err.get("kind").and_then(serde_json::Value::as_str).unwrap_or("");
    let msg = err.get("message").and_then(serde_json::Value::as_str).unwrap_or("");
    if kind == "timeout" || msg.to_ascii_lowercase().contains("timed out") || msg.to_ascii_lowercase().contains("timeout") {
        return Some("the request timed out");
    }
    None
}

impl State {
    /// Leave a cluster alone for a minute, doubling each time it happens again, up to ten.
    pub fn back_off(&mut self, cluster: &str, now: u64, why: &str) {
        let level = match self.throttle.get(cluster) {
            Some(t) if t.kind == ThrottleKind::Backoff => t.level + 1,
            _ => 1,
        };
        let wait = (BACKOFF_FIRST_MS << (level - 1).min(4)).min(BACKOFF_MAX_MS);
        self.throttle.insert(cluster.to_string(), Throttle {
            kind: ThrottleKind::Backoff, until: now + wait, level,
            reason: format!("{why}; backing off {} s", wait / 1000),
        });
    }

    /// What one fetch said about the cluster's speed: `slow` names why it counts as slow
    /// (a request over `SLOW_MS`, a timeout, a 429), `None` a quick answer — or a failure
    /// that says nothing about speed, when `answered` is false.
    pub fn note_speed(&mut self, cluster: &str, slow: Option<String>, answered: bool, now: u64) {
        match slow {
            Some(reason) => {
                let s = self.slowed.entry(cluster.to_string())
                    .or_insert(Slowed { since: now, reason: String::new(), level: 0, quick: 0, last_at: now });
                s.level = (s.level + 1).min(4);
                s.last_at = now;
                s.reason = reason;
                s.quick = 0;
            }
            None if answered => {
                if let Some(s) = self.slowed.get_mut(cluster) {
                    s.quick += 1;
                    if s.quick >= QUICK_TO_RECOVER {
                        self.slowed.remove(cluster);
                    }
                }
            }
            None => {}
        }
    }

    /// `interval_ms` as it runs for this cluster: as is, or stretched while it is slowed.
    pub fn interval_for(&self, cluster: &str, interval_ms: u64) -> u64 {
        match self.slowed.get(cluster) {
            Some(s) => (interval_ms << s.level.min(4)).min(SLOW_INTERVAL_MAX_MS.max(interval_ms)),
            None => interval_ms,
        }
    }

    /// The gate's load decides whether the poller's own work goes this tick. Busy — the
    /// queue half full, or somebody waiting `BUSY_WAIT_MS` for a slot — and only what a
    /// person asked for is kept; busy stays until the queue has drained. Returns what goes.
    pub fn shed(&mut self, cands: Vec<Candidate>, queued: usize, oldest_wait_ms: u64, queue_max: usize, now: u64) -> Vec<Candidate> {
        if queued >= (queue_max / 2).max(1) || oldest_wait_ms >= BUSY_WAIT_MS {
            self.busy_since.get_or_insert(now);
        } else if queued == 0 {
            self.busy_since = None;
        }
        if self.busy_since.is_none() {
            return cands;
        }
        cands.into_iter().filter(|c| c.prio == PRIO_USER).collect()
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub fn reach_state(&self, cluster: &str) -> ReachState {
        self.reach.get(cluster).map(|r| r.state).unwrap_or(ReachState::Unknown)
    }

    pub fn idle(&self, now: u64) -> bool {
        now.saturating_sub(self.last_activity) > IDLE_MS
    }

    /// Duplicate requests: when the gap after this dataset's last answer ends, or `None`
    /// when no answer holds one — never answered, or a write made the reading out of date.
    /// The one definition: the planner, `CLUSTER_DATASET` and `REFRESH` all ask it.
    ///
    /// The clock is the wall's: a reading stamped later than `now` (the clock stepped back,
    /// NTP) holds nothing, rather than everything for the length of the step plus the gap.
    pub fn gap_until(&self, key: &Key, gap_ms: u64, now: u64) -> Option<u64> {
        if gap_ms == 0 || self.after_write.contains(key) {
            return None;
        }
        self.entries.get(key)?.fetched_at.filter(|t| *t <= now + CLOCK_SLACK_MS).map(|t| t + gap_ms)
    }

    /// Whether the gap holds this dataset at `now`.
    pub fn within_gap(&self, key: &Key, gap_ms: u64, now: u64) -> bool {
        self.gap_until(key, gap_ms, now).is_some_and(|g| now < g)
    }

    /// Whether a Play display watches this dataset now.
    pub fn play_watching(&self, key: &Key, now: u64) -> bool {
        self.play_watched.get(key).is_some_and(|t| now.saturating_sub(*t) < PLAY_WATCH_MS)
    }

    /// Ask for a dataset at priority 0, no earlier than `at`. An earlier ask wins.
    pub fn request(&mut self, key: Key, at: u64) {
        let e = self.pending.entry(key).or_insert(at);
        *e = (*e).min(at);
    }

    /// Ask for a dataset that somebody is holding a request open for: at priority 0 and
    /// ahead of every other ask. A Refresh on a large fleet queues hundreds of fetches at
    /// priority 0; a page waiting on one answer behind them waited out its whole timeout,
    /// and then showed "still being fetched" for the length of the backlog.
    pub fn request_first(&mut self, key: Key) {
        self.request(key, 0);
    }

    /// Everything due now, best first. Assigns the boot spread to clusters seen for the
    /// first time, which is the only thing it changes.
    pub fn plan(&mut self, specs: &[SpecLite], now: u64, backing_off: &HashSet<String>, cfg: &Config) -> Vec<Candidate> {
        let mut new: Vec<&str> = specs.iter().map(|s| s.id.as_str()).filter(|id| !self.first_due.contains_key(*id)).collect();
        new.sort();
        let n = new.len();
        for (i, id) in new.into_iter().enumerate() {
            self.first_due.insert(id.to_string(), now + catalogue::boot_offset_ms(i, n));
        }
        let idle = self.idle(now);
        let mut out = vec![];
        // Stopped: nothing new starts, a person's ask included — it stays pending and runs
        // when the stop ends. What is in flight finishes on its own.
        if cfg.stopped(now) {
            return out;
        }
        self.throttle.retain(|_, t| t.until > now);
        let throttled: HashSet<&str> = self.throttle.keys().map(String::as_str).collect();
        let clusters = specs.len();
        for s in specs {
            let unreachable = self.reach_state(&s.id) == ReachState::Unreachable;
            let via_down = s.via.as_ref().is_some_and(|v| backing_off.contains(v));
            let first = self.first_due.get(&s.id).copied().unwrap_or(now);
            for ds in ALL {
                let key = (s.id.clone(), ds);
                if self.inflight.contains_key(&key) {
                    continue;
                }
                // Switched off for this cluster (Edit cluster › Collection): never asked, a
                // person's ask included — the page says it is switched off, and where.
                if s.off.contains(&ds) {
                    self.pending.remove(&key);
                    // Whoever waits for it is answered now, with what the cache holds (nothing).
                    self.waiters.remove(&key);
                    continue;
                }
                // A person asked. Still only health for a cluster that does not answer:
                // the request stays pending and runs once it does.
                // The gap: answered less than `gap_ms` ago, so nothing goes until it passes
                // — an ask waiting meanwhile goes then (unless a write asked for it).
                let gap = self.gap_until(&key, cfg.gap_ms, now);
                let held = gap.is_some_and(|g| now < g);
                if let Some(at) = self.pending.get(&key) {
                    if *at <= now && (!unreachable || ds == Dataset::Health) {
                        if !held {
                            out.push(Candidate { prio: PRIO_USER, due: *at, cluster: s.id.clone(), dataset: ds });
                        }
                        continue;
                    }
                }
                // The tunnel says so itself, and every request through it would fail fast.
                if via_down {
                    continue;
                }
                // Held back (budget spent, or backing off after a 429 / timeout): the poller
                // waits; the person's ask above has already gone through.
                if throttled.contains(s.id.as_str()) {
                    continue;
                }
                let entry = self.entries.get(&key);
                let on_demand = cfg.effective_class(ds, clusters) == Class::OnDemand;
                let (prio, due) = if unreachable {
                    // Probing a cluster that is down is the poller going there on its own,
                    // which under on-demand it never does: health comes back when asked.
                    if ds != Dataset::Health || on_demand {
                        continue;
                    }
                    (PRIO_BACKGROUND, self.reach.get(&s.id).and_then(|r| r.next_probe_at).unwrap_or(now))
                } else if idle && ds != Dataset::Health
                    && !(KEEP_FRESH.contains(&ds) && entry.is_some_and(|e| e.attempted_at.or(e.fetched_at).is_some()))
                {
                    continue;
                } else {
                    // Who wants it, and how often: the schedule (background) or a page that
                    // watches it, at the policy's interval; a Play display, at the Play
                    // interval. The soonest of them decides — the faster watcher's pace.
                    let mut best: Option<(u8, u64)> = None;
                    let mut offer = |p: u8, d: u64| {
                        if best.is_none_or(|(_, bd)| d < bd) {
                            best = Some((p, d));
                        }
                    };
                    if on_demand {
                        let watched = self.watched.get(&key).is_some_and(|t| now.saturating_sub(*t) < cfg.watch_ms);
                        if watched && entry.is_some() {
                            offer(PRIO_DUE, entry.and_then(|e| e.next_due).unwrap_or(now));
                        }
                    } else {
                        offer(PRIO_BACKGROUND, entry.and_then(|e| e.next_due).unwrap_or(0).max(first));
                    }
                    // The floor for what the Clusters page shows: once read (a page asked for it),
                    // at most 5 min old. A shorter interval is the schedule's business (background
                    // mode runs it above); the floor never speeds a dataset past 5 min — Play's own
                    // pace. Never read: nothing (a fresh core under Client basis still sends nothing
                    // until a page asks). From the last attempt, stretched like any interval while slowed.
                    if let (true, Some(last)) = (KEEP_FRESH.contains(&ds), entry.and_then(|e| e.attempted_at.or(e.fetched_at))) {
                        let every = self.interval_for(&s.id, KEEP_FRESH_MS);
                        offer(PRIO_BACKGROUND, last + every);
                    }
                    if let (true, Some(iv)) = (self.play_watching(&key, now), cfg.play.interval_secs(ds)) {
                        // From the last attempt, so a cluster that keeps failing is not asked
                        // every tick; stretched like any interval while the cluster is slowed.
                        let last = entry.and_then(|e| e.attempted_at.or(e.fetched_at));
                        offer(PRIO_DUE, last.map_or(first, |t| t + self.interval_for(&s.id, iv * 1000)));
                    }
                    match best {
                        Some(b) => b,
                        None => continue,
                    }
                };
                let due = gap.map_or(due, |g| due.max(g));
                if due <= now {
                    out.push(Candidate { prio, due, cluster: s.id.clone(), dataset: ds });
                }
            }
        }
        out.sort();
        out
    }

    /// The candidates the limits allow to start now, marked as running.
    pub fn take(&mut self, cands: Vec<Candidate>, specs: &[SpecLite], cfg: &Config, now: u64) -> Vec<Candidate> {
        let via: HashMap<&str, Option<&String>> = specs.iter().map(|s| (s.id.as_str(), s.via.as_ref())).collect();
        let mut out = vec![];
        for c in cands {
            if self.running >= cfg.global {
                break;
            }
            let key = (c.cluster.clone(), c.dataset);
            if self.inflight.contains_key(&key) {
                continue;
            }
            // The budget: the poller's own fetches wait once a cluster has had its minute's
            // worth; a person's ask goes anyway, which is why the cap is soft.
            let cost = (c.dataset.queries(None).len() as u64).max(1);
            if cfg.budget_per_min > 0 && c.prio != PRIO_USER {
                let q = self.starts.entry(c.cluster.clone()).or_default();
                while q.front().is_some_and(|(t, _)| now.saturating_sub(*t) >= BUDGET_WINDOW_MS) {
                    q.pop_front();
                }
                let spent: u64 = q.iter().map(|(_, n)| n).sum();
                if spent + cost > cfg.budget_per_min {
                    let until = q.front().map(|(t, _)| t + BUDGET_WINDOW_MS).unwrap_or(now + BUDGET_WINDOW_MS);
                    self.throttle.entry(c.cluster.clone()).or_insert(Throttle {
                        kind: ThrottleKind::Budget, until, level: 0,
                        reason: format!("budget: {spent} requests in the last minute, the policy allows {}", cfg.budget_per_min),
                    });
                    continue;
                }
            }
            // A slowed cluster gets one request at a time, whatever the policy allows.
            let per_cluster = if self.slowed.contains_key(&c.cluster) { 1 } else { cfg.per_cluster };
            if self.running_cluster.get(&c.cluster).copied().unwrap_or(0) >= per_cluster {
                continue;
            }
            let v = via.get(c.cluster.as_str()).copied().flatten();
            if let Some(v) = v {
                if self.running_jump.get(v).copied().unwrap_or(0) >= cfg.per_jump {
                    continue;
                }
                *self.running_jump.entry(v.clone()).or_default() += 1;
            }
            *self.running_cluster.entry(c.cluster.clone()).or_default() += 1;
            self.running += 1;
            if c.prio == PRIO_USER {
                self.pending.remove(&key);
                self.after_write.remove(&key);
            }
            self.asks.note(c.dataset.name(), Answered::Sent, now);
            if cfg.budget_per_min > 0 {
                self.starts.entry(c.cluster.clone()).or_default().push_back((now, cost));
            }
            self.inflight.insert(key, v.cloned());
            out.push(c);
        }
        out
    }

    /// Record what a fetch produced. Returns the waiters to wake and whether reach
    /// changed, so the caller can announce both after letting go of the lock.
    pub fn complete(
        &mut self,
        key: &Key,
        outcome: Outcome,
        took_ms: u64,
        now: u64,
        cfg: &Config,
        rand: &mut dyn FnMut(u64) -> u64,
    ) -> (Vec<oneshot::Sender<()>>, bool) {
        let via = self.inflight.remove(key).flatten();
        self.running = self.running.saturating_sub(1);
        if let Some(n) = self.running_cluster.get_mut(&key.0) {
            *n = n.saturating_sub(1);
        }
        if let Some(n) = via.and_then(|v| self.running_jump.get_mut(&v)) {
            *n = n.saturating_sub(1);
        }
        let ds = key.1;
        let interval = self.interval_for(&key.0, cfg.interval(ds) * 1000);
        let seq = self.next_seq();
        let e = self.entries.entry(key.clone()).or_insert_with(|| Entry::never(cfg.stale_after_ms(ds), None));
        e.seq = seq;
        e.attempted_at = Some(now);
        e.took_ms = Some(took_ms);
        e.stale_after_ms = cfg.stale_after_ms(ds);
        let mut back_off: Option<&'static str> = None;
        let mut end_backoff = false;
        let (answered, err) = match outcome {
            Outcome::Answered(map) => {
                // Held as text from here on (see `Body`); the parsed map goes with this scope.
                e.data = Some(Body::from_value(&serde_json::Value::Object(map)));
                e.status = Status::Ok;
                e.fetched_at = Some(now);
                e.error = None;
                e.failures = 0;
                e.next_due = Some(now + rand(interval));
                end_backoff = true;
                (true, None)
            }
            Outcome::Failed(err) => {
                // The data and its fetchedAt stay what they were: the last good answer,
                // labelled with its own age.
                e.status = Status::Error;
                e.error = Some(err.clone());
                e.failures += 1;
                back_off = backoff_reason(&err);
                // Backing off, not hurrying: a cluster that timed out is not helped by
                // being asked again sooner. Up to four intervals.
                let k = 1u64 << (e.failures - 1).min(2);
                e.next_due = Some(now + rand(interval * k));
                (false, Some(err))
            }
        };
        // Decided while the entry was borrowed, applied now that it is not.
        if let Some(why) = back_off {
            self.back_off(&key.0, now, why);
        }
        // An answer ends a backoff; a spent budget runs out on its own.
        if end_backoff && self.throttle.get(&key.0).is_some_and(|t| t.kind == ThrottleKind::Backoff) {
            self.throttle.remove(&key.0);
        }
        let mut reach_changed = false;
        if ds == Dataset::Health {
            let r = self.reach.entry(key.0.clone()).or_default();
            if answered {
                let was = r.state;
                if was != ReachState::Reachable || r.failures > 0 {
                    reach_changed = true;
                }
                if was != ReachState::Reachable {
                    r.state = ReachState::Reachable;
                    r.since = Some(now);
                }
                r.failures = 0;
                r.last_error = None;
                r.next_probe_at = None;
                r.last_failed_at = None;
                // Back from unreachable: everything it has is out of date, so all of it
                // comes due now rather than one interval after it was last read.
                if was == ReachState::Unreachable {
                    for d in ALL.iter().filter(|d| d.class() == Class::Background && **d != Dataset::Health) {
                        if let Some(x) = self.entries.get_mut(&(key.0.clone(), *d)) {
                            x.next_due = Some(now);
                        }
                    }
                }
            } else {
                reach_changed = true;
                if r.state != ReachState::Unreachable {
                    r.state = ReachState::Unreachable;
                    r.since = Some(now);
                }
                r.failures += 1;
                r.last_failed_at = Some(now);
                r.last_error = err;
                let probe = now + rand(catalogue::UNREACHABLE_PROBE_MS);
                r.next_probe_at = Some(probe);
                if let Some(x) = self.entries.get_mut(key) {
                    x.next_due = Some(probe);
                }
            }
            if reach_changed {
                let s = self.next_seq();
                if let Some(r) = self.reach.get_mut(&key.0) {
                    r.seq = s;
                }
            }
        }
        (self.waiters.remove(key).unwrap_or_default(), reach_changed)
    }

    /// What every entry costs together, by `Entry::cost`.
    pub fn total_cost(&self) -> usize {
        self.entries.values().map(Entry::cost).sum()
    }

    /// Bring the cache within `limit` bytes. Everything counts — the budget is what the
    /// process holds, and background bodies are most of it on a large fleet — but not
    /// everything goes first:
    ///   1. on-demand bodies (index and shard lists, verbose snapshots), least recently
    ///      read first, removed outright: nobody is looking, and asking again fetches it;
    ///   2. then background bodies other than health, the least recently read or fetched
    ///      first. The entry stays, with its schedule, as `never` and an `evicted` error
    ///      that says why: removing it would make it due at once and fetched straight back
    ///      into a cache that has no room for it.
    ///   3. Health never: it is a few hundred bytes a cluster, and it is what the overview,
    ///      the strip and Alerts are made of.
    ///
    /// Nothing in flight is touched. Returns how many background bodies went, which the
    /// caller reports: that means the budget is too small for the fleet.
    pub fn evict(&mut self, limit: usize) -> usize {
        let mut total = self.total_cost();
        if total <= limit {
            return 0;
        }
        let mut order: Vec<(u8, u64, Key)> = self
            .entries
            .iter()
            .filter(|(k, e)| k.1 != Dataset::Health && e.data.is_some() && !self.inflight.contains_key(*k))
            .map(|(k, e)| (u8::from(k.1.class() != Class::OnDemand), e.last_read.max(e.fetched_at.unwrap_or(0)), k.clone()))
            .collect();
        order.sort();
        let mut background = 0;
        for (rank, _, k) in order {
            if total <= limit {
                break;
            }
            if rank == 0 {
                if let Some(e) = self.entries.remove(&k) {
                    total = total.saturating_sub(e.cost());
                }
                continue;
            }
            let seq = self.next_seq();
            if let Some(e) = self.entries.get_mut(&k) {
                let freed = e.data.take().map_or(0, |b| b.len());
                total = total.saturating_sub(freed);
                e.status = Status::Never;
                e.fetched_at = None;
                e.seq = seq;
                e.error = Some(serde_json::json!({
                    "kind": "evicted",
                    "message": "dropped from the fleet cache to stay within its memory budget (ELASTICPRO_CACHE_MB, or a quarter of the container's limit); fetched again when due or when asked",
                    "query": k.1.name(),
                }));
                background += 1;
            }
        }
        background
    }

    /// Housekeeping: drop bookkeeping that can no longer matter — marks, limiters and counters
    /// of clusters that are not in `known` (when it is given), and entries whose time has
    /// passed. Nothing that holds a cached body or a pending ask is touched; `prune` and
    /// `evict` own those. With `dry_run` it only counts.
    pub fn housekeep(&mut self, known: Option<&HashSet<String>>, now: u64, watch_ms: u64, dry_run: bool) -> StateSweep {
        let gone = |c: &String| known.is_some_and(|k| !k.contains(c));
        let mut out = StateSweep::default();
        let throttles: Vec<String> = self.throttle.iter().filter(|(c, t)| gone(c) || t.until <= now).map(|(c, _)| c.clone()).collect();
        let windows: Vec<String> = self.starts.iter()
            .filter(|(c, q)| gone(c) || q.back().is_none_or(|(t, _)| now.saturating_sub(*t) >= BUDGET_WINDOW_MS))
            .map(|(c, _)| c.clone()).collect();
        let watched: Vec<Key> = self.watched.iter()
            .filter(|((c, _), t)| gone(c) || now.saturating_sub(**t) >= watch_ms)
            .map(|(k, _)| k.clone()).collect();
        let limits: Vec<(String, String, Dataset)> = self.refresh_rl.iter()
            .filter(|((_, c, _), t)| gone(c) || now.saturating_sub(**t) >= REFRESH_EVERY_MS)
            .map(|(k, _)| k.clone()).collect();
        let play: Vec<Key> = self.play_watched.iter()
            .filter(|((c, _), t)| gone(c) || now.saturating_sub(**t) >= PLAY_WATCH_MS)
            .map(|(k, _)| k.clone()).collect();
        let idle_counts = self.running_cluster.values().filter(|n| **n == 0).count()
            + self.running_jump.values().filter(|n| **n == 0).count();
        out.throttles = throttles.len();
        out.budget_windows = windows.len();
        out.watched = watched.len() + play.len();
        out.refresh_limits = limits.len();
        out.running_counters = idle_counts;
        if !dry_run {
            for c in &throttles { self.throttle.remove(c); }
            for c in &windows { self.starts.remove(c); }
            for k in &watched { self.watched.remove(k); }
            for k in &play { self.play_watched.remove(k); }
            self.asks.prune(now);
            for k in &limits { self.refresh_rl.remove(k); }
            self.running_cluster.retain(|_, n| *n > 0);
            self.running_jump.retain(|_, n| *n > 0);
            self.slowed.retain(|c, _| !gone(c));
        }
        out
    }

    /// Forget clusters that are no longer configured. Returns their ids.
    pub fn prune(&mut self, keep: &HashSet<String>) -> Vec<String> {
        let mut gone: HashSet<String> = HashSet::new();
        for (c, _) in self.entries.keys() {
            if !keep.contains(c) {
                gone.insert(c.clone());
            }
        }
        for c in self.reach.keys().chain(self.first_due.keys()).chain(self.slowed.keys()) {
            if !keep.contains(c) {
                gone.insert(c.clone());
            }
        }
        if gone.is_empty() {
            return vec![];
        }
        self.entries.retain(|(c, _), _| keep.contains(c));
        self.reach.retain(|c, _| keep.contains(c));
        self.first_due.retain(|c, _| keep.contains(c));
        self.watched.retain(|(c, _), _| keep.contains(c));
        self.play_watched.retain(|(c, _), _| keep.contains(c));
        self.after_write.retain(|(c, _)| keep.contains(c));
        self.pending.retain(|(c, _), _| keep.contains(c));
        self.refresh_rl.retain(|(_, c, _), _| keep.contains(c));
        self.slowed.retain(|c, _| keep.contains(c));
        gone.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    fn cfg() -> Config {
        Config { cache_bytes: 1 << 20, ..Config::from_policy(&Policy::classic()) }
    }
    fn with_mode(mode: Mode) -> Config {
        Config { mode, ..cfg() }
    }
    fn specs(n: usize) -> Vec<SpecLite> {
        (0..n).map(|i| SpecLite { id: format!("c{i:02}"), via: None, off: vec![] }).collect()
    }
    fn same(x: u64) -> u64 {
        x
    }
    fn answered() -> Outcome {
        Outcome::Answered(Map::new())
    }
    fn failed() -> Outcome {
        Outcome::Failed(json!({ "kind": "connection_refused", "message": "refused" }))
    }
    fn active(now: u64) -> State {
        State { last_activity: now, ..State::default() }
    }

    #[test]
    fn new_clusters_are_spread_over_the_boot_window() {
        let mut st = active(0);
        let s = specs(4);
        let first = st.plan(&s, 0, &HashSet::new(), &cfg());
        // At t=0 only the first cluster is due.
        assert!(first.iter().all(|c| c.cluster == "c00"), "{first:?}");
        assert_eq!(first.len(), 7, "every background dataset of it: {first:?}");
        assert_eq!(st.first_due["c01"], 45_000);
        let later = st.plan(&s, 45_000, &HashSet::new(), &cfg());
        assert!(later.iter().any(|c| c.cluster == "c01"));
        assert!(!later.iter().any(|c| c.cluster == "c02"));
    }

    #[test]
    fn a_person_goes_first_then_due_then_background() {
        let mut st = active(1_000_000);
        let s = specs(1);
        st.first_due.insert("c00".into(), 0);
        // indices watched and due -> priority 1; nodes background -> 2; policies asked -> 0.
        st.entries.insert(("c00".into(), Dataset::Indices), Entry { next_due: Some(0), ..Entry::never(1, None) });
        st.watched.insert(("c00".into(), Dataset::Indices), 1_000_000);
        st.request(("c00".into(), Dataset::Policies), 999_000);
        let plan = st.plan(&s, 1_000_000, &HashSet::new(), &cfg());
        assert_eq!((plan[0].prio, plan[0].dataset), (PRIO_USER, Dataset::Policies));
        assert_eq!((plan[1].prio, plan[1].dataset), (PRIO_DUE, Dataset::Indices));
        assert!(plan[2..].iter().all(|c| c.prio == PRIO_BACKGROUND));
        // An unwatched on-demand dataset is never polled.
        assert!(!plan.iter().any(|c| c.dataset == Dataset::Shards));
    }

    #[test]
    fn somebody_waiting_goes_ahead_of_a_fleet_refresh() {
        let mut st = active(1_000_000);
        let s = specs(40);
        for x in &s {
            st.first_due.insert(x.id.clone(), 0);
            // A Refresh of the whole fleet, asked a while ago.
            for d in [Dataset::Health, Dataset::Nodes, Dataset::Policies] {
                st.request((x.id.clone(), d), 990_000);
            }
        }
        // Then a page opens one cluster's index list and waits for it.
        st.request_first(("c39".into(), Dataset::Indices));
        let plan = st.plan(&s, 1_000_000, &HashSet::new(), &cfg());
        assert_eq!((plan[0].prio, plan[0].cluster.as_str(), plan[0].dataset), (PRIO_USER, "c39", Dataset::Indices), "{:?}", &plan[..3]);
        let started = st.take(plan, &s, &cfg(), 0);
        assert!(started.iter().any(|c| c.cluster == "c39" && c.dataset == Dataset::Indices));
    }

    #[test]
    fn limits_hold_per_cluster_per_jump_and_globally() {
        let mut st = active(0);
        let mut s = specs(10);
        for x in s.iter_mut() {
            x.via = Some("jh".into());
        }
        for x in &s {
            st.first_due.insert(x.id.clone(), 0);
        }
        let plan = st.plan(&s, 0, &HashSet::new(), &cfg());
        let started = st.take(plan, &s, &cfg(), 0);
        assert_eq!(started.len(), 6, "per jump host 6");
        assert!(st.running_cluster.values().all(|n| *n <= 2));
        // A second pass starts nothing more through that jump host.
        let plan = st.plan(&s, 0, &HashSet::new(), &cfg());
        assert!(st.take(plan, &s, &cfg(), 0).is_empty());

        let mut st = active(0);
        let s = specs(20);
        for x in &s {
            st.first_due.insert(x.id.clone(), 0);
        }
        let plan = st.plan(&s, 0, &HashSet::new(), &cfg());
        let started = st.take(plan, &s, &cfg(), 0);
        assert_eq!(started.len(), 16, "global 16");
        assert!(st.running_cluster.values().all(|n| *n <= 2), "per cluster 2");
    }

    #[test]
    fn a_dataset_switched_off_for_a_cluster_is_never_planned_nor_asked() {
        let mut st = active(0);
        let s = vec![SpecLite { id: "a".into(), via: None, off: crate::collection::Switch::Ilm.datasets().to_vec() },
                     SpecLite { id: "b".into(), via: None, off: vec![] }];
        st.first_due.insert("a".into(), 0);
        st.first_due.insert("b".into(), 0);
        // A person's ask for it is dropped too, and whoever waits for it answered.
        let k = ("a".to_string(), Dataset::IlmErrors);
        st.pending.insert(k.clone(), 0);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        st.waiters.entry(k.clone()).or_default().push(tx);
        let plan = st.plan(&s, 0, &HashSet::new(), &cfg());
        assert!(!plan.iter().any(|c| c.cluster == "a" && matches!(c.dataset, Dataset::IlmErrors | Dataset::IlmAssign)), "{plan:?}");
        assert!(plan.iter().any(|c| c.cluster == "a" && c.dataset == Dataset::Health), "everything else as before: {plan:?}");
        assert!(plan.iter().any(|c| c.cluster == "b" && c.dataset == Dataset::IlmErrors), "another cluster keeps its ILM check: {plan:?}");
        assert!(!st.pending.contains_key(&k) && !st.waiters.contains_key(&k));
    }

    #[test]
    fn a_jump_host_backing_off_skips_its_clusters() {
        let mut st = active(0);
        let s = vec![SpecLite { id: "a".into(), via: Some("jh".into()), off: vec![] }, SpecLite { id: "b".into(), via: None, off: vec![] }];
        st.first_due.insert("a".into(), 0);
        st.first_due.insert("b".into(), 0);
        let down: HashSet<String> = ["jh".to_string()].into();
        let plan = st.plan(&s, 0, &down, &cfg());
        assert!(plan.iter().all(|c| c.cluster == "b"));
    }

    #[test]
    fn an_unreachable_cluster_gets_only_health_every_two_minutes() {
        let mut st = active(0);
        let s = specs(1);
        st.first_due.insert("c00".into(), 0);
        let k = ("c00".to_string(), Dataset::Health);
        st.inflight.insert(k.clone(), None);
        st.running = 1;
        st.running_cluster.insert("c00".into(), 1);
        let (_, changed) = st.complete(&k, failed(), 5, 1_000, &cfg(), &mut catalogue::jittered_ms);
        assert!(changed);
        let r = &st.reach["c00"];
        assert_eq!(r.state, ReachState::Unreachable);
        assert_eq!((r.last_failed_at, r.confirmed_down(1_000)), (Some(1_000), None), "one failure is not confirmed down");
        let probe = r.next_probe_at.unwrap();
        assert!((1_000 + 108_000..=1_000 + 132_000).contains(&probe), "{probe}");
        // Before the probe: nothing at all. At it: health and nothing else — even though
        // every other background dataset has never been fetched.
        assert!(st.plan(&s, probe - 1, &HashSet::new(), &cfg()).is_empty());
        let plan = st.plan(&s, probe, &HashSet::new(), &cfg());
        assert_eq!(plan.iter().map(|c| c.dataset).collect::<Vec<_>>(), vec![Dataset::Health]);
        // A person asking for indices does not change that while it is down.
        st.request(("c00".into(), Dataset::Indices), 0);
        assert_eq!(st.plan(&s, probe, &HashSet::new(), &cfg()).len(), 1);

        // Answering again brings it back, and everything it holds comes due.
        st.entries.insert(("c00".into(), Dataset::Nodes), Entry { next_due: Some(u64::MAX), ..Entry::never(1, None) });
        st.inflight.insert(k.clone(), None);
        st.running = 1;
        st.complete(&k, answered(), 5, probe, &cfg(), &mut same);
        assert_eq!(st.reach["c00"].state, ReachState::Reachable);
        assert_eq!(st.entries[&("c00".to_string(), Dataset::Nodes)].next_due, Some(probe));
    }

    #[test]
    fn idle_means_health_and_what_was_read_of_nodes_only() {
        let mut st = State::default();
        let s = specs(1);
        st.first_due.insert("c00".into(), 0);
        let plan = st.plan(&s, IDLE_MS + 1, &HashSet::new(), &cfg());
        assert_eq!(plan.iter().map(|c| c.dataset).collect::<Vec<_>>(), vec![Dataset::Health], "nodes never read: not fetched while idle");
        st.last_activity = IDLE_MS;
        assert_eq!(st.plan(&s, IDLE_MS + 1, &HashSet::new(), &cfg()).len(), 7);
    }

    /// Health and nodes, once read, are never older than 5 min — in every mode, Client basis
    /// (on-demand) and hybrid included, whether anybody is looking or not (0.3.80).
    #[test]
    fn health_and_nodes_keep_fresh_in_every_mode() {
        for mode in [Mode::OnDemand, Mode::Hybrid, Mode::Background] {
            let c = with_mode(mode);
            let s = specs(1);
            let k = ("c00".to_string(), Dataset::Nodes);
            let fresh = |at: u64| {
                let mut st = State::default();
                st.first_due.insert("c00".into(), 0);
                st.entries.insert(k.clone(), Entry { fetched_at: Some(at), attempted_at: Some(at), next_due: Some(u64::MAX), ..Entry::never(1, None) });
                st
            };
            let nodes_due = |st: &mut State, now: u64| st.plan(&s, now, &HashSet::new(), &c).iter().any(|x| x.dataset == Dataset::Nodes);
            // Unattended (nobody since 0): read at T, due again at T + 5 min, not before.
            let t = IDLE_MS + 1;
            let mut st = fresh(t);
            assert!(!nodes_due(&mut st, t + KEEP_FRESH_MS - 1), "{mode:?}: unattended, not before 5 min");
            assert!(nodes_due(&mut st, t + KEEP_FRESH_MS), "{mode:?}: unattended, read again at 5 min");
            // Somebody looking: the same floor (the page itself asks every 2 min).
            let mut st = fresh(0);
            st.last_activity = KEEP_FRESH_MS;
            assert!(!nodes_due(&mut st, KEEP_FRESH_MS - 1), "{mode:?}: looking, not before 5 min");
            assert!(nodes_due(&mut st, KEEP_FRESH_MS), "{mode:?}: looking, read again at 5 min");
        }
    }

    #[test]
    fn a_failure_keeps_the_last_good_body_and_its_time() {
        let mut st = active(0);
        let k = ("c".to_string(), Dataset::Nodes);
        let mut m = Map::new();
        m.insert("nodes".into(), json!({ "ok": true, "json": [1] }));
        st.complete(&k, Outcome::Answered(m), 3, 100, &cfg(), &mut same);
        st.complete(&k, failed(), 3, 200, &cfg(), &mut same);
        let e = &st.entries[&k];
        assert_eq!(e.status, Status::Error);
        assert_eq!(e.fetched_at, Some(100));
        assert_eq!(e.attempted_at, Some(200));
        assert_eq!(e.data.as_ref().unwrap().parse()["nodes"]["json"], json!([1]));
        assert_eq!(e.next_due, Some(200 + 300_000), "first failure: one interval");
        st.complete(&k, failed(), 3, 300, &cfg(), &mut same);
        assert_eq!(st.entries[&k].next_due, Some(300 + 600_000), "then backing off");
        // Nodes is not health: the cluster's reach is untouched.
        assert!(!st.reach.contains_key("c"));
    }

    #[test]
    fn on_demand_mode_plans_nothing_on_its_own_and_only_what_was_asked() {
        let cfg = with_mode(Mode::OnDemand);
        let mut st = active(1_000_000);
        let s = specs(3);
        assert!(st.plan(&s, 1_000_000, &HashSet::new(), &cfg).is_empty(), "the poller went to a cluster by itself");
        // Nor later, when every boot offset has passed.
        assert!(st.plan(&s, 2_000_000, &HashSet::new(), &cfg).is_empty());
        st.request(("c01".into(), Dataset::Health), 2_000_000);
        let p = st.plan(&s, 2_000_000, &HashSet::new(), &cfg);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].cluster.as_str(), p[0].dataset, p[0].prio), ("c01", Dataset::Health, PRIO_USER));
        // A down cluster is not probed either: health comes back when somebody asks.
        st.reach.insert("c02".into(), Reach { state: ReachState::Unreachable, next_probe_at: Some(0), ..Reach::default() });
        assert!(!st.plan(&s, 3_000_000, &HashSet::new(), &cfg).iter().any(|c| c.cluster == "c02"));
    }

    #[test]
    fn hybrid_keeps_health_in_the_background_and_the_rest_only_while_watched() {
        let cfg = with_mode(Mode::Hybrid);
        let mut st = active(0);
        let s = specs(1);
        let p = st.plan(&s, 0, &HashSet::new(), &cfg);
        assert_eq!(p.iter().map(|c| c.dataset).collect::<Vec<_>>(), vec![Dataset::Health], "{p:?}");
        // A page looked at nodes: it comes for the watch window, then stops.
        st.watched.insert(("c00".into(), Dataset::Nodes), 10_000);
        st.entries.insert(("c00".into(), Dataset::Nodes), Entry::never(1, Some(10_000)));
        assert!(st.plan(&s, 10_000, &HashSet::new(), &cfg).iter().any(|c| c.dataset == Dataset::Nodes));
        assert!(!st.plan(&s, 10_000 + cfg.watch_ms + 1, &HashSet::new(), &cfg).iter().any(|c| c.dataset == Dataset::Nodes));
    }

    #[test]
    fn the_shipped_policy_plans_nothing_until_a_page_asks() {
        let cfg = Config { cache_bytes: 1 << 20, ..Config::from_policy(&Policy::shipped()) };
        assert_eq!(cfg.mode, Mode::OnDemand, "Client basis is the shipped mode");
        assert_eq!((cfg.per_cluster, cfg.global), (1, 4));
        let mut st = active(1_000_000); // somebody is looking: not idle
        let s = specs(3);
        st.plan(&s, 0, &HashSet::new(), &cfg);
        assert!(st.plan(&s, 1_000_000, &HashSet::new(), &cfg).is_empty(), "nothing on its own");
        st.request(("c01".into(), Dataset::Nodes), 1_000_000);
        let p = st.plan(&s, 1_000_000, &HashSet::new(), &cfg);
        assert!(!p.is_empty() && p.iter().all(|c| c.cluster == "c01" && c.dataset == Dataset::Nodes), "{p:?}");
    }

    #[test]
    fn auto_with_25_clusters_plans_the_background_datasets() {
        let cfg = cfg();
        assert_eq!(cfg.mode, Mode::Auto, "the classic policy is auto");
        assert_eq!(cfg.resolved_mode(AUTO_HYBRID_ABOVE), Mode::Background);
        let mut st = active(1_000_000); // somebody is looking: not idle
        let s = specs(AUTO_HYBRID_ABOVE);
        st.plan(&s, 0, &HashSet::new(), &cfg); // assigns the boot spread
        let p = st.plan(&s, 1_000_000, &HashSet::new(), &cfg);
        let got: HashSet<Dataset> = p.iter().filter(|c| c.cluster == "c00").map(|c| c.dataset).collect();
        let want: HashSet<Dataset> = ALL.iter().copied().filter(|d| d.class() == Class::Background).collect();
        assert_eq!(got, want, "{p:?}");
        assert!(want.len() > 1);
    }

    #[test]
    fn auto_with_26_clusters_plans_only_health_on_its_own() {
        let cfg = cfg();
        assert_eq!(cfg.resolved_mode(AUTO_HYBRID_ABOVE + 1), Mode::Hybrid);
        let mut st = active(1_000_000); // somebody is looking: not idle
        let s = specs(AUTO_HYBRID_ABOVE + 1);
        st.plan(&s, 0, &HashSet::new(), &cfg);
        let p = st.plan(&s, 1_000_000, &HashSet::new(), &cfg);
        assert!(!p.is_empty());
        assert!(p.iter().all(|c| c.dataset == Dataset::Health), "{p:?}");
        // An explicit mode is not resized by the fleet.
        assert_eq!(with_mode(Mode::Background).resolved_mode(500), Mode::Background);
        assert_eq!(with_mode(Mode::OnDemand).resolved_mode(1), Mode::OnDemand);
    }

    #[test]
    fn the_emergency_stop_holds_even_a_persons_ask_and_lifts_itself_at_its_end() {
        let mut cfg = cfg();
        let mut st = active(0);
        let s = specs(2);
        st.plan(&s, 0, &HashSet::new(), &cfg);           // assigns the boot spread
        cfg.paused_all = true;
        cfg.paused_until = 200_000;
        st.request(("c01".into(), Dataset::Health), 0);
        assert!(st.plan(&s, 100_000, &HashSet::new(), &cfg).is_empty(), "stopped: nothing new starts");
        assert!(st.pending.contains_key(&("c01".to_string(), Dataset::Health)), "the ask waits for the stop to end");
        // Its end passed: running again, though nobody rewrote the policy yet.
        assert!(!cfg.stopped(200_000));
        assert!(st.plan(&s, 200_000, &HashSet::new(), &cfg).iter().any(|c| c.cluster == "c01" && c.prio == PRIO_USER));
    }

    #[test]
    fn a_slow_cluster_gets_one_request_at_a_time_longer_intervals_and_three_quick_answers_end_it() {
        let cfg = cfg();
        assert_eq!(cfg.per_cluster, 2);
        let mut st = active(0);
        st.note_speed("c00", Some("a request took 9.2 s".into()), true, 1_000);
        assert_eq!(st.slowed["c00"].level, 1);
        assert_eq!(st.slowed["c00"].since, 1_000);
        // Intervals: 2× at level 1, then 4×, never past ten minutes unless already longer.
        assert_eq!(st.interval_for("c00", 180_000), 360_000);
        st.note_speed("c00", Some("the request timed out".into()), false, 2_000);
        assert_eq!((st.slowed["c00"].level, st.slowed["c00"].since), (2, 1_000), "since: when it began");
        assert_eq!(st.interval_for("c00", 180_000), SLOW_INTERVAL_MAX_MS);
        assert_eq!(st.interval_for("c00", 3_600_000), 3_600_000, "a longer interval is not shortened");
        assert_eq!(st.interval_for("c01", 180_000), 180_000, "another cluster is untouched");
        // An answer schedules the next fetch on the stretched interval.
        let key = ("c00".to_string(), Dataset::Nodes);
        let _ = st.complete(&key, answered(), 5, 10_000, &cfg, &mut same);
        assert_eq!(st.entries[&key].next_due, Some(10_000 + SLOW_INTERVAL_MAX_MS));
        // One at a time on the slowed cluster; the other keeps the policy's two.
        let s = specs(2);
        let cands: Vec<Candidate> = [Dataset::Nodes, Dataset::Indices, Dataset::Shards].iter()
            .flat_map(|d| ["c00", "c01"].map(|c| Candidate { prio: PRIO_USER, due: 0, cluster: c.into(), dataset: *d }))
            .collect();
        let took = st.take(cands, &s, &cfg, 20_000);
        assert_eq!(took.iter().filter(|c| c.cluster == "c00").count(), 1);
        assert_eq!(took.iter().filter(|c| c.cluster == "c01").count(), 2);
        // A failure that says nothing about speed neither counts nor resets.
        st.note_speed("c00", None, true, 30_000);
        st.note_speed("c00", None, false, 31_000);
        st.note_speed("c00", None, true, 32_000);
        assert!(st.slowed.contains_key("c00"));
        st.note_speed("c00", None, true, 33_000);
        assert!(!st.slowed.contains_key("c00"), "three quick answers: back to normal");
        // A slow answer between quick ones starts the count again.
        st.note_speed("c02", Some("slow".into()), true, 0);
        st.note_speed("c02", None, true, 1);
        st.note_speed("c02", None, true, 2);
        st.note_speed("c02", Some("slow".into()), true, 3);
        st.note_speed("c02", None, true, 4);
        st.note_speed("c02", None, true, 5);
        assert!(st.slowed.contains_key("c02"));
        // A cluster taken out of the config takes its mark with it.
        st.prune(&["c00".to_string()].into_iter().collect());
        assert!(!st.slowed.contains_key("c02"));
    }

    #[test]
    fn a_busy_gate_holds_the_pollers_work_and_lets_people_first_until_the_queue_drains() {
        let mut st = active(0);
        let c = |prio| Candidate { prio, due: 0, cluster: "c00".into(), dataset: Dataset::Nodes };
        let all = || vec![c(PRIO_USER), c(PRIO_DUE), c(PRIO_BACKGROUND)];
        assert_eq!(st.shed(all(), 3, 1_000, 256, 0).len(), 3, "a short queue: everything goes");
        assert!(st.busy_since.is_none());
        let kept = st.shed(all(), 3, BUSY_WAIT_MS, 256, 10);
        assert_eq!(kept, vec![c(PRIO_USER)], "somebody waited 5 s: only people");
        assert_eq!(st.busy_since, Some(10));
        assert_eq!(st.shed(all(), 128, 0, 256, 20).len(), 1, "half the queue full is busy too");
        assert_eq!(st.shed(all(), 2, 0, 256, 30).len(), 1, "still busy until the queue has drained");
        assert_eq!(st.busy_since, Some(10));
        assert_eq!(st.shed(all(), 0, 0, 256, 40).len(), 3, "drained: the poller starts again by itself");
        assert!(st.busy_since.is_none());
    }

    #[test]
    fn the_policy_decides_intervals_and_the_per_cluster_limit() {
        let mut pol = Policy::classic();
        pol.intervals_sec.insert("nodes".into(), 90);
        pol.concurrency.per_cluster = 1;
        let cfg = Config::from_policy(&pol);
        assert_eq!(cfg.interval(Dataset::Nodes), 90);
        assert_eq!(cfg.stale_after_ms(Dataset::Nodes), 180_000);
        let mut st = active(0);
        let s = specs(1);
        let p = st.plan(&s, 0, &HashSet::new(), &cfg);
        let started = st.take(p, &s, &cfg, 0);
        assert_eq!(started.len(), 1, "one request per cluster at a time: {started:?}");
    }

    #[test]
    fn the_budget_defers_the_pollers_fetches_but_not_a_persons_ask() {
        let mut cfg = cfg();
        cfg.budget_per_min = 3;      // health (2 requests) + ilm_errors (1) fit; nodes (2) would not
        let mut st = active(0);
        let s = specs(1);
        let plan = st.plan(&s, 0, &HashSet::new(), &cfg);
        let started = st.take(plan, &s, &cfg, 0);
        assert_eq!(started.iter().map(|c| c.dataset).collect::<Vec<_>>(), vec![Dataset::Health, Dataset::IlmErrors], "{started:?}");
        let t = st.throttle.get("c00").expect("held back");
        assert_eq!(t.kind, ThrottleKind::Budget);
        assert_eq!(t.until, BUDGET_WINDOW_MS);
        // While held back the planner offers nothing of the poller's own …
        for ds in [Dataset::Health, Dataset::IlmErrors] { let _ = st.complete(&("c00".into(), ds), answered(), 5, 1_000, &cfg, &mut same); }
        assert!(st.plan(&s, 2_000, &HashSet::new(), &cfg).is_empty(), "throttled: nothing of its own");
        // … but a person's ask goes through, budget or no budget.
        st.request(("c00".into(), Dataset::Indices), 2_000);
        let p = st.plan(&s, 2_000, &HashSet::new(), &cfg);
        assert_eq!(p.len(), 1);
        assert_eq!(st.take(p, &s, &cfg, 2_000).len(), 1);
        // The window passes and the poller may go again.
        let _ = st.complete(&("c00".into(), Dataset::Indices), answered(), 5, 3_000, &cfg, &mut same);
        assert!(!st.plan(&s, BUDGET_WINDOW_MS + 1, &HashSet::new(), &cfg).is_empty());
    }

    #[test]
    fn a_429_or_a_timeout_backs_off_doubling_to_ten_minutes_and_an_answer_ends_it() {
        let cfg = cfg();
        let mut st = active(0);
        let key = ("c00".to_string(), Dataset::Nodes);
        let too_many = || Outcome::Failed(json!({ "kind": "client_error", "status": 429, "message": "Too Many Requests" }));
        let _ = st.complete(&key, too_many(), 5, 1_000, &cfg, &mut same);
        let t = st.throttle["c00"].clone();
        assert_eq!((t.kind, t.level, t.until), (ThrottleKind::Backoff, 1, 1_000 + BACKOFF_FIRST_MS));
        assert!(t.reason.contains("429"));
        for i in 2..=7 {
            let _ = st.complete(&key, Outcome::Failed(json!({ "kind": "client_error", "message": "operation timed out" })), 5, 1_000, &cfg, &mut same);
            let t = &st.throttle["c00"];
            assert_eq!(t.level, i);
            assert_eq!(t.until - 1_000, (BACKOFF_FIRST_MS << (i - 1).min(4)).min(BACKOFF_MAX_MS), "level {i}");
        }
        assert_eq!(st.throttle["c00"].until - 1_000, BACKOFF_MAX_MS, "capped at ten minutes");
        let s = specs(1);
        st.plan(&s, 0, &HashSet::new(), &cfg);
        assert!(st.plan(&s, 2_000, &HashSet::new(), &cfg).is_empty(), "backing off: left alone");
        let _ = st.complete(&("c00".into(), Dataset::Health), answered(), 5, 3_000, &cfg, &mut same);
        assert!(!st.throttle.contains_key("c00"), "an answer ends the backoff");
        // A plain error (refused connection) is not a reason to back off: reach handles that.
        let _ = st.complete(&key, failed(), 5, 4_000, &cfg, &mut same);
        assert!(!st.throttle.contains_key("c00"));
    }

    /// A body whose JSON is exactly `n` bytes.
    fn body(n: usize) -> Body {
        let b = Body::from_value(&json!("x".repeat(n - 2)));
        assert_eq!(b.len(), n);
        b
    }
    fn held(n: usize, read: u64, fetched: u64) -> Entry {
        let mut e = Entry::never(1, Some(fetched + 300_000));
        e.status = Status::Ok;
        e.data = Some(body(n));
        e.last_read = read;
        e.fetched_at = Some(fetched);
        e
    }
    fn k(c: &str, d: Dataset) -> Key {
        (c.to_string(), d)
    }

    #[test]
    fn an_answer_is_held_as_text_and_costs_its_length() {
        let mut st = active(0);
        let key = k("c", Dataset::Indices);
        let mut m = Map::new();
        m.insert("indices".into(), json!({ "ok": true, "json": [{ "index": "a" }] }));
        let text = serde_json::to_string(&serde_json::Value::Object(m.clone())).unwrap();
        st.complete(&key, Outcome::Answered(m), 1, 10, &cfg(), &mut same);
        let e = &st.entries[&key];
        assert_eq!(e.data.as_ref().unwrap().raw().get(), text, "the body is the JSON it would have been sent as");
        assert_eq!(e.cost(), crate::fleet::entry::ENTRY_OVERHEAD + text.len());
        assert_eq!(st.total_cost(), e.cost());
    }

    #[test]
    fn eviction_drops_the_least_recently_read_on_demand_body_first() {
        let mut st = active(0);
        st.entries.insert(k("c", Dataset::Indices), held(600, 0, 0));
        st.entries.insert(k("c", Dataset::Shards), held(600, 1, 0));
        st.entries.insert(k("c", Dataset::Health), held(10_000, 0, 0));
        st.entries.insert(k("c", Dataset::Nodes), held(5_000, 0, 0));
        let total = st.total_cost();
        // Room for everything but one on-demand body.
        assert_eq!(st.evict(total - 1), 0, "no background body had to go");
        assert!(!st.entries.contains_key(&k("c", Dataset::Indices)), "least recently read goes first");
        assert!(st.entries.contains_key(&k("c", Dataset::Shards)));
        assert!(st.entries[&k("c", Dataset::Nodes)].data.is_some(), "background is only touched once on-demand is gone");
        assert!(st.total_cost() < total);
    }

    #[test]
    fn every_class_counts_and_the_budget_holds_except_for_health() {
        let mut st = active(0);
        for c in ["a", "b"] {
            st.entries.insert(k(c, Dataset::Health), held(1_000, 0, 0));
            st.entries.insert(k(c, Dataset::Indices), held(50_000, 5, 5));
        }
        st.entries.insert(k("a", Dataset::Nodes), held(20_000, 0, 100));   // newest background
        st.entries.insert(k("b", Dataset::Nodes), held(20_000, 0, 10));    // oldest background
        st.entries.insert(k("a", Dataset::Policies), held(20_000, 0, 50));
        // In flight: never touched, whatever it costs.
        st.entries.insert(k("b", Dataset::Shards), held(30_000, 0, 0));
        st.inflight.insert(k("b", Dataset::Shards), None);
        let seq = st.seq;
        // A budget that background alone exceeds: on-demand all goes, then the oldest
        // background bodies, until it fits.
        let limit = 30_000 + 2 * 1_000 + 25_000 + 8 * crate::fleet::entry::ENTRY_OVERHEAD;
        let dropped = st.evict(limit);
        assert!(st.total_cost() <= limit, "{} > {limit}", st.total_cost());
        assert!(!st.entries.contains_key(&k("a", Dataset::Indices)) && !st.entries.contains_key(&k("b", Dataset::Indices)));
        assert_eq!(dropped, 2, "the two oldest background bodies");
        let b = &st.entries[&k("b", Dataset::Nodes)];
        assert!(b.data.is_none());
        assert_eq!(b.status, Status::Never, "unknown, not empty");
        assert_eq!(b.fetched_at, None);
        assert_eq!(b.error.as_ref().unwrap()["kind"], json!("evicted"));
        assert_eq!(b.next_due, Some(10 + 300_000), "its schedule stays: not fetched straight back into a full cache");
        assert!(b.seq > seq, "pages are told");
        assert!(st.entries[&k("a", Dataset::Policies)].data.is_none());
        assert!(st.entries[&k("a", Dataset::Nodes)].data.is_some(), "the newest background body stays");
        assert!(st.entries[&k("b", Dataset::Shards)].data.is_some(), "in flight is not touched");
        // However small the budget, health stays.
        st.evict(0);
        for c in ["a", "b"] {
            assert!(st.entries[&k(c, Dataset::Health)].data.is_some(), "health is never evicted");
        }
        assert!(st.entries[&k("a", Dataset::Nodes)].data.is_none());
    }

    #[test]
    fn housekeep_drops_bookkeeping_of_removed_clusters_and_of_the_past() {
        let now = 10_000_000u64;
        let mut st = active(now);
        let k = |c: &str, d: Dataset| (c.to_string(), d);
        st.throttle.insert("gone".into(), Throttle { kind: ThrottleKind::Backoff, until: now + 60_000, level: 1, reason: "x".into() });
        st.throttle.insert("kept".into(), Throttle { kind: ThrottleKind::Backoff, until: now + 60_000, level: 1, reason: "x".into() });
        st.throttle.insert("kept2".into(), Throttle { kind: ThrottleKind::Budget, until: now - 1, level: 0, reason: "x".into() });
        st.starts.insert("gone".into(), [(now, 1)].into());
        st.starts.insert("kept".into(), [(now - 1000, 1)].into());
        st.starts.insert("kept2".into(), [(now - BUDGET_WINDOW_MS - 1, 1)].into());
        st.watched.insert(k("gone", Dataset::Indices), now);
        st.watched.insert(k("kept", Dataset::Indices), now - 1000);
        st.watched.insert(k("kept", Dataset::Shards), now - 20 * 60_000);
        st.refresh_rl.insert(("u".into(), "gone".into(), Dataset::Indices), now);
        st.refresh_rl.insert(("u".into(), "kept".into(), Dataset::Indices), now - 1);
        st.refresh_rl.insert(("u".into(), "kept".into(), Dataset::Shards), now - REFRESH_EVERY_MS - 1);
        st.running_cluster.insert("idle".into(), 0);
        st.running_cluster.insert("busy".into(), 2);
        st.running_jump.insert("j".into(), 0);
        // Something that must never be dropped: a body and a pending ask.
        st.entries.insert(k("kept", Dataset::Health), Entry::never(1, None));
        st.pending.insert(k("kept", Dataset::Health), now);
        let known: HashSet<String> = ["kept", "kept2", "busy", "idle"].iter().map(|s| s.to_string()).collect();
        let watch_ms = 15 * 60_000;

        let dry = st.housekeep(Some(&known), now, watch_ms, true);
        assert_eq!(dry, StateSweep { throttles: 2, budget_windows: 2, watched: 2, refresh_limits: 2, running_counters: 2 });
        assert_eq!((st.throttle.len(), st.starts.len(), st.watched.len(), st.refresh_rl.len()), (3, 3, 3, 3), "a dry run changes nothing");

        let done = st.housekeep(Some(&known), now, watch_ms, false);
        assert_eq!(done, dry);
        assert_eq!(st.throttle.keys().collect::<Vec<_>>(), vec!["kept"]);
        assert_eq!(st.starts.keys().collect::<Vec<_>>(), vec!["kept"]);
        assert_eq!(st.watched.keys().collect::<Vec<_>>(), vec![&k("kept", Dataset::Indices)]);
        assert_eq!(st.refresh_rl.len(), 1);
        assert_eq!(st.running_cluster.get("busy"), Some(&2));
        assert!(!st.running_cluster.contains_key("idle") && st.running_jump.is_empty());
        assert!(st.entries.contains_key(&k("kept", Dataset::Health)) && st.pending.contains_key(&k("kept", Dataset::Health)));
        assert_eq!(st.housekeep(Some(&known), now, watch_ms, false), StateSweep::default(), "idempotent");
    }

    /// One cluster under Client basis with somebody looking, its boot spread passed.
    fn client_basis() -> (State, Vec<SpecLite>, Config) {
        // Room for every dataset at once: these tests are about when, not how many.
        let cfg = Config { cache_bytes: 1 << 20, per_cluster: 8, global: 16, ..Config::from_policy(&Policy::shipped()) };
        let mut st = active(0);
        st.first_due.insert("c00".into(), 0);
        (st, specs(1), cfg)
    }
    fn run(st: &mut State, s: &[SpecLite], cfg: &Config, now: u64) -> Vec<Dataset> {
        let p = st.plan(s, now, &HashSet::new(), cfg);
        let started = st.take(p, s, cfg, now);
        for c in &started {
            let _ = st.complete(&(c.cluster.clone(), c.dataset), answered(), 5, now, cfg, &mut same);
        }
        started.into_iter().map(|c| c.dataset).collect()
    }

    #[test]
    fn two_askers_inside_the_gap_make_one_request_and_after_it_a_new_one_goes() {
        let (mut st, s, cfg) = client_basis();
        assert_eq!(cfg.gap_ms, 60_000, "the shipped gap is a minute");
        let key = ("c00".to_string(), Dataset::Nodes);
        st.request(key.clone(), 1_000);
        assert_eq!(run(&mut st, &s, &cfg, 1_000), vec![Dataset::Nodes], "the first ask goes");
        // A second asker 30 s later (a Retry, another page): nothing is sent, the reading holds.
        assert!(st.within_gap(&key, cfg.gap_ms, 31_000));
        st.request(key.clone(), 31_000);
        assert!(run(&mut st, &s, &cfg, 31_000).is_empty(), "inside the gap: no request");
        assert!(st.pending.contains_key(&key), "the ask waits for the gap to pass");
        assert!(run(&mut st, &s, &cfg, 60_999).is_empty());
        // Once the gap has passed, the waiting ask goes.
        assert_eq!(run(&mut st, &s, &cfg, 61_000), vec![Dataset::Nodes], "past the gap: the next request goes");
        assert_eq!(st.asks.last_hour(61_000)["nodes"][0], 2, "two sent");
        // A write makes the reading out of date: its re-read is not held.
        st.after_write.insert(key.clone());
        st.request(key.clone(), 62_000);
        assert!(!st.within_gap(&key, cfg.gap_ms, 62_000));
        assert_eq!(run(&mut st, &s, &cfg, 62_000), vec![Dataset::Nodes], "a write's re-read goes at once");
        assert!(!st.after_write.contains(&key), "and only that one");
        st.request(key.clone(), 63_000);
        assert!(run(&mut st, &s, &cfg, 63_000).is_empty(), "the gap holds again after it");
    }

    #[test]
    fn a_failed_answer_holds_nothing_and_a_clock_stepped_back_holds_nothing() {
        let (mut st, s, cfg) = client_basis();
        let key = ("c00".to_string(), Dataset::Nodes);
        st.inflight.insert(key.clone(), None);
        let _ = st.complete(&key, failed(), 5, 1_000, &cfg, &mut same);
        assert!(!st.within_gap(&key, cfg.gap_ms, 2_000), "never answered: nothing to hold");
        st.request(key.clone(), 2_000);
        assert_eq!(run(&mut st, &s, &cfg, 2_000), vec![Dataset::Nodes], "a retry after a failure goes");
        // Answered at 2 000; a later failure keeps that reading and its time, and the gap from it.
        let _ = st.complete(&key, failed(), 5, 3_000, &cfg, &mut same);
        assert!(st.within_gap(&key, cfg.gap_ms, 3_000));
        // The wall clock steps back an hour: the reading is "from the future" and holds nothing.
        let back = 2_000u64;
        st.entries.get_mut(&key).unwrap().fetched_at = Some(back + 3_600_000);
        assert!(!st.within_gap(&key, cfg.gap_ms, back), "a reading stamped after now holds nothing");
        assert_eq!(st.gap_until(&key, cfg.gap_ms, back + 3_600_000 - CLOCK_SLACK_MS), Some(back + 3_600_000 + cfg.gap_ms), "within the slack it still does");
    }

    #[test]
    fn concurrent_askers_share_the_fetch_on_its_way() {
        let (mut st, s, cfg) = client_basis();
        let key = ("c00".to_string(), Dataset::Health);
        st.request(key.clone(), 0);
        let p = st.plan(&s, 0, &HashSet::new(), &cfg);
        let started = st.take(p, &s, &cfg, 0);
        assert_eq!(started.len(), 1);
        // Asked again while it is on its way: planned nothing, started nothing.
        st.request(key.clone(), 10);
        let again = st.plan(&s, 10, &HashSet::new(), &cfg);
        assert!(st.take(again, &s, &cfg, 10).is_empty(), "one request on its way per dataset");
        let _ = st.complete(&key, answered(), 5, 20, &cfg, &mut same);
        assert!(st.within_gap(&key, cfg.gap_ms, 21), "and its answer is the reading the gap holds");
    }

    #[test]
    fn play_keeps_its_datasets_coming_at_the_play_intervals() {
        let (mut st, s, cfg) = client_basis();
        assert_eq!(cfg.play.interval_secs(Dataset::Health), Some(300));
        assert_eq!(cfg.play.interval_secs(Dataset::Policies), Some(4 * 3600));
        assert_eq!(cfg.play.interval_secs(Dataset::IlmAssign), Some(4 * 3600));
        assert_eq!(cfg.play.interval_secs(Dataset::SnapshotsFull), Some(2 * 3600));
        assert_eq!(cfg.play.interval_secs(Dataset::Indices), Some(3600));
        assert_eq!(cfg.play.interval_secs(Dataset::Nodes), Some(300));
        assert_eq!(cfg.play.interval_secs(Dataset::Shards), None, "Play never shows shards");
        // Nobody watching: Client basis fetches nothing.
        assert!(run(&mut st, &s, &cfg, 0).is_empty());
        // A display watches health, nodes and policies.
        for d in [Dataset::Health, Dataset::Nodes, Dataset::Policies] {
            st.play_watched.insert(("c00".into(), d), 0);
        }
        let first = run(&mut st, &s, &cfg, 0);
        assert_eq!(first, vec![Dataset::Health, Dataset::Nodes, Dataset::Policies]);
        // Kept watched (Play asks every minute): health and nodes again at 5 min, policies at 4 h.
        let mut at = 0;
        let mut got: Vec<(u64, Dataset)> = vec![];
        while at <= 4 * 3_600_000 {
            for d in [Dataset::Health, Dataset::Nodes, Dataset::Policies] {
                st.play_watched.insert(("c00".into(), d), at);
            }
            st.last_activity = at;
            for d in run(&mut st, &s, &cfg, at) { got.push((at, d)); }
            at += 60_000;
        }
        let when = |d: Dataset| got.iter().filter(|(_, x)| *x == d).map(|(t, _)| *t).collect::<Vec<_>>();
        assert_eq!(when(Dataset::Health).len(), 48, "every 5 min for 4 h: {:?}", when(Dataset::Health));
        assert_eq!(when(Dataset::Health)[0], 300_000);
        assert_eq!(when(Dataset::Policies), vec![4 * 3_600_000], "SLM/ILM every 4 h");
        // Play goes away: nothing after its watch lapses.
        let quiet = at + PLAY_WATCH_MS;
        st.last_activity = quiet;
        assert!(run(&mut st, &s, &cfg, quiet).is_empty(), "no display, no Play pace");
    }

    #[test]
    fn the_faster_watcher_sets_the_pace_and_the_gap_floors_it() {
        let (mut st, s, mut cfg) = client_basis();
        let key = ("c00".to_string(), Dataset::Indices);
        st.play_watched.insert(key.clone(), 0);
        assert_eq!(run(&mut st, &s, &cfg, 0), vec![Dataset::Indices]);
        // Play alone: the index list hourly.
        st.play_watched.insert(key.clone(), 600_000);
        st.last_activity = 600_000;
        assert!(run(&mut st, &s, &cfg, 600_000).is_empty(), "Play wants it hourly");
        // A person opens the Indices page: the page's pace (the policy's 600 s) while it watches.
        st.watched.insert(key.clone(), 600_000);
        assert_eq!(run(&mut st, &s, &cfg, 600_000), vec![Dataset::Indices], "the faster watcher: the page");
        st.play_watched.insert(key.clone(), 1_200_000);
        st.watched.insert(key.clone(), 1_200_000);
        st.last_activity = 1_200_000;
        assert_eq!(run(&mut st, &s, &cfg, 1_200_000), vec![Dataset::Indices], "every 600 s while the page is open");
        // The page has gone (its watch window over): back to Play's hour.
        let later = 1_200_000 + cfg.watch_ms + 1;
        st.play_watched.insert(key.clone(), later);
        st.last_activity = later;
        assert!(run(&mut st, &s, &cfg, later).is_empty(), "Play's pace again");
        assert_eq!(run(&mut st, &s, &cfg, 1_200_000 + 3_600_000).len(), 0, "the watch lapsed meanwhile");
        // A page interval below the gap is floored by it: never twice inside the gap.
        cfg.intervals.insert(Dataset::Indices, 30);
        let t = 10_000_000;
        st.watched.insert(key.clone(), t);
        st.last_activity = t;
        st.entries.get_mut(&key).unwrap().next_due = Some(0);
        assert_eq!(run(&mut st, &s, &cfg, t), vec![Dataset::Indices]);
        st.entries.get_mut(&key).unwrap().next_due = Some(t + 30_000);
        st.watched.insert(key.clone(), t + 30_000);
        assert!(run(&mut st, &s, &cfg, t + 30_000).is_empty(), "due by its interval, held by the gap");
        st.watched.insert(key.clone(), t + 60_000);
        st.last_activity = t + 60_000;
        assert_eq!(run(&mut st, &s, &cfg, t + 60_000), vec![Dataset::Indices]);
    }

    #[test]
    fn under_background_play_does_not_slow_the_schedule() {
        let mut st = active(1_000_000);
        let s = specs(1);
        st.first_due.insert("c00".into(), 0);
        let cfg = with_mode(Mode::Background);
        st.play_watched.insert(("c00".into(), Dataset::Health), 1_000_000);
        let _ = run(&mut st, &s, &cfg, 1_000_000);
        let next = st.entries[&("c00".to_string(), Dataset::Health)].next_due.unwrap();
        assert_eq!(next, 1_000_000 + 180_000, "the policy's 180 s, not Play's 300");
        st.play_watched.insert(("c00".into(), Dataset::Health), next);
        st.last_activity = next;
        let planned = |st: &mut State, at| st.plan(&s, at, &HashSet::new(), &cfg).iter().any(|c| c.dataset == Dataset::Health);
        assert!(!planned(&mut st, next - 1));
        assert!(planned(&mut st, next), "due on the schedule's interval");
    }

    #[test]
    fn housekeep_without_a_cluster_list_only_expires_by_time() {
        let now = 10_000_000u64;
        let mut st = active(now);
        st.throttle.insert("any".into(), Throttle { kind: ThrottleKind::Backoff, until: now + 60_000, level: 1, reason: "x".into() });
        st.watched.insert(("any".into(), Dataset::Indices), now);
        let out = st.housekeep(None, now, 15 * 60_000, false);
        assert_eq!(out, StateSweep::default(), "an unsettled list must not read as 'every cluster is gone'");
        assert_eq!((st.throttle.len(), st.watched.len()), (1, 1));
    }
}
