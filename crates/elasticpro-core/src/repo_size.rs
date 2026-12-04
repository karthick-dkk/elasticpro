//! The size of each snapshot, measured by the core and kept per cluster (docs/HANDBOOK.md
//! "Backup disk", docs/JOBS.md `repo.size`).
//!
//! Elasticsearch does not report how big a snapshot repository is. The best figure it allows is
//! worked out per repository from each snapshot's sizes (one `_snapshot/<repo>/<snapshot>/_status`
//! per snapshot): the oldest kept snapshot's **total** bytes (everything it needs) plus each
//! later snapshot's **incremental** bytes (what it added). A finished snapshot never changes
//! size, so each is asked once and kept: the next run asks only about the new ones.
//!
//! ```text
//!   tick (60 s, hosted) ─┐                REPO_SIZE_RUN (a person, ≤ 1/min/cluster) ─┐
//!                        └── due? ──▶ measure(cluster) ◀─────────────────────────────┘
//!         (every EVERY_DAYS days,       ├── GET /_snapshot?local=false           repositories, where
//!          its place in 02:00–04:00)    ├── GET /_cat/snapshots/<repo>           each listing: id, status, start
//!                                       ├── prune what is no longer listed
//!                                       └── GET …/<snap>/_status × ≤ cap         new finished snapshots only,
//!                                                                                one at a time, paced
//!   <data>/repo-size/<escaped cluster id>.json
//! ```
//!
//! What is kept is the per-snapshot measurement (incremental and total bytes), never a sum:
//! the pages add them up against the listing they hold (`ui/js/core/volume.js` repoBytesOf —
//! the one definition of the repository size), so a sum is never shown for snapshots it does
//! not cover. A snapshot still running is not asked (its size is not final)
//! and not stored; one that could not be measured is `error`, never 0.
//!
//! Pure here: the format, the reading of Elasticsearch's answers, what to ask next and when the
//! timer is due. The core's side (requests, the timer, the messages) is `bridge/repo_size_api.rs`.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// `<data>/repo-size/`: one file per cluster.
pub const DIR: &str = "repo-size";
pub const FORMAT_VERSION: u32 = 1;
/// The background measurement runs once every this many days per cluster (owner, 2026-12-02).
pub const EVERY_DAYS: i64 = 5;
/// Where the timer's window starts, server local time; each cluster has its place in the two
/// hours after it (`jobs::spread`).
pub const AT: (u32, u32) = (2, 0);
pub const WINDOW_MS: u64 = 2 * 3_600_000;
/// `_status` calls one run sends one cluster, at most. A person's Measure goes on from there.
pub const CAP_PER_RUN: usize = 300;
/// The pause between two `_status` calls of a run: one at a time, never a burst.
pub const PACE_MS: u64 = 500;
/// One `_status` call's time limit.
pub const STATUS_TIMEOUT_MS: u64 = 60_000;
/// A listing's time limit (`_cat/snapshots` of a large repository is slow).
pub const LIST_TIMEOUT_MS: u64 = 60_000;
/// A run stops by itself after this long, keeping what it measured.
pub const RUN_LIMIT_MS: u64 = 20 * 60_000;
/// The least time between two runs a person starts for one cluster.
pub const RUN_EVERY_MS: u64 = 60_000;
/// The timer's tries a cluster gets in one due day, 15 minutes apart, when the repositories
/// cannot be read.
pub const TICK_TRIES: u32 = 3;
pub const RETRY_WAIT_MS: i64 = 15 * 60_000;
/// A run stops after this many requests in a row the cluster refused or failed (401, 403, 5xx,
/// no connection, a timeout): it is the cluster, not the snapshots, and marking every snapshot
/// left as failing would say otherwise. A 404 (deleted since listed) does not count.
pub const FAIL_STOP: u32 = 3;
/// Written to the file every this many measurements, so a run cut short keeps its work.
pub const SAVE_EVERY: usize = 20;
/// Origin of every request (`X-Opaque-Id`, Requests › Cost: `job:repo.size`).
pub const ORIGIN: &str = "repo-size";
/// Where a person sets the capacity the pages compare the size with.
pub const CAPACITY_WHERE: &str = "Edit cluster › backupCapacity";

/* ------------------------------------------ the file ------------------------------------------ */

/// One snapshot as kept. `incremental`/`total` are both set or both absent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Snap {
    /// Start time, epoch ms (`_cat/snapshots` start_epoch). `None` when the listing gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    /// SUCCESS, PARTIAL, FAILED… as the listing said.
    #[serde(default)]
    pub state: String,
    /// What this snapshot added to the repository (`stats.incremental.size_in_bytes`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental: Option<u64>,
    /// Everything it needs to restore, shared files included (`stats.total.size_in_bytes`).
    /// Never added up: snapshots share files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<i64>,
    /// Why the last ask failed; it is asked again by a later run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The sizes per index and shard (since 0.3.104): index → [inc0, tot0, inc1, tot1, …] by
    /// shard number, finished shards only (0, 0 for one that failed). The pages' proof of the
    /// repository size (`ui/js/core/repo-proof.js`). Absent in a file written before: such a
    /// snapshot is asked again, after the new ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shards: Option<BTreeMap<String, Vec<u64>>>,
    /// Asked, and the answer had no per-index sizes to keep (or more than `MAX_SHARDS`): not
    /// asked again for them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_shards: bool,
}

impl Snap {
    pub fn measured(&self) -> bool {
        self.incremental.is_some() && self.total.is_some()
    }

    /// Measured, and per shard as far as the answer allowed: never asked again.
    pub fn complete(&self) -> bool {
        self.measured() && (self.shards.is_some() || self.no_shards)
    }
}

/// One repository as kept.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Repo {
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The fs location, or bucket/base_path, from the repository's settings.
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_: Option<String>,
    /// The listing could not be read on the last run: the snapshots kept are those of the run
    /// before, not pruned, and the figure is not whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Snapshots running when last listed: not asked, not kept.
    #[serde(default)]
    pub in_progress: u64,
    /// Finished snapshots by name.
    #[serde(default)]
    pub snapshots: BTreeMap<String, Snap>,
}

/// What a run did and found, said on the page ("measured 60 of 212 snapshots") and in Jobs.
/// Every field has its default, so a file written by another version still reads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RunSummary {
    pub started_at: i64,
    pub ended_at: i64,
    /// `timer`, `manual:<user>`, `retry`.
    pub trigger: String,
    /// `_status` calls this run sent.
    pub asked: u64,
    /// Of them, answered with a size.
    pub measured: u64,
    /// After the run: finished snapshots listed, of them measured, of them failing.
    pub of: u64,
    pub counted: u64,
    pub failed: u64,
    /// Finished snapshots not asked yet (the cap, the time limit, a stop).
    pub more: u64,
    pub in_progress: u64,
    /// Repositories whose listing could not be read.
    #[serde(default)]
    pub unlisted: Vec<String>,
    /// Why the run ended before asking everything (the cap, a stop, busy), if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// The repositories could not be read at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One cluster's file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClusterFile {
    #[serde(default)]
    pub version: u32,
    /// The cluster's address when it was measured (userinfo removed): a cluster id that now
    /// points somewhere else starts afresh — another cluster's snapshots are never shown for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// When a run last read the repositories (epoch ms); `None`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_at: Option<i64>,
    /// The server-local day of the last scheduled run that read the repositories: the next is
    /// due `EVERY_DAYS` later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scheduled_day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunSummary>,
    #[serde(default)]
    pub repos: BTreeMap<String, Repo>,
}

/// Counts over a file, as the summary says them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub of: u64,
    pub counted: u64,
    pub failed: u64,
    pub more: u64,
    pub in_progress: u64,
}

impl ClusterFile {
    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for r in self.repos.values() {
            c.in_progress += r.in_progress;
            for s in r.snapshots.values() {
                c.of += 1;
                if s.measured() {
                    c.counted += 1;
                } else if s.error.is_some() {
                    c.failed += 1;
                } else {
                    c.more += 1;
                }
            }
        }
        c
    }

    pub fn unlisted(&self) -> Vec<String> {
        self.repos.iter().filter(|(_, r)| r.error.is_some()).map(|(n, _)| n.clone()).collect()
    }

    /// The local day of the last scheduled run.
    pub fn last_day(&self) -> Option<NaiveDate> {
        self.last_scheduled_day.as_deref().and_then(crate::volume::schedule::parse_day)
    }
}

/* ------------------------------------- reading the answers ------------------------------------- */

/// Where a repository keeps its data, from its settings: the fs `location`, or bucket (or
/// Azure container) and `base_path`, else a `url` or `path`. The same reading as the pages'
/// (`ui/js/core/state.js` repoLocation).
pub fn repo_where(settings: &Value) -> Option<String> {
    let s = |k: &str| settings.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    if let Some(l) = s("location") {
        return Some(l.to_string());
    }
    let with_base = |b: &str| match s("base_path") {
        Some(p) => format!("{b}/{p}"),
        None => b.to_string(),
    };
    if let Some(b) = s("bucket") {
        return Some(with_base(b));
    }
    if let Some(c) = s("container") {
        return Some(with_base(c));
    }
    s("url").or_else(|| s("path")).map(String::from)
}

/// The repositories of a `GET /_snapshot` answer: name, type, where.
pub fn parse_repos(v: &Value) -> Result<Vec<(String, String, Option<String>)>, String> {
    let o = v.as_object().ok_or("the repository list is not an object")?;
    Ok(o.iter().map(|(name, r)| {
        let kind = r.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        let w = r.get("settings").and_then(repo_where);
        (name.clone(), kind, w)
    }).collect())
}

/// One row of a `_cat/snapshots` listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub state: String,
    pub start: Option<i64>,
}

impl Listed {
    pub fn running(&self) -> bool {
        self.state.eq_ignore_ascii_case("IN_PROGRESS")
    }
}

/// The listing's path: whole (no size limit), the three columns needed.
pub fn listing_path(repo: &str) -> String {
    format!("/_cat/snapshots/{}?format=json&h=id,status,start_epoch", crate::fleet::catalogue::enc(repo))
}

/// The status path of one snapshot.
pub fn status_path(repo: &str, snap: &str) -> String {
    format!("/_snapshot/{}/{}/_status", crate::fleet::catalogue::enc(repo), crate::fleet::catalogue::enc(snap))
}

/// The rows of a `_cat/snapshots` answer (strings, as _cat gives them).
pub fn parse_listing(v: &Value) -> Result<Vec<Listed>, String> {
    let rows = v.as_array().ok_or("the snapshot listing is not a list")?;
    Ok(rows.iter().filter_map(|r| {
        let id = r.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
        let state = r.get("status").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
        let start = r.get("start_epoch").and_then(|v| v.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| v.as_i64()))
            .map(|s| s * 1000);
        Some(Listed { id, state, start })
    }).collect())
}

/// More shards than this in one snapshot are not kept per shard (the file stays small enough to
/// send to a page): the size of such a repository stays "at least".
pub const MAX_SHARDS: usize = 20_000;

/// The per-shard sizes of a `_status` answer: index → [inc0, tot0, inc1, tot1, …] by shard
/// number. A shard that did not finish (stage other than DONE) is 0, 0: what it uploaded may be
/// referenced by nothing, and counting it could pass the real size. `None` when the answer has no
/// per-index sizes, or more than `MAX_SHARDS` shards.
pub fn parse_shards(v: &Value) -> Option<BTreeMap<String, Vec<u64>>> {
    let s = v.get("snapshots").and_then(Value::as_array).and_then(|a| a.first())?;
    let indices = s.get("indices").and_then(Value::as_object)?;
    let mut out = BTreeMap::new();
    let mut n_shards = 0usize;
    for (name, ix) in indices {
        let shards = ix.get("shards").and_then(Value::as_object);
        let ids: Vec<(usize, &Value)> = shards.into_iter().flatten().filter_map(|(k, x)| k.parse::<usize>().ok().map(|n| (n, x))).collect();
        let n = ids.iter().map(|(n, _)| n.saturating_add(1)).max().unwrap_or(0);
        n_shards = n_shards.saturating_add(n);
        if n_shards > MAX_SHARDS {
            return None;
        }
        let mut flat = vec![0u64; 2 * n];
        for (id, x) in ids {
            if !x.get("stage").and_then(Value::as_str).unwrap_or("DONE").eq_ignore_ascii_case("DONE") {
                continue;
            }
            let inc = x.pointer("/stats/incremental/size_in_bytes").and_then(Value::as_u64);
            let tot = x.pointer("/stats/total/size_in_bytes").and_then(Value::as_u64);
            if let (Some(i), Some(t)) = (inc, tot) {
                flat[2 * id] = i;
                flat[2 * id + 1] = t;
            }
        }
        out.insert(name.clone(), flat);
    }
    Some(out)
}

/// The sizes in a `_status` answer of one snapshot: (incremental, total). Elasticsearch before
/// 7.4 reports neither field; that is "could not be measured", never 0.
pub fn parse_status(v: &Value) -> Result<(u64, u64), String> {
    let s = v.get("snapshots").and_then(Value::as_array).and_then(|a| a.first()).ok_or("the answer names no snapshot")?;
    let stats = s.get("stats").ok_or("the answer has no stats")?;
    let inc = stats.pointer("/incremental/size_in_bytes").and_then(Value::as_u64);
    let total = stats.pointer("/total/size_in_bytes").and_then(Value::as_u64);
    match (inc, total) {
        (Some(i), Some(t)) => Ok((i, t)),
        _ => Err("the answer has no incremental and total size (Elasticsearch 7.4 or later reports them)".into()),
    }
}

/// Why a request failed, in words: the kind and the HTTP status, never the body Elasticsearch
/// sent with it.
pub fn failure_reason(res: &Value) -> String {
    let status = res.get("status").and_then(Value::as_u64).filter(|s| *s > 0);
    match (res.get("kind").and_then(Value::as_str), status) {
        (_, Some(401)) => "HTTP 401: the cluster refused the credential".into(),
        (_, Some(403)) => "HTTP 403: the credential may not read snapshots (monitor_snapshot)".into(),
        (_, Some(404)) => "HTTP 404: not found (deleted since it was listed?)".into(),
        (_, Some(429)) => "HTTP 429 Too Many Requests".into(),
        (Some("timeout"), _) => "the request timed out".into(),
        (_, Some(s)) => format!("HTTP {s}"),
        (Some(k), None) => format!("the request failed ({k})"),
        (None, None) => "the request failed".into(),
    }
}

/// What a failed request says about the cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    /// 429, or the core's own request gate is full: busy, tried again when it eases.
    Busy,
    /// 404: this one thing is gone; the cluster is fine.
    Gone,
    /// The cluster refused or failed (401, 403, 5xx, no connection, a timeout): counted
    /// towards `FAIL_STOP`.
    Cluster,
    /// It answered, but not with what was asked (no sizes before 7.4, a malformed body).
    Answer,
}

/// The kind of a failed `es_req` answer.
pub fn fail_kind(res: &Value) -> FailKind {
    let status = res.get("status").and_then(Value::as_u64).filter(|s| *s > 0);
    let kind = res.get("kind").and_then(Value::as_str).unwrap_or("");
    match (status, kind) {
        (Some(429), _) | (_, "overloaded" | "queue_timeout") => FailKind::Busy,
        (Some(404), _) => FailKind::Gone,
        _ => FailKind::Cluster,
    }
}

/* ------------------------------------------ the rules ------------------------------------------ */

/// A repository's listing as read now: what is still listed keeps its measurement, what is gone
/// is pruned, new finished snapshots are added unmeasured, running ones are counted only. A
/// snapshot deleted and taken again under the same name (its start differs from the one kept)
/// is a different snapshot: its entry starts unmeasured. (`_cat/snapshots` has no uuid column,
/// so the start time is what tells them apart.) Returns how many entries were pruned.
pub fn apply_listing(repo: &mut Repo, listed: &[Listed]) -> usize {
    let mut next: BTreeMap<String, Snap> = BTreeMap::new();
    let mut running = 0;
    for l in listed {
        if l.running() {
            running += 1;
            continue;
        }
        let mut s = repo.snapshots.remove(&l.id).unwrap_or_default();
        if s.start.is_some() && l.start.is_some() && s.start != l.start {
            s = Snap::default();
        }
        s.state = l.state.clone();
        if l.start.is_some() {
            s.start = l.start;
        }
        next.insert(l.id.clone(), s);
    }
    // What is left in the old map is what the listing no longer names.
    let pruned = repo.snapshots.len();
    repo.snapshots = next;
    repo.in_progress = running;
    repo.error = None;
    pruned
}

/// What a run asks, in order, at most `cap`: finished snapshots never measured — newest first,
/// so the last days' rate is known soonest — then those that failed before, then those measured
/// before 0.3.104 without their per-shard sizes. A complete one is never asked again.
pub fn plan(file: &ClusterFile, cap: usize) -> Vec<(String, String)> {
    type Row<'a> = (Option<i64>, &'a String, &'a String);
    let (mut fresh, mut again, mut reshard): (Vec<Row>, Vec<Row>, Vec<Row>) = (vec![], vec![], vec![]);
    for (rn, r) in &file.repos {
        for (sn, s) in &r.snapshots {
            if s.complete() {
                continue;
            }
            if s.measured() { reshard.push((s.start, rn, sn)) } else if s.error.is_some() { again.push((s.start, rn, sn)) } else { fresh.push((s.start, rn, sn)) }
        }
    }
    let newest_first = |a: &Row, b: &Row| b.0.cmp(&a.0).then(a.1.cmp(b.1)).then(a.2.cmp(b.2));
    fresh.sort_by(newest_first);
    again.sort_by(newest_first);
    reshard.sort_by(newest_first);
    fresh.into_iter().chain(again).chain(reshard).take(cap).map(|(_, r, s)| (r.clone(), s.clone())).collect()
}

/// Whether the timer's run of a cluster is due at `local`: its place `planned` has come today
/// and the last scheduled run is `EVERY_DAYS` days back or more (or there was none).
/// `any_time`: the cluster's heavy-job window leaves its place out, so it runs whenever the
/// window is open on a due day.
pub fn due(local: NaiveDateTime, planned: NaiveTime, last: Option<NaiveDate>, any_time: bool) -> bool {
    let day_due = last.is_none_or(|l| local.date() >= l + Duration::days(EVERY_DAYS));
    day_due && (any_time || local.time() >= planned)
}

/// When the timer next runs a cluster, local time: now when due, else the place on the due day.
pub fn next_due(local: NaiveDateTime, planned: NaiveTime, last: Option<NaiveDate>) -> NaiveDateTime {
    match last {
        None if local.time() >= planned => local,
        None => local.date().and_time(planned),
        Some(l) => {
            let day = l + Duration::days(EVERY_DAYS);
            if day < local.date() || (day == local.date() && local.time() >= planned) { local } else { day.and_time(planned) }
        }
    }
}

pub fn at_time() -> NaiveTime {
    NaiveTime::from_hms_opt(AT.0, AT.1, 0).unwrap_or_default()
}

/// The note a run's record carries: "measured 60 of 212 snapshots · 152 left for the next run".
pub fn note(c: &Counts, unlisted: usize) -> String {
    let mut parts = vec![format!("{} of {} snapshots measured", c.counted, c.of)];
    if c.more > 0 {
        parts.push(format!("{} left for the next run", c.more));
    }
    if c.failed > 0 {
        parts.push(format!("{} could not be measured", c.failed));
    }
    if c.in_progress > 0 {
        parts.push(format!("{} running, not measured", c.in_progress));
    }
    if unlisted > 0 {
        parts.push(format!("{unlisted} repositories not listed"));
    }
    parts.join(" · ")
}

/* ------------------------------------------ the store ------------------------------------------ */

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root }
    }

    fn path(&self, cluster: &str) -> PathBuf {
        self.root.join(format!("{}.json", crate::fleet::store::escape(cluster)))
    }

    /// The cluster's file; empty when there is none. Any other failure (unreadable, not this
    /// format) is an error: the caller says so and writes nothing — a file that cannot be read
    /// is never replaced by an empty one, which would lose every measurement in it.
    pub fn read(&self, cluster: &str) -> Result<ClusterFile, String> {
        match crate::worker::read_json_retry::<ClusterFile>(&self.path(cluster)) {
            Ok(Some(f)) => Ok(f),
            Ok(None) => Ok(ClusterFile::default()),
            Err(e) => {
                tracing::warn!(cluster, error = %e, "repository sizes: the file could not be read; left as it is");
                Err(e)
            }
        }
    }

    pub fn write(&self, cluster: &str, f: &ClusterFile) -> Result<(), String> {
        let mut f = f.clone();
        f.version = FORMAT_VERSION;
        let body = serde_json::to_vec(&f).map_err(|e| e.to_string())?;
        crate::volume::store::write_atomic(&self.path(cluster), &body)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/* ------------------------------------------ the state ------------------------------------------ */

/// One cluster's run, in memory (about this process).
#[derive(Clone, Debug, Default)]
pub struct RunState {
    /// Started and waiting for the one permit (another cluster is being measured).
    pub queued: bool,
    /// Measuring now: it holds the permit and passed the gates again.
    pub running: bool,
    /// When a person last started it, for the once-a-minute limit.
    pub asked_at: Option<u64>,
}

/// A cluster's last scheduled day as read from its file, with the address it was read for.
pub(crate) type LastDay = (Option<String>, Option<NaiveDate>);

/// The core's handle: the store, the runs going, the timer's memory.
pub struct RepoSize {
    pub store: Option<Store>,
    pub(crate) runs: parking_lot::Mutex<HashMap<String, RunState>>,
    /// One cluster measured at a time, whoever started it.
    pub(crate) permits: std::sync::Arc<tokio::sync::Semaphore>,
    pub(crate) ticking: std::sync::atomic::AtomicBool,
    /// The timer's tries per cluster on its due day: (local day, tries, last try ms).
    pub(crate) tries: parking_lot::Mutex<HashMap<String, (String, u32, i64)>>,
    /// Busy waits per cluster today: from the second, it moves to its quietest hour.
    pub(crate) deferrals: parking_lot::Mutex<HashMap<String, (String, u32)>>,
    pub(crate) quiet: parking_lot::Mutex<HashMap<String, NaiveDateTime>>,
    /// The last scheduled day per cluster, read from its file once and kept, with the address
    /// it was read for.
    pub(crate) last_day: parking_lot::Mutex<HashMap<String, LastDay>>,
    /// Calls per run and the pause between them (tests make them small).
    pub(crate) cap: std::sync::atomic::AtomicUsize,
    pub(crate) pace_ms: std::sync::atomic::AtomicU64,
    /// A run's time limit (tests make it small).
    pub(crate) run_limit_ms: std::sync::atomic::AtomicU64,
    /// Tests: the server local time the gates read, in place of the clock.
    pub(crate) clock: parking_lot::Mutex<Option<NaiveDateTime>>,
}

impl RepoSize {
    pub fn open(data_dir: Option<&Path>) -> RepoSize {
        RepoSize {
            store: data_dir.map(|d| Store::new(d.join(DIR))),
            runs: Default::default(),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            ticking: Default::default(),
            tries: Default::default(),
            deferrals: Default::default(),
            quiet: Default::default(),
            last_day: Default::default(),
            cap: std::sync::atomic::AtomicUsize::new(CAP_PER_RUN),
            pace_ms: std::sync::atomic::AtomicU64::new(PACE_MS),
            run_limit_ms: std::sync::atomic::AtomicU64::new(RUN_LIMIT_MS),
            clock: Default::default(),
        }
    }

    /// (running, queued), read together: a run passes from queued to running in one step
    /// (`begin`), and two reads either side of it would see neither — a run going said idle.
    pub fn status(&self, cluster: &str) -> (bool, bool) {
        self.runs.lock().get(cluster).map_or((false, false), |r| (r.running, r.queued))
    }

    /// Queued or measuring: a second run of the cluster is refused.
    pub fn taken(&self, cluster: &str) -> bool {
        self.runs.lock().get(cluster).is_some_and(|r| r.queued || r.running)
    }

    /// Take the cluster for a run, atomically: false when one is queued or measuring already.
    pub fn reserve(&self, cluster: &str) -> bool {
        let mut runs = self.runs.lock();
        let r = runs.entry(cluster.to_string()).or_default();
        if r.queued || r.running {
            return false;
        }
        r.queued = true;
        true
    }

    /// The queued run holds the permit and passed the gates: measuring.
    pub fn begin(&self, cluster: &str) {
        let mut runs = self.runs.lock();
        let r = runs.entry(cluster.to_string()).or_default();
        r.queued = false;
        r.running = true;
    }

    /// The run ended, whichever way.
    pub fn end(&self, cluster: &str) {
        if let Some(r) = self.runs.lock().get_mut(cluster) {
            r.queued = false;
            r.running = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(id: &str, state: &str, start_s: i64) -> Listed {
        Listed { id: id.into(), state: state.into(), start: Some(start_s * 1000) }
    }
    fn measured(inc: u64, total: u64) -> Snap {
        Snap { state: "SUCCESS".into(), incremental: Some(inc), total: Some(total), measured_at: Some(1), ..Default::default() }
    }

    #[test]
    fn where_is_the_location_or_the_bucket_and_base_path() {
        assert_eq!(repo_where(&json!({ "location": "/mnt/backup/es" })).as_deref(), Some("/mnt/backup/es"));
        assert_eq!(repo_where(&json!({ "bucket": "logs-archive", "base_path": "es-snapshots" })).as_deref(), Some("logs-archive/es-snapshots"));
        assert_eq!(repo_where(&json!({ "bucket": "b" })).as_deref(), Some("b"));
        assert_eq!(repo_where(&json!({ "container": "c", "base_path": "p" })).as_deref(), Some("c/p"));
        assert_eq!(repo_where(&json!({ "url": "http://x/y" })).as_deref(), Some("http://x/y"));
        assert_eq!(repo_where(&json!({})), None);
        let r = parse_repos(&json!({ "nightly": { "type": "fs", "settings": { "location": "/mnt/a" } }, "s3": { "type": "s3", "settings": { "bucket": "b", "base_path": "p" } } })).unwrap();
        assert_eq!(r, vec![("nightly".into(), "fs".into(), Some("/mnt/a".into())), ("s3".into(), "s3".into(), Some("b/p".into()))]);
        assert!(parse_repos(&json!([])).is_err());
    }

    #[test]
    fn the_listing_and_the_status_are_read_and_a_missing_size_is_not_zero() {
        let rows = parse_listing(&json!([{ "id": "a", "status": "SUCCESS", "start_epoch": "1700000000" }, { "id": "b", "status": "in_progress" }, { "status": "x" }])).unwrap();
        assert_eq!(rows, vec![listed("a", "SUCCESS", 1_700_000_000), Listed { id: "b".into(), state: "IN_PROGRESS".into(), start: None }]);
        assert!(rows[1].running());
        let st = json!({ "snapshots": [{ "stats": { "incremental": { "size_in_bytes": 10 }, "total": { "size_in_bytes": 400 } } }] });
        assert_eq!(parse_status(&st), Ok((10, 400)));
        assert!(parse_status(&json!({ "snapshots": [{ "stats": { "size_in_bytes": 5 } }] })).is_err(), "before 7.4: not measured, not 0");
        assert!(parse_status(&json!({ "snapshots": [] })).is_err());
        assert_eq!(listing_path("my repo"), "/_cat/snapshots/my%20repo?format=json&h=id,status,start_epoch");
        assert_eq!(status_path("r", "s/1"), "/_snapshot/r/s%2F1/_status");
        assert_eq!(failure_reason(&json!({ "ok": false, "status": 403, "json": { "secret": 1 } })), "HTTP 403: the credential may not read snapshots (monitor_snapshot)");
        assert_eq!(failure_reason(&json!({ "ok": false, "kind": "timeout", "status": 0 })), "the request timed out");
    }

    #[test]
    fn a_listing_prunes_what_is_gone_keeps_what_was_measured_and_skips_what_runs() {
        let mut r = Repo::default();
        r.snapshots.insert("old".into(), measured(5, 50));
        r.snapshots.insert("kept".into(), measured(7, 70));
        r.error = Some("earlier failure".into());
        let pruned = apply_listing(&mut r, &[listed("kept", "SUCCESS", 2), listed("new", "PARTIAL", 3), listed("run", "IN_PROGRESS", 4)]);
        assert_eq!(pruned, 1, "old is no longer listed");
        assert_eq!(r.snapshots.keys().cloned().collect::<Vec<_>>(), vec!["kept".to_string(), "new".to_string()], "the running one is not kept");
        assert_eq!(r.snapshots["kept"].incremental, Some(7), "a measured snapshot keeps its size");
        assert!(!r.snapshots["new"].measured());
        assert_eq!((r.in_progress, r.error.clone()), (1, None));
    }

    #[test]
    fn the_plan_never_asks_a_measured_snapshot_and_stops_at_the_cap() {
        let mut f = ClusterFile::default();
        let mut r = Repo::default();
        r.snapshots.insert("m".into(), Snap { shards: Some(BTreeMap::new()), ..measured(1, 1) });
        r.snapshots.insert("a".into(), Snap { start: Some(1000), state: "SUCCESS".into(), ..Default::default() });
        r.snapshots.insert("b".into(), Snap { start: Some(3000), state: "SUCCESS".into(), ..Default::default() });
        r.snapshots.insert("e".into(), Snap { start: Some(9000), state: "FAILED".into(), error: Some("x".into()), ..Default::default() });
        f.repos.insert("r".into(), r);
        let all = plan(&f, 10);
        assert_eq!(all, vec![("r".into(), "b".into()), ("r".into(), "a".into()), ("r".into(), "e".into())], "new ones newest first, failed ones after");
        assert_eq!(plan(&f, 2).len(), 2, "the cap");
        assert!(!all.iter().any(|(_, s)| s == "m"), "never asked twice");
        let c = f.counts();
        assert_eq!((c.of, c.counted, c.failed, c.more), (4, 1, 1, 2));
        assert_eq!(note(&c, 0), "1 of 4 snapshots measured · 2 left for the next run · 1 could not be measured");
    }

    #[test]
    fn the_per_shard_sizes_are_kept_finished_shards_only_and_none_past_the_limit() {
        let st = |i: u64, t: u64| json!({ "incremental": { "size_in_bytes": i }, "total": { "size_in_bytes": t } });
        let v = json!({ "snapshots": [{ "stats": st(1, 2), "indices": {
            "logs": { "shards": { "1": { "stage": "DONE", "stats": st(3, 30) }, "0": { "stage": "DONE", "stats": st(1, 10) } } },
            "bad": { "shards": { "0": { "stage": "FAILURE", "stats": st(9, 90) }, "2": { "stage": "DONE", "stats": st(2, 20) } } } } }] });
        let s = parse_shards(&v).unwrap();
        assert_eq!(s["logs"], vec![1, 10, 3, 30], "by shard number");
        assert_eq!(s["bad"], vec![0, 0, 0, 0, 2, 20], "a shard that did not finish is 0, 0; one not in the answer too");
        assert_eq!(parse_shards(&json!({ "snapshots": [{ "stats": st(1, 2) }] })), None, "no per-index sizes");
        assert_eq!(parse_shards(&json!({ "snapshots": [] })), None);
        let many: serde_json::Map<String, Value> = (0..=MAX_SHARDS).map(|n| (n.to_string(), json!({ "stage": "DONE", "stats": st(1, 1) }))).collect();
        assert_eq!(parse_shards(&json!({ "snapshots": [{ "indices": { "big": { "shards": many } } }] })), None, "past the limit: not kept");
        for id in ["4000000000", "18446744073709551615"] {
            assert_eq!(parse_shards(&json!({ "snapshots": [{ "indices": { "odd": { "shards": { id: { "stage": "DONE", "stats": st(1, 1) } } } } }] })), None,
                       "a shard number past the limit allocates nothing, and does not overflow");
        }
    }

    #[test]
    fn a_snapshot_measured_before_the_per_shard_sizes_is_asked_again_once_after_the_new_ones() {
        let mut f = ClusterFile::default();
        let mut r = Repo::default();
        r.snapshots.insert("old".into(), Snap { start: Some(5000), ..measured(1, 1) });
        r.snapshots.insert("done".into(), Snap { start: Some(6000), shards: Some(BTreeMap::new()), ..measured(1, 1) });
        r.snapshots.insert("none".into(), Snap { start: Some(7000), no_shards: true, ..measured(1, 1) });
        r.snapshots.insert("new".into(), Snap { start: Some(1000), state: "SUCCESS".into(), ..Default::default() });
        r.snapshots.insert("err".into(), Snap { start: Some(2000), error: Some("x".into()), ..Default::default() });
        f.repos.insert("r".into(), r);
        assert_eq!(plan(&f, 10), vec![("r".into(), "new".into()), ("r".into(), "err".into()), ("r".into(), "old".into())]);
        assert!(!f.repos["r"].snapshots["old"].complete() && f.repos["r"].snapshots["none"].complete() && f.repos["r"].snapshots["done"].complete());
        assert_eq!(f.counts().counted, 3, "its sizes stay counted meanwhile");
        // A 0.3.103 entry reads as measured, not complete; the new fields round-trip, absent when empty.
        let old: Snap = serde_json::from_value(json!({ "start": 1, "state": "SUCCESS", "incremental": 1, "total": 2 })).unwrap();
        assert!(old.measured() && !old.complete());
        let s = Snap { shards: Some([("i".to_string(), vec![1, 2])].into()), ..measured(1, 2) };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!((v["shards"].clone(), v.get("noShards")), (json!({ "i": [1, 2] }), None));
        assert_eq!(serde_json::from_value::<Snap>(v).unwrap(), s);
        assert_eq!(serde_json::to_value(Snap { no_shards: true, ..measured(1, 2) }).unwrap()["noShards"], json!(true));
    }

    #[test]
    fn a_run_is_queued_then_running_then_free_and_never_seen_as_neither_in_between() {
        let rs = RepoSize::open(None);
        assert_eq!(rs.status("c"), (false, false));
        assert!(rs.reserve("c") && !rs.reserve("c"));
        assert_eq!(rs.status("c"), (false, true));
        rs.begin("c");
        assert_eq!(rs.status("c"), (true, false));
        rs.end("c");
        assert_eq!(rs.status("c"), (false, false));
        // Read while another thread begins and ends runs: always one of the three states, read
        // together — never "free" while the run is only passing from queued to running.
        let rs = std::sync::Arc::new(RepoSize::open(None));
        assert!(rs.reserve("c"));
        let go = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (r2, g2) = (rs.clone(), go.clone());
        let flip = std::thread::spawn(move || {
            while g2.load(std::sync::atomic::Ordering::Relaxed) {
                r2.begin("c");
                // Back to queued in one step, as a new run's reserve after `end` would leave it.
                let mut runs = r2.runs.lock();
                let r = runs.get_mut("c").unwrap();
                (r.running, r.queued) = (false, true);
            }
        });
        for _ in 0..200_000 {
            assert_ne!(rs.status("c"), (false, false), "a run passing from queued to running was read as free");
        }
        go.store(false, std::sync::atomic::Ordering::Relaxed);
        flip.join().unwrap();
    }

    #[test]
    fn due_every_five_days_at_its_place() {
        let at = |s: &str| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let place = NaiveTime::from_hms_opt(2, 30, 0).unwrap();
        assert!(!due(at("2026-12-01 02:29"), place, None, false), "not before its place");
        assert!(due(at("2026-12-01 02:30"), place, None, false), "never measured: the first day");
        assert!(!due(at("2026-12-05 09:00"), place, Some(d("2026-12-01")), false), "four days on: not yet");
        assert!(!due(at("2026-12-06 02:29"), place, Some(d("2026-12-01")), false));
        assert!(due(at("2026-12-06 02:30"), place, Some(d("2026-12-01")), false), "five days on, at its place");
        assert!(due(at("2026-12-09 11:00"), place, Some(d("2026-12-01")), false), "missed: the first tick after");
        assert!(due(at("2026-12-06 00:10"), place, Some(d("2026-12-01")), true), "a window that leaves its place out: any time open");
        assert_eq!(next_due(at("2026-12-03 10:00"), place, Some(d("2026-12-01"))), at("2026-12-06 02:30"));
        assert_eq!(next_due(at("2026-12-09 10:00"), place, Some(d("2026-12-01"))), at("2026-12-09 10:00"), "overdue: now");
        assert_eq!(next_due(at("2026-12-01 01:00"), place, None), at("2026-12-01 02:30"));
    }

    #[test]
    fn the_file_round_trips_and_reads_empty_when_missing() {
        let dir = std::env::temp_dir().join(format!("ep-repo-size-{}", std::process::id()));
        let s = Store::new(dir.clone());
        assert_eq!(s.read("a/b"), Ok(ClusterFile::default()));
        let mut f = ClusterFile { measured_at: Some(5), last_scheduled_day: Some("2026-12-01".into()), ..Default::default() };
        f.repos.insert("r".into(), Repo { kind: "fs".into(), where_: Some("/x".into()), snapshots: [("s".to_string(), measured(1, 2))].into(), ..Default::default() });
        s.write("a/b", &f).unwrap();
        let back = s.read("a/b").unwrap();
        assert_eq!(back.repos, f.repos);
        assert_eq!(back.version, FORMAT_VERSION);
        assert_eq!(back.last_day(), NaiveDate::from_ymd_opt(2026, 12, 1));
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains('/')));
        // Not this format: an error, never an empty file.
        std::fs::write(s.path("bad"), b"{ not json").unwrap();
        assert!(s.read("bad").is_err());
        // Written by a version with fewer fields: every missing one is its default.
        std::fs::write(s.path("old"), br#"{"version":1,"lastRun":{"startedAt":5},"repos":{"r":{"snapshots":{"s":{}}}}}"#).unwrap();
        let old = s.read("old").unwrap();
        assert_eq!(old.last_run.map(|r| (r.started_at, r.asked)), Some((5, 0)));
        assert!(!old.repos["r"].snapshots["s"].measured());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_snapshot_taken_again_under_the_same_name_starts_unmeasured() {
        let mut r = Repo::default();
        r.snapshots.insert("daily".into(), Snap { start: Some(2_000), ..measured(5, 50) });
        r.snapshots.insert("same".into(), Snap { start: Some(3_000), ..measured(6, 60) });
        apply_listing(&mut r, &[listed("daily", "SUCCESS", 9), listed("same", "SUCCESS", 3)]);
        assert!(!r.snapshots["daily"].measured(), "another start: another snapshot");
        assert_eq!(r.snapshots["daily"].start, Some(9_000));
        assert_eq!(r.snapshots["same"].incremental, Some(6), "the same start keeps its size");
    }

    #[test]
    fn a_failure_is_busy_gone_or_the_clusters() {
        assert_eq!(fail_kind(&json!({ "ok": false, "status": 429 })), FailKind::Busy);
        assert_eq!(fail_kind(&json!({ "ok": false, "status": 0, "kind": "overloaded" })), FailKind::Busy);
        assert_eq!(fail_kind(&json!({ "ok": false, "status": 404 })), FailKind::Gone);
        for r in [json!({ "status": 401 }), json!({ "status": 403 }), json!({ "status": 503 }), json!({ "status": 0, "kind": "timeout" }), json!({ "status": 0, "kind": "network" })] {
            assert_eq!(fail_kind(&r), FailKind::Cluster, "{r}");
        }
    }
}
