//! The space a cluster's snapshot repositories use, measured by the core when a person presses
//! Measure, and kept per cluster (docs/HANDBOOK.md "Snapshot sizes", docs/JOBS.md `repo.size`).
//!
//! Elasticsearch does not report how big a snapshot repository is. What it does report, per
//! snapshot and per shard (`_snapshot/<repo>/<snapshot>/_status`), is `incremental` — the files
//! that snapshot uploaded, none of them in the repository before it — and `total` — every file
//! it references. From those, over every kept snapshot, made by hand or by SLM alike (owner,
//! 2026-12-04: "size should calculate by repo size used, not because manual or automated"):
//!
//! ```text
//!   per shard, kept snapshots oldest first:   L = 0;  for each:  L = max(L + incremental, total)
//!   the repository:                           the sum of L over its shards
//! ```
//!
//! That is the space used by the kept snapshots, worked out from Elasticsearch's snapshot
//! statistics for them. Never above what they use: what a snapshot uploaded was in no snapshot
//! before it, so it adds to what L already stands for, and every file it references is held. It
//! reads "at least" on direct evidence that it is short (`repo_figure`), each with its own
//! reason — among them a snapshot in the middle that a Measure saw and a later Measure found
//! deleted (`apply_listing`). Its limit, said wherever the figure is: after a snapshot in the
//! middle was deleted before any Measure had listed it (before the first Measure, or taken and
//! deleted between two), or an index was deleted and created again under the same name, the
//! figure can be short without a sign (the statistics name shards by index name, and show only
//! what the kept snapshots reference).
//!
//! "Oldest first" is by each snapshot's start in milliseconds as its `_status` answer gives it
//! (`start_time_in_millis`), else the listing's start in seconds. Snapshots that tie are taken in
//! the order that gives the smaller figure, no evidence is read between them, and the figure is
//! "at least" when another order would give more.
//!
//! Measured only when a person asks (owner, 2026-12-04: "size measurement, required only by
//! manual, not automated"): `REPO_SIZE_RUN` (Snapshots › Backup disk, Reports), or the job's Run
//! now on Jobs. Nothing measures on a timer.
//!
//! ```text
//!   REPO_SIZE_RUN (a person, ≤ 1/min/cluster) ──▶ measure(cluster)
//!                                                   ├── GET /_snapshot?local=false        repositories, where, read-only
//!                                                   ├── GET /_cat/snapshots/<repo>        each listing: id, status, start
//!                                                   ├── prune what is no longer listed
//!                                                   ├── GET …/<snap>/_status × ≤ cap      new finished snapshots only,
//!                                                   │                                     one at a time, paced
//!                                                   └── size_of: the figure, kept with when and by whom
//!   <data>/repo-size/<escaped cluster id>.json         per snapshot: incremental, total; the figure
//!   <data>/repo-size/shards/<escaped cluster id>.json  per snapshot and shard (ShardBook), read only by a run
//! ```
//!
//! The figure is worked out here, once, at the end of each run, and kept: the pages and the
//! scraper only show it (one definition). A snapshot still running is not asked (its size is not
//! final) and not stored; one that could not be measured is `error`, never 0.
//!
//! Pure here: the format, the reading of Elasticsearch's answers, what to ask next and the
//! figure. The core's side (requests, the messages) is `bridge/repo_size_api.rs`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// `<data>/repo-size/`: one file per cluster.
pub const DIR: &str = "repo-size";
/// `<data>/repo-size/shards/`: one per-shard file per cluster.
pub const SHARDS_DIR: &str = "shards";
pub const FORMAT_VERSION: u32 = 1;
pub const BOOK_VERSION: u32 = 2;
/// Which definition the kept figure was worked out by (the pages' `REPO_SIZE_DEF`, Play's
/// `repoSize.def`). 3: the space used by the kept snapshots, per shard, every kept snapshot.
/// 4: the same, ordered by start in milliseconds, ties taken low, a deletion between two Measures
/// read as "at least", and the read-only and same-place rules of 0.3.104's review.
pub const SIZE_DEF: u32 = 4;
/// `_status` calls one run sends one cluster, at most. Measure again goes on from there.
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
/// More shards than this in one snapshot are not kept per shard: its repository's figure is then
/// from the snapshot totals, "at least".
pub const MAX_SHARDS: usize = 20_000;
/// The per-shard figures one cluster's book holds, at most, in memory and on disk (production's
/// core runs in 1 GB). A run that would pass it stops counting there: the snapshots left are not
/// measured and the figure is "at least", with that reason. 1,000,000 figures are about 24 MB in
/// memory; 168 daily snapshots of 1,500 shards, a large repository, are 252,000.
pub const MAX_BOOK_FIGS: usize = 1_000_000;
/// The book's file, at most, read: a larger one is not read (it is asked anew, under the bound).
pub const MAX_BOOK_FILE_BYTES: u64 = 64 * 1024 * 1024;

/* ------------------------------------------ the file ------------------------------------------ */

/// One snapshot as kept. `incremental`/`total` are both set or both absent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Snap {
    /// Start time, epoch ms (`_cat/snapshots` start_epoch). `None` when the listing gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    /// Start time, epoch ms, as its `_status` answer gave it (`start_time_in_millis`): what
    /// orders the kept snapshots once measured (`order_key`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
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
    /// Its per-shard sizes are in the cluster's `ShardBook`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub per_shard: bool,
    /// Asked, and the answer had no per-shard sizes (or more than `MAX_SHARDS`): not asked again
    /// for them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_shards: bool,
    /// Shards of its answer that did not finish (a stage other than DONE), or carried no sizes:
    /// what they wrote is in no figure.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unfinished: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Snap {
    pub fn measured(&self) -> bool {
        self.incremental.is_some() && self.total.is_some()
    }

    /// Measured, and per shard as far as the answer allowed: never asked again.
    pub fn complete(&self) -> bool {
        self.measured() && (self.per_shard || self.no_shards)
    }

    /// When it may have started, epoch ms, first and last (`start_span`).
    pub fn span(&self) -> (i64, i64) {
        start_span(self.start, self.start_ms)
    }

    /// Where it stands oldest first: the earliest it may have started (`span`); none last.
    pub fn order_key(&self) -> i64 {
        self.span().0
    }
}

/// When a snapshot may have started, epoch ms, first and last: its `_status` start
/// (`start_time_in_millis`) to the millisecond; else the listing's whole second, any millisecond
/// of it; none: last of all. Where the two disagree by more than a second (not checked against a
/// real cluster; docs/HANDBOOK.md "Snapshot sizes") neither is trusted: it may have started
/// anywhere between them. Two snapshots whose spans meet may have started in either order: they
/// tie (`tied_runs`).
pub fn start_span(start: Option<i64>, start_ms: Option<i64>) -> (i64, i64) {
    match (start, start_ms) {
        (Some(s), Some(ms)) if (ms - s).abs() > 1000 => (ms.min(s), ms.max(s.saturating_add(999))),
        (_, Some(ms)) => (ms, ms),
        (Some(s), None) => (s, s.saturating_add(999)),
        (None, None) => (i64::MAX, i64::MAX),
    }
}

/// Over spans in order of their first millisecond: whether each ties with the one before it, a
/// run of ties being every snapshot whose span meets the run's so far (not one neighbour only).
fn tied_runs(spans: &[(i64, i64)]) -> Vec<bool> {
    let mut reach = i64::MIN;
    spans.iter().enumerate().map(|(i, &(lo, hi))| {
        let tied = i > 0 && lo <= reach;
        reach = if tied { reach.max(hi) } else { hi };
        tied
    }).collect()
}

/// A snapshot a Measure knew, found deleted by a later one while an older snapshot of its
/// repository was still kept: its files may still be held by the snapshots after it, and the
/// statistics do not show them. Kept (and the figure "at least") until every snapshot that
/// started after it and was listed when it was found gone is gone too (one taken later was
/// taken without it, and holds none of its files unseen).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Deleted {
    pub name: String,
    /// The earliest it may have started (`Snap::span`) when it was kept.
    pub start: i64,
    /// The kept snapshots either side of it when it was found gone.
    pub before: String,
    pub after: String,
    /// The latest any snapshot listed when it was found gone may have started.
    pub until: i64,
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
    /// The endpoint and named client it is reached through (`repo_via`), when said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// Registered read-only on this cluster (`settings.readonly`, or a `url` repository, which
    /// is always read-only): another cluster writes to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// Snapshots in the middle found deleted between two Measures (`Deleted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<Deleted>,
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
    /// `manual:<user>`, `retry`.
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

/// One repository's figure (`repo_figure`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RepoFigure {
    /// The space its kept snapshots use, when nothing says the figure is short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Else the figure as a lower bound ("at least"); `None` when nothing is measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_least: Option<u64>,
    /// Why it is "at least", each reason in words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
    /// Finished snapshots listed, measured, failing, not asked yet; running when listed.
    pub of: u64,
    pub counted: u64,
    pub failed: u64,
    pub more: u64,
    pub in_progress: u64,
    /// Measuring again could take a reason away (snapshots not measured, not per shard yet, a
    /// listing not read).
    pub again: bool,
    /// Worked out from the per-shard sizes (else from the snapshot totals).
    pub per_shard: bool,
    /// Registered at the same place as this repository (the same type and location): the same
    /// files, counted once in the cluster's figure, under that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_as: Option<String>,
}

/// The cluster's figure, worked out at the end of a run and kept until the next.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Size {
    /// `SIZE_DEF` when it was worked out.
    pub def: u32,
    /// When (the run's end, epoch ms) and by whom: the person who pressed Measure, Run now or
    /// Retry (`None` only in a file written before 0.3.104's review).
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Every repository together, one registered twice at one place counted once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_least: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
    pub of: u64,
    pub counted: u64,
    pub failed: u64,
    pub more: u64,
    pub in_progress: u64,
    pub again: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlisted: Vec<String>,
    pub repos: BTreeMap<String, RepoFigure>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunSummary>,
    /// The figure the last run worked out (`size_of`); `None`: never measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<Size>,
    /// The last run stopped counting at `MAX_BOOK_FIGS`: the snapshots left were not measured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub book_full: bool,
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

/// The service a repository is reached through, from its settings: its `endpoint` (case and a
/// trailing `/` aside) and its named `client` ("default" is the same as none). The same bucket and
/// base path through another endpoint or client may be another store, so another place
/// (`place_key`). `None` when neither is said. The pages' rule is the same (`ui/js/core/volume.js`
/// repoVia).
pub fn repo_via(settings: &Value) -> Option<String> {
    let s = |k: &str| settings.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("");
    let endpoint = s("endpoint").to_ascii_lowercase().trim_end_matches('/').to_string();
    let client = if s("client").eq_ignore_ascii_case("default") { "" } else { s("client") };
    (!endpoint.is_empty() || !client.is_empty()).then(|| format!("{endpoint}|{client}"))
}

/// `settings.readonly`, as Elasticsearch gives it (a string, or a boolean).
fn repo_readonly(settings: &Value) -> bool {
    match settings.get("readonly") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// One repository of a `GET /_snapshot` answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registered {
    pub name: String,
    pub kind: String,
    pub where_: Option<String>,
    pub via: Option<String>,
    pub readonly: bool,
}

/// The repositories of a `GET /_snapshot` answer.
pub fn parse_repos(v: &Value) -> Result<Vec<Registered>, String> {
    let o = v.as_object().ok_or("the repository list is not an object")?;
    Ok(o.iter().map(|(name, r)| {
        let settings = r.get("settings");
        let kind = r.get("type").and_then(Value::as_str).unwrap_or("").to_string();
        Registered {
            name: name.clone(),
            // A `url` repository is read-only whatever its settings say: Elasticsearch never
            // writes to one.
            readonly: kind.eq_ignore_ascii_case("url") || settings.is_some_and(repo_readonly),
            kind,
            where_: settings.and_then(repo_where),
            via: settings.and_then(repo_via),
        }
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

/// The per-shard sizes of one `_status` answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShardFigs {
    /// `<index>#<shard>` → (incremental, total), finished shards only. `#` is never in an index
    /// name, so the key is the shard's.
    pub figs: Vec<(String, u64, u64)>,
    /// Shards that did not finish (stage other than DONE), carried no sizes or no shard number,
    /// and indices that said no shards: left out, never counted as 0 bytes of something.
    pub unfinished: u32,
}

/// The per-shard sizes of a `_status` answer. A shard that did not finish is left out (what it
/// uploaded may be referenced by nothing) and counted in `unfinished`. `None` when the answer has
/// no per-index sizes, or more than `MAX_SHARDS` shards.
pub fn parse_shards(v: &Value) -> Option<ShardFigs> {
    let s = v.get("snapshots").and_then(Value::as_array).and_then(|a| a.first())?;
    let indices = s.get("indices").and_then(Value::as_object)?;
    let mut out = ShardFigs::default();
    let mut n_shards = 0usize;
    for (name, ix) in indices {
        // An index with no shards said: what it wrote is in no figure, so it counts as one
        // shard that did not finish — never as nothing.
        let Some(shards) = ix.get("shards").and_then(Value::as_object) else {
            out.unfinished = out.unfinished.saturating_add(1);
            continue;
        };
        n_shards = n_shards.saturating_add(shards.len());
        if n_shards > MAX_SHARDS {
            return None;
        }
        for (id, x) in shards {
            let Ok(id) = id.parse::<u32>() else {
                out.unfinished = out.unfinished.saturating_add(1);
                continue;
            };
            let done = x.get("stage").and_then(Value::as_str).unwrap_or("DONE").eq_ignore_ascii_case("DONE");
            let inc = x.pointer("/stats/incremental/size_in_bytes").and_then(Value::as_u64);
            let tot = x.pointer("/stats/total/size_in_bytes").and_then(Value::as_u64);
            match (done, inc, tot) {
                (true, Some(i), Some(t)) => out.figs.push((format!("{name}#{id}"), i, t)),
                _ => out.unfinished = out.unfinished.saturating_add(1),
            }
        }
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

/// The snapshot's start in ms from a `_status` answer (`stats.start_time_in_millis`); `None`
/// when it gives none (or 0).
pub fn parse_start_ms(v: &Value) -> Option<i64> {
    v.get("snapshots").and_then(Value::as_array).and_then(|a| a.first())
        .and_then(|s| s.pointer("/stats/start_time_in_millis")).and_then(Value::as_i64).filter(|t| *t > 0)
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
    /// 429, or the core's own request gate is full: busy, asked again by a later Measure.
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
///
/// A snapshot found gone that uploaded to a shard (incremental above 0) an older kept snapshot
/// still holds (`book`, the repository's per-shard sizes as `name` keeps them; without them, any
/// older kept snapshot) was deleted in the middle, not by retention from the oldest end: what it
/// uploaded may still be held by the snapshots after it, and their statistics do not show it. One
/// that uploaded nothing to such a shard (a daily beside a pinned old snapshot that holds
/// `.kibana`) freed nothing a later one holds unseen there. It is kept in `deleted` — the figure
/// reads "at least" — until every snapshot that may have started after it is gone. Starts are
/// compared as spans (`Snap::span`): one known only to the second may have started at any
/// millisecond of it, so it counts as after.
pub fn apply_listing(repo: &mut Repo, listed: &[Listed], book: &ShardBook, name: &str) -> usize {
    let old: Vec<(String, (i64, i64))> = kept_oldest_first(repo).into_iter().map(|(n, s)| (n.clone(), s.span())).collect();
    let mut next: BTreeMap<String, Snap> = BTreeMap::new();
    let mut running = 0;
    // When what the listing names now may have started, running ones too.
    let mut now_spans: Vec<((i64, i64), String)> = vec![];
    let mut stays: std::collections::HashSet<String> = Default::default();
    for l in listed {
        if l.running() {
            running += 1;
            now_spans.push((start_span(l.start, None), l.id.clone()));
            continue;
        }
        let mut s = match repo.snapshots.remove(&l.id) {
            Some(s) if !(s.start.is_some() && l.start.is_some() && s.start != l.start) => {
                stays.insert(l.id.clone());
                s
            }
            // New, or taken again under its name: the one kept is gone.
            _ => Snap::default(),
        };
        s.state = l.state.clone();
        if l.start.is_some() {
            s.start = l.start;
        }
        now_spans.push((s.span(), l.id.clone()));
        next.insert(l.id.clone(), s);
    }
    // What is left in the old map is what the listing no longer names.
    let pruned = repo.snapshots.len();
    // The shards a snapshot uploaded to (incremental above 0); `None`: its figures are not kept.
    let uploaded = |sn: &str| book.get(name, sn).map(|f| f.iter().filter(|e| e.1 > 0).map(|e| e.0).collect::<std::collections::HashSet<u32>>());
    for (i, (gone, (lo, _))) in old.iter().enumerate() {
        if stays.contains(gone) {
            continue;
        }
        let mine = uploaded(gone.as_str());
        if mine.as_ref().is_some_and(|m| m.is_empty()) {
            continue;
        }
        // Retention takes the oldest first: gone with nothing older kept holding a shard it
        // uploaded to is that.
        let before = old[..i].iter().rev().filter(|(n, _)| stays.contains(n)).find(|(n, _)| match (&mine, book.get(name, n)) {
            (Some(m), Some(f)) => f.iter().any(|e| m.contains(&e.0)),
            _ => true,
        });
        let after = now_spans.iter().filter(|((_, hi), n)| *hi >= *lo && n != gone).min_by(|a, b| a.0.0.cmp(&b.0.0).then(a.1.cmp(&b.1)));
        if let (Some((b, _)), Some((_, a))) = (before, after) {
            if !repo.deleted.iter().any(|d| d.name == *gone && d.start == *lo) {
                let until = now_spans.iter().map(|((_, hi), _)| *hi).max().unwrap_or(i64::MAX);
                repo.deleted.push(Deleted { name: gone.clone(), start: *lo, before: b.clone(), after: a.clone(), until });
            }
        }
    }
    // A deletion stops mattering once every snapshot that may have started after it, of those
    // listed when it was found gone, is gone too (a record of an older version kept its keys in
    // whole seconds: the second of `until` counts whole).
    repo.deleted.retain(|d| now_spans.iter().any(|((lo, hi), n)| *hi >= d.start
        && *lo <= d.until.div_euclid(1000).saturating_mul(1000).saturating_add(999) && *n != d.name));
    repo.snapshots = next;
    repo.in_progress = running;
    repo.error = None;
    pruned
}

/// What a run asks, in order, at most `cap`: finished snapshots never measured — newest first,
/// so the last days' rate is known soonest — then those that failed before, then those measured
/// whose per-shard sizes are not kept (the per-shard file was lost). A complete one is never
/// asked again. A repository at the same place as another (`same_place`) is not asked: its
/// snapshots are the other's.
pub fn plan(file: &ClusterFile, cap: usize) -> Vec<(String, String)> {
    type Row<'a> = (Option<i64>, &'a String, &'a String);
    let (mut fresh, mut again, mut reshard): (Vec<Row>, Vec<Row>, Vec<Row>) = (vec![], vec![], vec![]);
    let twice = same_place_of(&file.repos);
    for (rn, r) in file.repos.iter().filter(|(n, _)| !twice.contains_key(*n)) {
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

/// The note a run's record carries: "60 of 212 snapshots measured · 152 left for the next Measure".
pub fn note(c: &Counts, unlisted: usize) -> String {
    let mut parts = vec![format!("{} of {} snapshots measured", c.counted, c.of)];
    if c.more > 0 {
        parts.push(format!("{} left for the next Measure", c.more));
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

/* ------------------------------------------ the figure ------------------------------------------ */

fn plural(n: u64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// A repository's kept snapshots, oldest first (`Snap::order_key`; then by name).
pub fn kept_oldest_first(r: &Repo) -> Vec<(&String, &Snap)> {
    let mut kept: Vec<(&String, &Snap)> = r.snapshots.iter().collect();
    kept.sort_by(|a, b| a.1.order_key().cmp(&b.1.order_key()).then(a.0.cmp(b.0)));
    kept
}

/// One shard of one snapshot: its key in the book, incremental and total bytes.
pub type ShardFig = (u32, u64, u64);
/// One repository's snapshots in the book: name → its shards, by key.
type SnapFigs = BTreeMap<String, Vec<ShardFig>>;

/// The per-shard figure over a repository's measured snapshots (oldest first; `tied[i]`: the
/// i-th ties with the run before it, `tied_runs`), and the evidence that it is short: a snapshot
/// referencing more files that were in the repository before it (total − incremental) than the
/// kept snapshots before it can hold for that shard. With an earlier kept snapshot of the shard,
/// one was deleted between them (`deleted`, the two names). A shard's first kept snapshot is
/// never evidence: its total is every file it holds, whatever snapshot uploaded them.
///
/// Snapshots that tie are taken, per shard, in the order that gives the smaller figure; no
/// evidence is read from them or against a figure an order of them could raise; and where
/// another order would give more, `unordered` names the first and last of them.
struct Chain {
    bytes: u64,
    deleted: Vec<(String, String)>,
    unordered: Vec<(String, String)>,
}

/// Tied snapshots of one shard taken in every order (at most `MAX_TIED`; past it a lower bound
/// that no order is under, and an unknown upper one): the least and the most L after them.
const MAX_TIED: usize = 6;

fn tied_orders(prev: u64, v: &[(u64, u64)]) -> (u64, Option<u64>) {
    let run = |order: &[usize]| order.iter().fold(prev, |l, &i| l.saturating_add(v[i].0).max(v[i].1));
    if v.len() > MAX_TIED {
        return (v.iter().fold(prev, |l, e| l.max(e.1)), None);
    }
    // Every order, by Heap's algorithm.
    let mut a: Vec<usize> = (0..v.len()).collect();
    let mut c = vec![0usize; v.len()];
    let first = run(&a);
    let (mut lo, mut hi) = (first, first);
    let mut i = 1;
    while i < a.len() {
        if c[i] < i {
            if i.is_multiple_of(2) { a.swap(0, i) } else { a.swap(c[i], i) }
            let l = run(&a);
            lo = lo.min(l);
            hi = hi.max(l);
            c[i] += 1;
            i = 1;
        } else {
            c[i] = 0;
            i += 1;
        }
    }
    (lo, Some(hi))
}

fn shard_chain(snaps: &[(&String, &[ShardFig])], tied: &[bool]) -> Chain {
    // Per shard: the figure (the least order), the most any order of tied snapshots gives
    // (`None`: not known), and the last snapshot holding it.
    let mut l: HashMap<u32, u64> = HashMap::new();
    let mut hi: HashMap<u32, Option<u64>> = HashMap::new();
    let mut holder: HashMap<u32, usize> = HashMap::new();
    let (mut deleted, mut unordered) = (vec![], vec![]);
    let mut i = 0;
    while i < snaps.len() {
        let mut j = i + 1;
        while j < snaps.len() && tied.get(j).copied().unwrap_or(false) {
            j += 1;
        }
        if j - i == 1 {
            let (name, figs) = snaps[i];
            let mut from = None::<usize>;
            for &(k, inc, tot) in figs.iter() {
                let prev = l.get(&k).copied().unwrap_or(0);
                let top = hi.get(&k).copied().unwrap_or(Some(0));
                if let (Some(&h), Some(top)) = (holder.get(&k), top) {
                    if tot.saturating_sub(inc) > top {
                        from = Some(from.map_or(h, |f: usize| f.max(h)));
                    }
                }
                l.insert(k, prev.saturating_add(inc).max(tot));
                hi.insert(k, top.map(|t| t.saturating_add(inc).max(tot)));
                holder.insert(k, i);
            }
            if let Some(h) = from {
                deleted.push((snaps[h].0.clone(), name.clone()));
            }
        } else {
            let mut per: HashMap<u32, Vec<(u64, u64)>> = HashMap::new();
            for (m, (_, figs)) in snaps.iter().enumerate().take(j).skip(i) {
                for &(k, inc, tot) in figs.iter() {
                    per.entry(k).or_default().push((inc, tot));
                    holder.insert(k, m);
                }
            }
            let mut differs = false;
            for (k, v) in per {
                let prev = l.get(&k).copied().unwrap_or(0);
                let top = hi.get(&k).copied().unwrap_or(Some(0));
                // This group's orders from the figure so far: do they agree?
                let (lo, most) = tied_orders(prev, &v);
                differs |= most != Some(lo);
                // The most any order gives from the most the shard could be before them.
                let most = top.and_then(|t| tied_orders(t, &v).1);
                l.insert(k, lo);
                hi.insert(k, most);
            }
            if differs {
                unordered.push((snaps[i].0.clone(), snaps[j - 1].0.clone()));
            }
        }
        i = j;
    }
    Chain { bytes: l.values().fold(0u64, |a, v| a.saturating_add(*v)), deleted, unordered }
}

fn names(v: &[&String]) -> String {
    let shown: Vec<&str> = v.iter().take(2).map(|s| s.as_str()).collect();
    if v.len() > 2 { format!("{} and {} more", shown.join(", "), v.len() - 2) } else { shown.join(", ") }
}

/// Why a figure is not whole, as a display link (Play) is told it: one fixed text per kind of
/// reason, never a snapshot, repository or user name (a wall is seen by anyone in the room, and
/// its link is held by whoever was given it). `None` when the figure is whole. The kinds, first
/// that applies: the book's bound, snapshots failing, snapshots not asked yet, a middle deletion,
/// a read-only repository, only running snapshots; anything else (a tie, a shard that did not
/// finish, a listing not read, totals only) is the general text. The reasons with names stay on
/// Snapshots › Backup disk, for a signed-in user.
pub fn play_reason(s: &Size, f: &ClusterFile) -> Option<&'static str> {
    if s.bytes.is_some() {
        return None;
    }
    Some(if f.book_full {
        "the per-shard sizes reached ElasticPro's limit for one cluster, so the last Measure stopped counting"
    } else if s.failed > 0 {
        "some snapshots could not be measured"
    } else if s.more > 0 {
        "not every snapshot is measured yet"
    } else if f.repos.values().any(|r| !r.deleted.is_empty()) {
        "a snapshot in the middle was deleted, and the files it left may still be held by later snapshots"
    } else if f.repos.values().any(|r| r.readonly) {
        "a repository is registered read-only here: another cluster writes to it"
    } else if s.counted == 0 && s.in_progress > 0 {
        "snapshots are running and none has finished"
    } else {
        "not every figure the size needs is known"
    })
}

/// Why a figure of a repository registered read-only is "at least", in the one wording the
/// handbook uses too: the snapshots another cluster is taking or deleting are not listed here.
pub const READONLY_WHY: &str = "it is registered read-only here, so another cluster writes to it: a snapshot that cluster is taking or deleting is not listed on this cluster, and the files it has written so far are in no figure";

/// The reason a deletion between two Measures gives (`Deleted`).
fn deleted_why(before: &str, after: &str) -> String {
    format!("a snapshot between {before} and {after} was deleted; its files may still be held by later snapshots, and the statistics do not show them")
}

/// One repository's figure: the space used by its kept snapshots, worked out from
/// Elasticsearch's snapshot statistics for them (the module's head), whether a snapshot was
/// taken by hand or by SLM. "At least" — and why — only on direct evidence that the figure is
/// short: a snapshot not measured (or not read), a snapshot without per-shard sizes, a shard that
/// did not finish, a snapshot in the middle deleted between two Measures or shown deleted by the
/// per-shard statistics, snapshots whose order is not known, a listing not read, or another
/// cluster writing to the repository (registered read-only here).
pub fn repo_figure(name: &str, r: &Repo, book: &ShardBook) -> RepoFigure {
    let kept = kept_oldest_first(r);
    let mut f = RepoFigure { of: kept.len() as u64, in_progress: r.in_progress, ..Default::default() };
    let measured: Vec<(&String, &Snap)> = kept.iter().copied().filter(|(_, s)| s.measured()).collect();
    f.counted = measured.len() as u64;
    f.failed = kept.iter().filter(|(_, s)| !s.measured() && s.error.is_some()).count() as u64;
    f.more = f.of - f.counted - f.failed;
    let mut why = vec![];
    if let Some(e) = &r.error {
        why.push(format!("its listing could not be read on the last Measure ({e}): the snapshots counted are those listed before"));
        f.again = true;
    }
    if r.readonly {
        why.push(READONLY_WHY.to_string());
    }
    if f.counted < f.of {
        let mut t = format!("{} of {} measured", f.counted, plural(f.of, "snapshot", "snapshots"));
        if f.failed > 0 {
            t.push_str(&format!(" ({} could not be read)", f.failed));
        }
        why.push(t);
        f.again = true;
    }
    // Found deleted between two Measures (`apply_listing`): said whatever the statistics show.
    let mut said: Vec<(String, String)> = vec![];
    for d in r.deleted.iter().take(2) {
        why.push(deleted_why(&d.before, &d.after));
        said.push((d.before.clone(), d.after.clone()));
    }
    if r.deleted.len() > 2 {
        why.push(format!("and {} more snapshots deleted like it", r.deleted.len() - 2));
    }
    let complete = f.counted == f.of && r.error.is_none();
    let tied = tied_runs(&measured.iter().map(|(_, s)| s.span()).collect::<Vec<_>>());
    let no_shards: Vec<&String> = measured.iter().filter(|(_, s)| s.no_shards).map(|(n, _)| *n).collect();
    let per: Vec<Option<&[ShardFig]>> = measured.iter()
        .map(|(n, s)| if s.per_shard { book.get(name, n) } else { None }).collect();
    let not_yet = measured.iter().zip(&per).filter(|((_, s), p)| !s.no_shards && p.is_none()).count() as u64;
    let unordered = |c: &Chain, why: &mut Vec<String>| {
        if let Some((a, b)) = c.unordered.first() {
            let more = if c.unordered.len() > 1 { format!(" (and {} more like them)", c.unordered.len() - 1) } else { String::new() };
            why.push(format!("{a} and {b} started at the same moment{more}, so which came first is not known: the smaller figure their orders give is shown"));
        }
    };
    let figure = if measured.is_empty() {
        None
    } else if no_shards.is_empty() && not_yet == 0 {
        f.per_shard = true;
        let snaps: Vec<(&String, &[ShardFig])> = measured.iter().zip(&per).map(|((n, _), p)| (*n, p.unwrap_or(&[]))).collect();
        let c = shard_chain(&snaps, &tied);
        // Evidence is read only over every kept snapshot: with one missing, a file it holds
        // would be taken for one a deleted snapshot left.
        if complete {
            let fresh: Vec<&(String, String)> = c.deleted.iter().filter(|p| !said.contains(*p)).collect();
            for (before, after) in fresh.iter().take(2) {
                why.push(format!("{after} uses files that no kept snapshot before it has: a snapshot between {before} and {after} was deleted, and what it left is not in the statistics"));
            }
            if fresh.len() > 2 {
                why.push(format!("and {} more snapshots like it", fresh.len() - 2));
            }
        }
        unordered(&c, &mut why);
        Some(c.bytes)
    } else {
        if !no_shards.is_empty() {
            why.push(format!("{} answered with no per-shard sizes ({}), so the figure is from the snapshot totals",
                             plural(no_shards.len() as u64, "snapshot", "snapshots"), names(&no_shards)));
        }
        if not_yet > 0 {
            why.push(format!("{} not yet measured per shard, so the figure is from the snapshot totals", plural(not_yet, "snapshot is", "snapshots are")));
            f.again = true;
        }
        // The totals as one shard, chained the same way.
        let one: Vec<[ShardFig; 1]> = measured.iter().map(|(_, s)| [(0, s.incremental.unwrap_or(0), s.total.unwrap_or(0))]).collect();
        let snaps: Vec<(&String, &[ShardFig])> = measured.iter().zip(&one).map(|((n, _), o)| (*n, o.as_slice())).collect();
        let c = shard_chain(&snaps, &tied);
        unordered(&c, &mut why);
        Some(c.bytes)
    };
    let unfinished: Vec<&String> = measured.iter().filter(|(_, s)| s.unfinished > 0).map(|(n, _)| *n).collect();
    if !unfinished.is_empty() {
        why.push(format!("{} with a shard that did not finish ({}): what it wrote is not in the statistics",
                         plural(unfinished.len() as u64, "snapshot", "snapshots"), names(&unfinished)));
    }
    match figure {
        // Listed, holding no snapshot and taking none: 0, measured.
        None if f.of == 0 && r.error.is_none() && r.in_progress == 0 => f.bytes = Some(0),
        // Only running ones: nothing finished to measure, which is not 0.
        None if f.of == 0 && r.error.is_none() => {
            why.push(format!("{} running and none finished: nothing to measure until one finishes", plural(r.in_progress, "snapshot", "snapshots")));
            f.again = true;
        }
        None => {}
        Some(b) if why.is_empty() => f.bytes = Some(b),
        Some(b) => f.at_least = Some(b),
    }
    f.why = why;
    f
}

/// Where a repository keeps its data, as one key: its kind and location, and the endpoint and
/// client it is reached through (`repo_via`). An `fs` location and a `url` repository's `file:`
/// URL are one kind of place; a trailing `/` does not make another. The pages' rule is the same
/// (`ui/js/core/volume.js` placeKey; tools/unit/fixtures/same-place.json holds both to it).
pub fn place_key(kind: &str, where_: Option<&str>, via: Option<&str>) -> Option<String> {
    let w = where_?.trim();
    let kind = kind.trim().to_ascii_lowercase();
    let (class, w) = match kind.as_str() {
        "url" => match w.get(..5).filter(|p| p.eq_ignore_ascii_case("file:")) {
            Some(_) => ("fs", w[5..].trim_start_matches("//")),
            None => ("url", w),
        },
        _ => (kind.as_str(), w),
    };
    // "file:///mnt/a" and "file:/mnt/a" are "/mnt/a".
    let trimmed = w.trim_end_matches('/');
    let w = if trimmed.is_empty() && w.starts_with('/') { "/" } else { trimmed };
    if w.is_empty() {
        return None;
    }
    Some(match via {
        Some(v) => format!("{class}|{w}#{v}"),
        None => format!("{class}|{w}"),
    })
}

/// Repositories registered at the same place (`place_key`): the second (and later) → the first,
/// the first being one this cluster writes to before a read-only one, then by name. They hold the
/// same files, so they count once, and only the first is listed and asked. The same rule as the
/// pages' `ui/js/core/volume.js` sameLocation.
pub fn same_place<'a>(repos: impl IntoIterator<Item = (&'a String, &'a str, Option<&'a str>, Option<&'a str>, bool)>) -> BTreeMap<String, String> {
    let mut all: Vec<(bool, &String, String)> = repos.into_iter()
        .filter_map(|(n, kind, w, via, ro)| place_key(kind, w, via).map(|k| (ro, n, k))).collect();
    all.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
    let (mut first, mut out) = (HashMap::<String, String>::new(), BTreeMap::new());
    for (_, name, key) in all {
        match first.get(&key) {
            Some(f) => { out.insert(name.clone(), f.clone()); }
            None => { first.insert(key, name.clone()); }
        }
    }
    out
}

/// `same_place` over a file's repositories.
pub fn same_place_of(repos: &BTreeMap<String, Repo>) -> BTreeMap<String, String> {
    same_place(repos.iter().map(|(n, r)| (n, r.kind.as_str(), r.where_.as_deref(), r.via.as_deref(), r.readonly)))
}

/// The cluster's figure: every repository's (`repo_figure`), summed with one registered twice at
/// one place counted once (its figure is the first's, `same_as`). Whole only when every
/// repository's is; else "at least" the sum of what is known, with each repository's reasons;
/// nothing measured anywhere is `None`.
pub fn size_of(file: &ClusterFile, book: &ShardBook, at: i64, by: Option<String>) -> Size {
    let twice = same_place_of(&file.repos);
    let mut s = Size { def: SIZE_DEF, at, by, unlisted: file.unlisted(), ..Default::default() };
    let counted_repos = file.repos.keys().filter(|n| !twice.contains_key(*n)).count();
    let (mut sum, mut whole, mut any) = (0u64, true, false);
    let mut figs: BTreeMap<String, RepoFigure> = BTreeMap::new();
    for (name, r) in file.repos.iter().filter(|(n, _)| !twice.contains_key(*n)) {
        let fig = repo_figure(name, r, book);
        s.of += fig.of;
        s.counted += fig.counted;
        s.failed += fig.failed;
        s.more += fig.more;
        s.in_progress += fig.in_progress;
        s.again |= fig.again;
        let prefix = if counted_repos > 1 { format!("{name}: ") } else { String::new() };
        match (fig.bytes, fig.at_least) {
            (Some(b), _) => { sum = sum.saturating_add(b); any = true; }
            (None, Some(b)) => { sum = sum.saturating_add(b); any = true; whole = false; }
            (None, None) => {
                whole = false;
                if fig.why.is_empty() {
                    s.why.push(format!("{prefix}not measured yet"));
                }
            }
        }
        s.why.extend(fig.why.iter().map(|w| format!("{prefix}{w}")));
        figs.insert(name.clone(), fig);
    }
    // A repository at the same place as another: that one's figure, said to be the same.
    for (name, first) in &twice {
        let mut fig = figs.get(first).cloned().unwrap_or_default();
        fig.same_as = Some(first.clone());
        figs.insert(name.clone(), fig);
    }
    if file.book_full {
        whole = false;
        s.again = false;
        s.why.push(format!("the per-shard sizes reached ElasticPro's limit for one cluster ({MAX_BOOK_FIGS} shard figures): the last Measure stopped counting there, and the snapshots left are not in the figure"));
    }
    if whole {
        s.bytes = Some(sum);
        s.why.clear();
    } else if any {
        s.at_least = Some(sum);
    }
    s.repos = figs;
    s
}

/* -------------------------------------- the per-shard book -------------------------------------- */

/// Every measured snapshot's per-shard sizes, one cluster: what `repo_figure` reads. Kept apart
/// from the cluster's file and read only by a run (it is the large part: 168 snapshots of 1,500
/// shards are 252,000 figures), so a page's read never parses it.
#[derive(Clone, Debug, Default)]
pub struct ShardBook {
    keys: Vec<String>,
    ix: HashMap<String, u32>,
    /// repo → snapshot → (key, incremental, total), by key.
    repos: BTreeMap<String, SnapFigs>,
}

/// The book on disk: the shard keys once, then each repository's snapshots oldest first, each
/// with the figures that differ from the snapshot before it (`d`: key, incremental, total, …)
/// and the keys whose figures are the same as there (`s`, runs of consecutive keys as pairs:
/// the gap from the end of the run before, and the run's length). Keys are numbered in the order
/// they first appear, so the shards a snapshot did not change — most of them — are a few runs.
#[derive(Serialize, Deserialize, Default)]
struct BookFile {
    version: u32,
    keys: Vec<String>,
    repos: BTreeMap<String, Vec<BookSnap>>,
}

#[derive(Serialize, Deserialize, Default)]
struct BookSnap {
    n: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    d: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    s: Vec<u32>,
}

impl ShardBook {
    fn key(&mut self, k: &str) -> u32 {
        if let Some(&i) = self.ix.get(k) {
            return i;
        }
        let i = self.keys.len() as u32;
        self.keys.push(k.to_string());
        self.ix.insert(k.to_string(), i);
        i
    }

    /// Keep one snapshot's figures.
    pub fn put(&mut self, repo: &str, snap: &str, figs: &[(String, u64, u64)]) {
        let mut v: Vec<ShardFig> = figs.iter().map(|(k, i, t)| (self.key(k), *i, *t)).collect();
        v.sort_unstable_by_key(|e| e.0);
        v.dedup_by_key(|e| e.0);
        self.repos.entry(repo.to_string()).or_default().insert(snap.to_string(), v);
    }

    pub fn get(&self, repo: &str, snap: &str) -> Option<&[ShardFig]> {
        self.repos.get(repo).and_then(|r| r.get(snap)).map(Vec::as_slice)
    }

    pub fn remove(&mut self, repo: &str, snap: &str) {
        if let Some(r) = self.repos.get_mut(repo) {
            r.remove(snap);
        }
    }

    /// Shard figures it holds, every snapshot together (`MAX_BOOK_FIGS`).
    pub fn figures(&self) -> usize {
        self.repos.values().flat_map(BTreeMap::values).map(Vec::len).sum()
    }

    /// Whether one more snapshot of `n` shard figures (in place of the one kept for it, if any)
    /// stays within `MAX_BOOK_FIGS`.
    pub fn fits(&self, repo: &str, snap: &str, n: usize) -> bool {
        let had = self.get(repo, snap).map_or(0, <[ShardFig]>::len);
        self.figures() - had + n <= MAX_BOOK_FIGS
    }

    /// Snapshots it holds figures for.
    pub fn len(&self) -> usize {
        self.repos.values().map(BTreeMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Only what the file still lists, measured per shard: a pruned snapshot's figures go.
    pub fn retain_listed(&mut self, file: &ClusterFile) {
        self.repos.retain(|rn, snaps| {
            let Some(r) = file.repos.get(rn) else { return false };
            snaps.retain(|sn, _| r.snapshots.get(sn).is_some_and(|s| s.per_shard && s.measured()));
            !snaps.is_empty()
        });
    }

    /// The book as written, in the order of `file` (oldest first per repository), the keys
    /// numbered afresh: one no snapshot uses any more is gone.
    pub fn to_bytes(&self, file: &ClusterFile) -> Result<Vec<u8>, String> {
        let mut out = BookFile { version: BOOK_VERSION, ..Default::default() };
        let mut renum: HashMap<u32, u32> = HashMap::new();
        for (rn, snaps) in &self.repos {
            let order: Vec<&String> = match file.repos.get(rn) {
                Some(r) => {
                    let mut o: Vec<&String> = kept_oldest_first(r).into_iter().map(|(n, _)| n).filter(|n| snaps.contains_key(*n)).collect();
                    // Anything the file does not name, after, by name.
                    o.extend(snaps.keys().filter(|n| !r.snapshots.contains_key(*n)));
                    o
                }
                None => snaps.keys().collect(),
            };
            let mut prev: HashMap<u32, (u64, u64)> = HashMap::new();
            let mut list = vec![];
            for n in order {
                let mut cur: Vec<ShardFig> = snaps[n].iter().map(|&(k, i, t)| {
                    let next = renum.len() as u32;
                    let nk = *renum.entry(k).or_insert_with(|| {
                        out.keys.push(self.keys[k as usize].clone());
                        next
                    });
                    (nk, i, t)
                }).collect();
                cur.sort_unstable_by_key(|e| e.0);
                let mut b = BookSnap { n: n.clone(), ..Default::default() };
                // The open run of unchanged keys (start, length), and where the one before ended.
                let (mut run, mut end) = (None::<(u32, u32)>, 0u32);
                for &(k, i, t) in &cur {
                    if prev.get(&k) == Some(&(i, t)) {
                        run = match run {
                            Some((st, len)) if st + len == k => Some((st, len + 1)),
                            Some((st, len)) => {
                                b.s.extend([st - end, len]);
                                end = st + len;
                                Some((k, 1))
                            }
                            None => Some((k, 1)),
                        };
                    } else {
                        b.d.extend([k as u64, i, t]);
                    }
                }
                if let Some((st, len)) = run {
                    b.s.extend([st - end, len]);
                }
                prev = cur.iter().map(|&(k, i, t)| (k, (i, t))).collect();
                list.push(b);
            }
            out.repos.insert(rn.clone(), list);
        }
        serde_json::to_vec(&out).map_err(|e| e.to_string())
    }

    pub fn from_bytes(b: &[u8]) -> Result<ShardBook, String> {
        let f: BookFile = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        if f.version != BOOK_VERSION {
            return Err(format!("written as version {}, read as {BOOK_VERSION}", f.version));
        }
        let n_keys = f.keys.len() as u64;
        // Never more in memory than a run may keep (`MAX_BOOK_FIGS`): a larger file is asked anew.
        let mut total = 0usize;
        let mut book = ShardBook { ix: f.keys.iter().enumerate().map(|(i, k)| (k.clone(), i as u32)).collect(), keys: f.keys, ..Default::default() };
        for (rn, list) in f.repos {
            let mut prev: HashMap<u32, (u64, u64)> = HashMap::new();
            let snaps = book.repos.entry(rn).or_default();
            for b in list {
                if !b.d.len().is_multiple_of(3) {
                    return Err(format!("snapshot {}: its figures are not in threes", b.n));
                }
                let mut cur: Vec<ShardFig> = Vec::with_capacity(b.d.len() / 3 + b.s.len());
                for t in b.d.as_chunks::<3>().0 {
                    if t[0] >= n_keys {
                        return Err(format!("snapshot {}: shard {} is not in the key list", b.n, t[0]));
                    }
                    cur.push((t[0] as u32, t[1], t[2]));
                }
                if !b.s.len().is_multiple_of(2) {
                    return Err(format!("snapshot {}: its unchanged runs are not in pairs", b.n));
                }
                let mut end = 0u32;
                for r in b.s.as_chunks::<2>().0 {
                    let out = || format!("snapshot {}: a shard number out of range", b.n);
                    let st = end.checked_add(r[0]).ok_or_else(out)?;
                    end = st.checked_add(r[1]).ok_or_else(out)?;
                    for k in st..end {
                        let &(i, t) = prev.get(&k).ok_or_else(|| format!("snapshot {}: shard {k} is said to be unchanged, but the snapshot before has none", b.n))?;
                        cur.push((k, i, t));
                    }
                }
                cur.sort_unstable_by_key(|e| e.0);
                total += cur.len();
                if total > MAX_BOOK_FIGS {
                    return Err(format!("more than {MAX_BOOK_FIGS} shard figures"));
                }
                prev = cur.iter().map(|&(k, i, t)| (k, (i, t))).collect();
                snaps.insert(b.n, cur);
            }
        }
        Ok(book)
    }
}

/* ------------------------------------------ the store ------------------------------------------ */

#[derive(Clone)]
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

    fn book_path(&self, cluster: &str) -> PathBuf {
        self.root.join(SHARDS_DIR).join(format!("{}.json", crate::fleet::store::escape(cluster)))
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

    /// The cluster's per-shard book; empty when there is none. One that cannot be read is an
    /// error: the run then asks the snapshots again for their per-shard sizes and writes it anew
    /// (nothing is lost that a Measure cannot ask again).
    pub fn read_book(&self, cluster: &str) -> Result<ShardBook, String> {
        let p = self.book_path(cluster);
        if let Ok(m) = std::fs::metadata(&p) {
            if m.len() > MAX_BOOK_FILE_BYTES {
                return Err(format!("{} bytes, more than the {MAX_BOOK_FILE_BYTES} read", m.len()));
            }
        }
        match std::fs::read(p) {
            Ok(b) => ShardBook::from_bytes(&b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ShardBook::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn write_book(&self, cluster: &str, book: &ShardBook, f: &ClusterFile) -> Result<(), String> {
        crate::volume::store::write_atomic(&self.book_path(cluster), &book.to_bytes(f)?)
    }

    pub fn remove_book(&self, cluster: &str) {
        let _ = std::fs::remove_file(self.book_path(cluster));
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

/// The core's handle: the store and the runs going.
pub struct RepoSize {
    pub store: Option<Store>,
    pub(crate) runs: parking_lot::Mutex<HashMap<String, RunState>>,
    /// One cluster measured at a time, whoever started it.
    pub(crate) permits: std::sync::Arc<tokio::sync::Semaphore>,
    /// Calls per run and the pause between them (tests make them small).
    pub(crate) cap: std::sync::atomic::AtomicUsize,
    pub(crate) pace_ms: std::sync::atomic::AtomicU64,
    /// A run's time limit (tests make it small).
    pub(crate) run_limit_ms: std::sync::atomic::AtomicU64,
    /// Tests: the server local time the gates read, in place of the clock.
    pub(crate) clock: parking_lot::Mutex<Option<chrono::NaiveDateTime>>,
}

impl RepoSize {
    pub fn open(data_dir: Option<&Path>) -> RepoSize {
        RepoSize {
            store: data_dir.map(|d| Store::new(d.join(DIR))),
            runs: Default::default(),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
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

    #[test]
    fn a_display_link_is_told_the_kind_of_reason_with_no_name() {
        let short = Size { at_least: Some(10), counted: 3, of: 3, ..Default::default() };
        let mut f = ClusterFile::default();
        assert_eq!(play_reason(&Size { bytes: Some(10), ..short.clone() }, &f), None);
        assert_eq!(play_reason(&short, &f), Some("not every figure the size needs is known"));
        let mut r = Repo { readonly: true, ..Default::default() };
        f.repos.insert("secret-repo".into(), r.clone());
        assert!(play_reason(&short, &f).unwrap().contains("read-only"));
        r.deleted.push(Deleted { name: "nightly-0002".into(), ..Default::default() });
        f.repos.insert("secret-repo".into(), r);
        let why = play_reason(&short, &f).unwrap();
        assert!(why.contains("in the middle was deleted") && !why.contains("nightly") && !why.contains("secret"), "{why}");
        assert_eq!(play_reason(&Size { more: 1, ..short.clone() }, &f), Some("not every snapshot is measured yet"));
        assert!(play_reason(&Size { failed: 1, more: 1, ..short.clone() }, &f).unwrap().contains("could not be measured"));
        f.book_full = true;
        assert!(play_reason(&short, &f).unwrap().contains("limit"));
    }
    use serde_json::json;

    fn listed(id: &str, state: &str, start_s: i64) -> Listed {
        Listed { id: id.into(), state: state.into(), start: Some(start_s * 1000) }
    }
    fn measured(inc: u64, total: u64) -> Snap {
        Snap { state: "SUCCESS".into(), incremental: Some(inc), total: Some(total), measured_at: Some(1), ..Default::default() }
    }

    #[test]
    fn where_is_the_location_or_the_bucket_and_base_path_and_read_only_is_read() {
        assert_eq!(repo_where(&json!({ "location": "/mnt/backup/es" })).as_deref(), Some("/mnt/backup/es"));
        assert_eq!(repo_where(&json!({ "bucket": "logs-archive", "base_path": "es-snapshots" })).as_deref(), Some("logs-archive/es-snapshots"));
        assert_eq!(repo_where(&json!({ "bucket": "b" })).as_deref(), Some("b"));
        assert_eq!(repo_where(&json!({ "container": "c", "base_path": "p" })).as_deref(), Some("c/p"));
        assert_eq!(repo_where(&json!({ "url": "http://x/y" })).as_deref(), Some("http://x/y"));
        assert_eq!(repo_where(&json!({})), None);
        let r = parse_repos(&json!({ "nightly": { "type": "fs", "settings": { "location": "/mnt/a" } },
                                     "s3": { "type": "s3", "settings": { "bucket": "b", "base_path": "p", "readonly": "true" } },
                                     "ro": { "type": "fs", "settings": { "location": "/x", "readonly": true } } })).unwrap();
        let reg = |name: &str, kind: &str, w: &str, readonly: bool| Registered { name: name.into(), kind: kind.into(), where_: Some(w.into()), via: None, readonly };
        assert_eq!(r, vec![reg("nightly", "fs", "/mnt/a", false), reg("ro", "fs", "/x", true), reg("s3", "s3", "b/p", true)]);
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
        let pruned = apply_listing(&mut r, &[listed("kept", "SUCCESS", 2), listed("new", "PARTIAL", 3), listed("run", "IN_PROGRESS", 4)], &ShardBook::default(), "r");
        assert_eq!(pruned, 1, "old is no longer listed");
        assert_eq!(r.snapshots.keys().cloned().collect::<Vec<_>>(), vec!["kept".to_string(), "new".to_string()], "the running one is not kept");
        assert_eq!(r.snapshots["kept"].incremental, Some(7), "a measured snapshot keeps its size");
        assert!(!r.snapshots["new"].measured());
        assert_eq!((r.in_progress, r.error.clone()), (1, None));
    }

    #[test]
    fn the_plan_never_asks_a_complete_snapshot_and_stops_at_the_cap() {
        let mut f = ClusterFile::default();
        let mut r = Repo::default();
        r.snapshots.insert("m".into(), Snap { per_shard: true, ..measured(1, 1) });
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
        assert_eq!(note(&c, 0), "1 of 4 snapshots measured · 2 left for the next Measure · 1 could not be measured");
    }

    #[test]
    fn the_per_shard_sizes_are_finished_shards_only_and_none_past_the_limit() {
        let st = |i: u64, t: u64| json!({ "incremental": { "size_in_bytes": i }, "total": { "size_in_bytes": t } });
        let v = json!({ "snapshots": [{ "stats": st(1, 2), "indices": {
            "logs": { "shards": { "1": { "stage": "DONE", "stats": st(3, 30) }, "0": { "stage": "DONE", "stats": st(1, 10) } } },
            "bad": { "shards": { "0": { "stage": "FAILURE", "stats": st(9, 90) }, "2": { "stage": "DONE", "stats": st(2, 20) }, "3": { "stage": "DONE" } } } } }] });
        let mut s = parse_shards(&v).unwrap();
        s.figs.sort();
        assert_eq!(s.figs, vec![("bad#2".into(), 2, 20), ("logs#0".into(), 1, 10), ("logs#1".into(), 3, 30)]);
        assert_eq!(s.unfinished, 2, "the failed shard and the one without sizes: left out, counted");
        assert_eq!(parse_shards(&json!({ "snapshots": [{ "stats": st(1, 2) }] })), None, "no per-index sizes");
        assert_eq!(parse_shards(&json!({ "snapshots": [] })), None);
        let many: serde_json::Map<String, Value> = (0..=MAX_SHARDS).map(|n| (n.to_string(), json!({ "stage": "DONE", "stats": st(1, 1) }))).collect();
        assert_eq!(parse_shards(&json!({ "snapshots": [{ "indices": { "big": { "shards": many } } }] })), None, "past the limit: not kept");
        // A shard number past u32, and an index that says no shards: unfinished, never nothing.
        let odd = parse_shards(&json!({ "snapshots": [{ "indices": { "odd": { "shards": { "18446744073709551615": { "stage": "DONE", "stats": st(1, 1) } } },
                                                                    "bare": { "shards_stats": {} } } }] })).unwrap();
        assert_eq!((odd.figs.len(), odd.unfinished), (0, 2));
        assert_eq!(parse_start_ms(&json!({ "snapshots": [{ "stats": { "start_time_in_millis": 1_700_000_000_123i64 } }] })), Some(1_700_000_000_123));
        assert_eq!(parse_start_ms(&json!({ "snapshots": [{ "stats": {} }] })), None);
    }

    #[test]
    fn a_measured_snapshot_without_its_per_shard_sizes_is_asked_again_once_after_the_new_ones() {
        let mut f = ClusterFile::default();
        let mut r = Repo::default();
        r.snapshots.insert("old".into(), Snap { start: Some(5000), ..measured(1, 1) });
        r.snapshots.insert("done".into(), Snap { start: Some(6000), per_shard: true, ..measured(1, 1) });
        r.snapshots.insert("none".into(), Snap { start: Some(7000), no_shards: true, ..measured(1, 1) });
        r.snapshots.insert("new".into(), Snap { start: Some(1000), state: "SUCCESS".into(), ..Default::default() });
        r.snapshots.insert("err".into(), Snap { start: Some(2000), error: Some("x".into()), ..Default::default() });
        f.repos.insert("r".into(), r);
        assert_eq!(plan(&f, 10), vec![("r".into(), "new".into()), ("r".into(), "err".into()), ("r".into(), "old".into())]);
        assert_eq!(f.counts().counted, 3, "its sizes stay counted meanwhile");
        let v = serde_json::to_value(Snap { per_shard: true, unfinished: 2, ..measured(1, 2) }).unwrap();
        assert_eq!((v["perShard"].clone(), v["unfinished"].clone(), v.get("noShards")), (json!(true), json!(2), None));
    }

    #[test]
    fn a_run_is_queued_then_running_then_free_and_never_seen_as_neither_in_between() {
        let queue = |rs: &RepoSize| rs.runs.lock().entry("c".into()).or_default().queued = true;
        let rs = RepoSize::open(None);
        assert_eq!(rs.status("c"), (false, false));
        queue(&rs);
        assert_eq!(rs.status("c"), (false, true));
        rs.begin("c");
        assert_eq!(rs.status("c"), (true, false));
        rs.end("c");
        assert_eq!(rs.status("c"), (false, false));
        // Read while another thread begins and ends runs: always one of the three states, read
        // together — never "free" while the run is only passing from queued to running.
        let rs = std::sync::Arc::new(RepoSize::open(None));
        queue(&rs);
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
    fn the_file_round_trips_and_reads_empty_when_missing() {
        let dir = std::env::temp_dir().join(format!("ep-repo-size-{}", std::process::id()));
        let s = Store::new(dir.clone());
        assert_eq!(s.read("a/b"), Ok(ClusterFile::default()));
        assert!(s.read_book("a/b").unwrap().is_empty());
        let mut f = ClusterFile { measured_at: Some(5), ..Default::default() };
        f.repos.insert("r".into(), Repo { kind: "fs".into(), where_: Some("/x".into()), snapshots: [("s".to_string(), measured(1, 2))].into(), ..Default::default() });
        f.size = Some(size_of(&f, &ShardBook::default(), 9, Some("ann".into())));
        s.write("a/b", &f).unwrap();
        let back = s.read("a/b").unwrap();
        assert_eq!((back.repos.clone(), back.size.clone()), (f.repos.clone(), f.size.clone()));
        assert_eq!(back.version, FORMAT_VERSION);
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains('/')));
        // Not this format: an error, never an empty file.
        std::fs::write(s.path("bad"), b"{ not json").unwrap();
        assert!(s.read("bad").is_err());
        std::fs::create_dir_all(s.book_path("bad").parent().unwrap()).unwrap();
        std::fs::write(s.book_path("bad"), b"{ not json").unwrap();
        assert!(s.read_book("bad").is_err());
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
        apply_listing(&mut r, &[listed("daily", "SUCCESS", 9), listed("same", "SUCCESS", 3)], &ShardBook::default(), "r");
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

    /* ------------------------------------------ the figure ------------------------------------------ */

    /// A repository of snapshots `(name, start in seconds, per-shard figures)`, every one measured
    /// per shard, its start as the listing gives it (to the second); the snapshot sizes are the
    /// sums of its shards'.
    type TestSnap<'a> = (&'a str, i64, &'a [(&'a str, u64, u64)]);
    fn repo_of(snaps: &[TestSnap], book: &mut ShardBook, repo: &str) -> Repo {
        let mut r = Repo { kind: "fs".into(), where_: Some(format!("/mnt/{repo}")), ..Default::default() };
        for (name, start, figs) in snaps {
            let figs: Vec<(String, u64, u64)> = figs.iter().map(|(k, i, t)| (k.to_string(), *i, *t)).collect();
            let (inc, tot) = figs.iter().fold((0, 0), |(a, b), (_, i, t)| (a + i, b + t));
            book.put(repo, name, &figs);
            r.snapshots.insert(name.to_string(), Snap { start: Some(*start * 1000), per_shard: true, ..measured(inc, tot) });
        }
        r
    }

    #[test]
    fn the_figure_is_every_kept_snapshot_per_shard_whoever_took_it() {
        let mut book = ShardBook::default();
        // a#0 grows; b#0 is new in s2; s3 was taken by hand — nothing about that matters.
        let r = repo_of(&[("s1", 1, &[("a#0", 100, 100)]), ("s2", 2, &[("a#0", 10, 110), ("b#0", 50, 50)]),
                          ("hand", 3, &[("a#0", 0, 110), ("b#0", 5, 55)])], &mut book, "r");
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.at_least, f.why.clone(), f.per_shard), (Some(165), None, vec![], true), "{f:?}");
        assert_eq!((f.of, f.counted, f.failed, f.more, f.again), (3, 3, 0, 0, false));
        // With the oldest deleted (retention): the next is the first, its total all of it.
        let mut book = ShardBook::default();
        let r = repo_of(&[("s2", 2, &[("a#0", 10, 110), ("b#0", 50, 50)]), ("hand", 3, &[("a#0", 0, 110), ("b#0", 5, 55)])], &mut book, "r");
        assert_eq!(repo_figure("r", &r, &book).bytes, Some(165));
        // Listed with no snapshot: 0, measured. Nothing measured: neither.
        assert_eq!(repo_figure("e", &Repo::default(), &book).bytes, Some(0));
        let mut r = Repo::default();
        r.snapshots.insert("x".into(), Snap { start: Some(1), state: "SUCCESS".into(), ..Default::default() });
        let f = repo_figure("x", &r, &book);
        assert_eq!((f.bytes, f.at_least, f.again), (None, None, true));
        assert_eq!(f.why, vec!["0 of 1 snapshot measured".to_string()]);
    }

    #[test]
    fn at_least_only_on_direct_evidence_each_with_its_reason() {
        // A shard reusing more than the kept snapshots before it hold: s2 deleted between s1 and s3.
        let mut book = ShardBook::default();
        let r = repo_of(&[("s1", 1, &[("a#0", 100, 100)]), ("s3", 3, &[("a#0", 5, 160)])], &mut book, "r");
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.at_least), (None, Some(160)));
        assert!(f.why[0].contains("a snapshot between s1 and s3 was deleted"), "{f:?}");
        assert!(!f.again, "measuring again cannot change it");
        // A shard's first kept snapshot uses old files: its total is all of them, so it is exact.
        let mut book = ShardBook::default();
        let r = repo_of(&[("s1", 1, &[("a#0", 100, 100)]), ("s2", 2, &[("a#0", 0, 100), ("b#0", 10, 80)])], &mut book, "r");
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.why.clone()), (Some(180), vec![]), "{f:?}");
        // A shard that did not finish.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("s1", 1, &[("a#0", 100, 100)])], &mut book, "r");
        r.snapshots.get_mut("s1").unwrap().unfinished = 1;
        let f = repo_figure("r", &r, &book);
        assert_eq!(f.at_least, Some(100));
        assert_eq!(f.why, vec!["1 snapshot with a shard that did not finish (s1): what it wrote is not in the statistics".to_string()]);
        // No per-shard sizes: from the totals, chained the same way.
        let mut r = Repo::default();
        r.snapshots.insert("s1".into(), Snap { start: Some(1), no_shards: true, ..measured(100, 100) });
        r.snapshots.insert("s2".into(), Snap { start: Some(2), ..measured(10, 105) });
        let f = repo_figure("r", &r, &ShardBook::default());
        assert_eq!((f.at_least, f.per_shard, f.again), (Some(110), false, true));
        assert!(f.why[0].starts_with("1 snapshot answered with no per-shard sizes (s1)") && f.why[1].starts_with("1 snapshot is not yet measured per shard"), "{f:?}");
        // Not every snapshot measured: at least, and no evidence read over the gap.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("s1", 1, &[("a#0", 100, 100)]), ("s3", 3, &[("a#0", 5, 160)])], &mut book, "r");
        r.snapshots.insert("s2".into(), Snap { start: Some(2), state: "SUCCESS".into(), error: Some("HTTP 500".into()), ..Default::default() });
        let f = repo_figure("r", &r, &book);
        assert_eq!(f.why, vec!["2 of 3 snapshots measured (1 could not be read)".to_string()], "the gap may hold the files: no deletion claimed");
        // Registered read-only: another cluster writes to it.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("s1", 1, &[("a#0", 100, 100)])], &mut book, "r");
        r.readonly = true;
        let f = repo_figure("r", &r, &book);
        assert_eq!(f.at_least, Some(100));
        assert_eq!(f.why, vec![READONLY_WHY.to_string()]);
        // Only a running snapshot: nothing finished, which is not "0 B".
        let r = Repo { in_progress: 1, ..Default::default() };
        let f = repo_figure("r", &r, &ShardBook::default());
        assert_eq!((f.bytes, f.at_least, f.again), (None, None, true), "{f:?}");
        assert!(f.why[0].starts_with("1 snapshot running and none finished"), "{f:?}");
        let s = size_of(&ClusterFile { repos: [("r".to_string(), r)].into(), ..Default::default() }, &ShardBook::default(), 1, None);
        assert_eq!((s.bytes, s.at_least), (None, None), "{s:?}");
    }

    /// The handbook's example (review of e07b32d, HIGH): one shard; A uploads a (100 B); a merge,
    /// B uploads b (100 B); C adds c (10 B) and keeps b. B deleted: the kept snapshots use 210 B,
    /// and the statistics show 110 B with no sign. Seen deleted between two Measures, it reads
    /// "at least" until every snapshot after it is gone.
    #[test]
    fn a_snapshot_deleted_in_the_middle_between_two_measures_reads_at_least_until_the_ones_after_it_go() {
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("A", 1, &[("x#0", 100, 100)]), ("B", 2, &[("x#0", 100, 100)]), ("C", 3, &[("x#0", 10, 110)])], &mut book, "r");
        assert_eq!(repo_figure("r", &r, &book).bytes, Some(210));
        apply_listing(&mut r, &[listed("A", "SUCCESS", 1), listed("C", "SUCCESS", 3)], &book, "r");
        book.remove("r", "B");
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.at_least, f.again), (None, Some(110), false), "{f:?}");
        assert_eq!(f.why, vec![deleted_why("A", "C")]);
        // A snapshot taken after it was found gone holds none of its files unseen; C still may.
        apply_listing(&mut r, &[listed("A", "SUCCESS", 1), listed("C", "SUCCESS", 3), listed("D", "SUCCESS", 4)], &book, "r");
        assert_eq!(r.deleted.len(), 1);
        // Retention takes A, then C: the reason goes with C.
        apply_listing(&mut r, &[listed("C", "SUCCESS", 3), listed("D", "SUCCESS", 4)], &book, "r");
        assert_eq!(r.deleted.len(), 1, "C started after B and is kept");
        apply_listing(&mut r, &[listed("D", "SUCCESS", 4)], &book, "r");
        assert!(r.deleted.is_empty(), "{:?}", r.deleted);
        // Retention alone (oldest first) is never a deletion in the middle.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("A", 1, &[("x#0", 100, 100)]), ("B", 2, &[("x#0", 100, 100)]), ("C", 3, &[("x#0", 10, 110)])], &mut book, "r");
        apply_listing(&mut r, &[listed("B", "SUCCESS", 2), listed("C", "SUCCESS", 3)], &book, "r");
        apply_listing(&mut r, &[listed("C", "SUCCESS", 3)], &book, "r");
        assert!(r.deleted.is_empty());
        // The newest deleted: nothing after it holds its files.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("A", 1, &[("x#0", 100, 100)]), ("B", 2, &[("x#0", 100, 100)])], &mut book, "r");
        apply_listing(&mut r, &[listed("A", "SUCCESS", 1)], &book, "r");
        assert!(r.deleted.is_empty());
    }

    /// Review of d443d52, item 4: a pinned old snapshot holding a shard every daily holds too
    /// (`.kibana`), the dailies uploading nothing new to it. A daily deleted out of order then
    /// frees nothing a later one holds unseen on that shard: not a middle deletion. The same daily
    /// having uploaded to that shard is one.
    #[test]
    fn a_deleted_snapshot_counts_in_the_middle_only_where_it_uploaded_to_a_shard_an_older_one_holds() {
        let listing = [listed("pinned", "SUCCESS", 1), listed("d2", "SUCCESS", 11)];
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("pinned", 1, &[("kibana#0", 50, 50)]),
                              ("d1", 10, &[("kibana#0", 0, 50), ("logs-1#0", 100, 100)]),
                              ("d2", 11, &[("kibana#0", 0, 50), ("logs-2#0", 100, 100)])], &mut book, "r");
        apply_listing(&mut r, &listing, &book, "r");
        assert!(r.deleted.is_empty(), "uploaded nothing to the shared shard: {:?}", r.deleted);
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("pinned", 1, &[("kibana#0", 50, 50)]),
                              ("d1", 10, &[("kibana#0", 20, 70), ("logs-1#0", 100, 100)]),
                              ("d2", 11, &[("kibana#0", 0, 70), ("logs-2#0", 100, 100)])], &mut book, "r");
        apply_listing(&mut r, &listing, &book, "r");
        assert_eq!(r.deleted.iter().map(|d| (d.name.as_str(), d.before.as_str(), d.after.as_str())).collect::<Vec<_>>(), [("d1", "pinned", "d2")]);
    }

    /// Review of d443d52, item 6: the deleted snapshot's start known to the millisecond, a new
    /// one listed in the same second (known only to the second): it may have started after, so
    /// it counts as after, and the deletion is recorded.
    #[test]
    fn a_snapshot_listed_in_the_same_second_as_a_deleted_one_counts_as_after_it() {
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("A", 1, &[("x#0", 100, 100)]), ("B", 5, &[("x#0", 100, 100)])], &mut book, "r");
        r.snapshots.get_mut("B").unwrap().start_ms = Some(5_500);
        apply_listing(&mut r, &[listed("A", "SUCCESS", 1), listed("N", "SUCCESS", 5)], &book, "r");
        assert_eq!(r.deleted.iter().map(|d| (d.name.as_str(), d.after.as_str())).collect::<Vec<_>>(), [("B", "N")]);
    }

    /// Review of d443d52, item 7: one snapshot known only to the second ties with every one in
    /// that second, not with one neighbour: c (5 s) with a (5.100 s) and b (5.900 s) is one group.
    #[test]
    fn a_start_known_only_to_the_second_ties_with_every_snapshot_in_that_second() {
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("a", 5, &[("x#0", 100, 100)]), ("b", 5, &[("x#0", 10, 110)]), ("c", 5, &[("x#0", 30, 130)])], &mut book, "r");
        r.snapshots.get_mut("a").unwrap().start_ms = Some(5_100);
        r.snapshots.get_mut("b").unwrap().start_ms = Some(5_900);
        let f = repo_figure("r", &r, &book);
        assert_eq!(f.at_least, Some(140), "{f:?}");
        assert!(f.why.iter().any(|w| w.starts_with("c and b started at the same moment")), "{f:?}");
    }

    /// Review of d443d52, item 8: a `_status` start more than a second from the listing's is not
    /// trusted over it: the snapshot ties with any other inside the span between the two.
    #[test]
    fn a_status_start_far_from_the_listing_start_ties_across_the_span() {
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("q", 7, &[("x#0", 100, 100)]), ("p", 5, &[("x#0", 10, 110)])], &mut book, "r");
        r.snapshots.get_mut("q").unwrap().start_ms = Some(7_200);
        r.snapshots.get_mut("p").unwrap().start_ms = Some(9_000);
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.at_least), (None, Some(110)), "{f:?}");
        assert!(f.why.iter().any(|w| w.contains("started at the same moment")), "{f:?}");
    }

    /// Review of e07b32d, item 6: an old snapshot made by hand of another index, kept for good,
    /// and daily snapshots kept N, the oldest deleted first: whole. The first kept daily of a
    /// shard uses files a deleted daily uploaded, which is retention, not evidence.
    #[test]
    fn an_old_manual_snapshot_of_another_index_and_daily_retention_is_whole() {
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("manual", 1, &[("old#0", 500, 500)]),
                              ("d1", 10, &[("logs#0", 100, 100)]), ("d2", 11, &[("logs#0", 20, 120)]), ("d3", 12, &[("logs#0", 30, 150)])], &mut book, "r");
        assert_eq!(repo_figure("r", &r, &book).bytes, Some(650));
        // d4 taken, d1 deleted (keep 3): the manual one is older, but holds no shard of d1.
        book.put("r", "d4", &[("logs#0".to_string(), 10, 160)]);
        apply_listing(&mut r, &[listed("manual", "SUCCESS", 1), listed("d2", "SUCCESS", 11), listed("d3", "SUCCESS", 12), listed("d4", "SUCCESS", 13)], &book, "r");
        book.remove("r", "d1");
        let d4 = r.snapshots.get_mut("d4").unwrap();
        (d4.incremental, d4.total, d4.per_shard) = (Some(10), Some(160), true);
        assert!(r.deleted.is_empty(), "{:?}", r.deleted);
        let f = repo_figure("r", &r, &book);
        // d2's total, 120, is every file it holds; then +30, +10.
        assert_eq!((f.bytes, f.why.clone()), (Some(660), vec![]), "{f:?}");
    }

    /// Review of e07b32d, item 2: two snapshots with the same start. Taken in the order that
    /// gives the smaller figure, no deletion read from the tie, "at least" when the orders differ.
    #[test]
    fn snapshots_that_tie_take_the_smaller_order_and_raise_no_evidence() {
        let ms = |r: &mut Repo, n: &str, t: i64| r.snapshots.get_mut(n).unwrap().start_ms = Some(t);
        // Two starts in one second, told apart by the milliseconds: ordered, whole.
        let mut book = ShardBook::default();
        let mut r = repo_of(&[("b", 5, &[("x#0", 100, 100)]), ("a", 5, &[("x#0", 10, 110)])], &mut book, "r");
        ms(&mut r, "b", 5_100);
        ms(&mut r, "a", 5_900);
        let f = repo_figure("r", &r, &book);
        assert_eq!((f.bytes, f.why.clone()), (Some(110), vec![]), "{f:?}");
        // The same millisecond: by name "a" first would read 10 then a deletion before "b";
        // the tie raises none, and the smaller of the two orders is shown, "at least".
        ms(&mut r, "a", 5_100);
        let f = repo_figure("r", &r, &book);
        assert_eq!(f.at_least, Some(110), "{f:?}");
        assert!(f.why.iter().all(|w| !w.contains("was deleted")), "{f:?}");
        assert!(f.why[0].contains("started at the same moment"), "{f:?}");
        // Tied, and every order gives the same: whole.
        let mut book = ShardBook::default();
        let r = repo_of(&[("p", 7, &[("x#0", 50, 50)]), ("q", 7, &[("y#0", 60, 60)])], &mut book, "r");
        assert_eq!(repo_figure("r", &r, &book).bytes, Some(110));
        // Every order of a few: least and most.
        assert_eq!(tied_orders(0, &[(100, 100), (10, 110)]), (110, Some(210)));
        assert_eq!(tied_orders(5, &[(1, 1)]), (6, Some(6)));
        let many: Vec<(u64, u64)> = (0..10).map(|i| (i, 10 * i)).collect();
        assert_eq!(tied_orders(3, &many), (90, None), "past the limit: a bound under every order");
    }

    /// One "same place" rule for the core and the pages: tools/unit/fixtures/same-place.json,
    /// read here and by tools/unit (ui/js/core/volume.js sameLocation).
    #[test]
    fn the_same_place_rule_is_the_pages_rule() {
        let cases: Value = serde_json::from_str(include_str!("../../../tools/unit/fixtures/same-place.json")).unwrap();
        for c in cases.as_array().unwrap() {
            type Row = (String, String, Option<String>, Option<String>, bool);
            let repos: Vec<Row> = c["repos"].as_array().unwrap().iter().map(|r| (
                r["name"].as_str().unwrap().to_string(), r["type"].as_str().unwrap_or("").to_string(),
                r["location"].as_str().map(String::from), r.get("settings").and_then(repo_via),
                r["readonly"].as_bool().unwrap_or(false) || r["type"] == "url")).collect();
            let got = same_place(repos.iter().map(|(n, k, w, via, ro)| (n, k.as_str(), w.as_deref(), via.as_deref(), *ro)));
            let want: BTreeMap<String, String> = serde_json::from_value(c["twins"].clone()).unwrap();
            assert_eq!(got, want, "{}", c["case"]);
        }
        let r = parse_repos(&json!({ "u": { "type": "url", "settings": { "url": "file:///mnt/a" } } })).unwrap();
        assert!(r[0].readonly, "a url repository is read-only");
        // The endpoint and client come from the settings as registered.
        let r = parse_repos(&json!({ "s": { "type": "s3", "settings": { "bucket": "b", "endpoint": "Minio.Local:9000/", "client": "backup" } } })).unwrap();
        assert_eq!(r[0].via.as_deref(), Some("minio.local:9000|backup"));
    }

    #[test]
    fn the_cluster_figure_counts_a_repository_twice_at_one_place_once() {
        let mut book = ShardBook::default();
        let mut f = ClusterFile::default();
        f.repos.insert("a".into(), repo_of(&[("s1", 1, &[("x#0", 100, 100)])], &mut book, "a"));
        let mut twin = repo_of(&[("s1", 1, &[("x#0", 100, 100)])], &mut book, "b");
        twin.where_ = Some("/mnt/a".into());
        f.repos.insert("b".into(), twin);
        f.repos.insert("c".into(), repo_of(&[("t1", 1, &[("y#0", 7, 7)])], &mut book, "c"));
        let s = size_of(&f, &book, 5, Some("ann".into()));
        assert_eq!((s.bytes, s.at_least, s.def, s.at, s.by.as_deref()), (Some(107), None, SIZE_DEF, 5, Some("ann")));
        assert_eq!(s.repos["b"].same_as.as_deref(), Some("a"));
        assert_eq!((s.of, s.counted), (2, 2), "the twin's snapshots are the same ones");
        // One repository not measured: the cluster "at least" what is known, and why.
        f.repos.get_mut("c").unwrap().snapshots.get_mut("t1").unwrap().incremental = None;
        let s = size_of(&f, &book, 5, None);
        assert_eq!((s.bytes, s.at_least), (None, Some(100)));
        assert_eq!(s.why, vec!["c: 0 of 1 snapshot measured".to_string()]);
        assert!(s.again);
    }

    #[test]
    fn the_book_round_trips_and_an_unchanged_shard_costs_its_key_only() {
        let mut book = ShardBook::default();
        let mut f = ClusterFile::default();
        let figs = |n: u64| -> Vec<(String, u64, u64)> { (0..50).map(|i| (format!("logs-{i}#0"), if i == n { 7 } else { 0 }, 1000 + i)).collect() };
        let mut r = Repo::default();
        for n in 0..10u64 {
            let name = format!("s{n}");
            book.put("r", &name, &figs(n));
            r.snapshots.insert(name, Snap { start: Some(n as i64), per_shard: true, ..measured(1, 1) });
        }
        f.repos.insert("r".into(), r);
        let b = book.to_bytes(&f).unwrap();
        let back = ShardBook::from_bytes(&b).unwrap();
        for n in 0..10 {
            assert_eq!(back.get("r", &format!("s{n}")).unwrap().len(), 50);
            let k = |name: &str| back.ix[name];
            let mut want: Vec<ShardFig> = figs(n).iter().map(|(name, i, t)| (k(name), *i, *t)).collect();
            want.sort_unstable_by_key(|e| e.0);
            assert_eq!(back.get("r", &format!("s{n}")).unwrap(), want.as_slice());
        }
        let v: Value = serde_json::from_slice(&b).unwrap();
        // Each later snapshot: two shards changed (the one it added to, the one the one before
        // added to), the rest by key alone.
        assert_eq!(v["repos"]["r"][5]["d"].as_array().unwrap().len(), 6, "{}", v["repos"]["r"][5]);
        assert_eq!(v["repos"]["r"][5]["s"], serde_json::json!([0, 4, 2, 44]), "the 48 unchanged as two runs");
        // A pruned snapshot's figures go, and with them keys nobody uses.
        f.repos.get_mut("r").unwrap().snapshots.retain(|n, _| n == "s9");
        book.retain_listed(&f);
        assert_eq!(book.len(), 1);
        // Broken: an error, never a wrong figure.
        assert!(ShardBook::from_bytes(br#"{"version":2,"keys":[],"repos":{"r":[{"n":"a","s":[0,1]}]}}"#).is_err());
        assert!(ShardBook::from_bytes(br#"{"version":2,"keys":["k"],"repos":{"r":[{"n":"a","s":[0]}]}}"#).is_err());
        assert!(ShardBook::from_bytes(br#"{"version":2,"keys":["k"],"repos":{"r":[{"n":"a","d":[5,1,1]}]}}"#).is_err());
        assert!(ShardBook::from_bytes(br#"{"version":2,"keys":["k"],"repos":{"r":[{"n":"a","d":[0,1,1]},{"n":"b","s":[4294967295,2]}]}}"#).is_err());
        assert!(ShardBook::from_bytes(br#"{"version":1,"keys":[],"repos":{}}"#).is_err(), "another version: read afresh, never guessed");
    }

    /// The storage a realistic large repository needs (Fable MED 5): 168 daily snapshots of
    /// 1,500 one-shard indices — 50 index patterns kept 30 days — each snapshot adding today's 50
    /// and finishing yesterday's. Printed with --nocapture.
    #[test]
    fn the_book_of_168_snapshots_of_1500_shards_stays_small() {
        let mut book = ShardBook::default();
        let mut r = Repo::default();
        for day in 0..168u64 {
            let mut figs = vec![];
            for back in 0..30u64 {
                let Some(d) = (day + 30).checked_sub(back) else { continue };
                for p in 0..50u64 {
                    let name = format!("logs-pattern{p:02}-2026.{:03}#0", d);
                    let t = 4_000_000_000 + p * 1_000_003 + d * 7;
                    // Half written by its first snapshot, the rest by the next; unchanged after.
                    let (inc, tot) = match back { 0 => (t / 2, t / 2), 1 => (t - t / 2, t), _ => (0, t) };
                    figs.push((name, inc, tot));
                }
            }
            let name = format!("nightly-{day:03}");
            book.put("r", &name, &figs);
            r.snapshots.insert(name, Snap { start: Some(day as i64 * 86_400_000), per_shard: true, ..measured(1, 1) });
        }
        let mut f = ClusterFile::default();
        f.repos.insert("r".into(), r);
        let b = book.to_bytes(&f).unwrap();
        let entries: usize = book.repos["r"].values().map(Vec::len).sum();
        let main = serde_json::to_vec(&f).unwrap().len();
        eprintln!("168 snapshots x 1500 shards: {entries} figures; per-shard file {} bytes ({:.0} KiB); cluster file {} bytes",
                  b.len(), b.len() as f64 / 1024.0, main);
        assert_eq!(entries, 168 * 1500);
        assert!(b.len() < 1_000_000, "{} bytes", b.len());
        let t = std::time::Instant::now();
        let back = ShardBook::from_bytes(&b).unwrap();
        let s = size_of(&f, &back, 1, None);
        eprintln!("read and worked out in {:?}: {:?}", t.elapsed(), s.bytes);
        assert!(s.bytes.is_some(), "{s:?}");
    }

    /// The bound (review of e07b32d, item 8): a book at `MAX_BOOK_FIGS` — 400 daily snapshots of
    /// 2,500 one-shard indices — encoded, read back and worked out; one figure more does not fit.
    /// Its peak memory (Linux VmHWM) and file size are printed. Run alone, it is the only thing
    /// in the process: `cargo test --lib repo_size::tests::the_bound -- --ignored --nocapture`.
    #[test]
    #[ignore = "large: run alone for the peak memory"]
    fn the_bound_book_peak_memory() {
        let hwm = || std::fs::read_to_string("/proc/self/status").ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM")).map(|l| l.split_whitespace().nth(1).unwrap_or("0").parse::<u64>().unwrap_or(0)));
        let before = hwm();
        let mut book = ShardBook::default();
        let mut r = Repo::default();
        for day in 0..400u64 {
            let mut figs = Vec::with_capacity(2500);
            for back in 0..50u64 {
                let d = day + 50 - back;
                for p in 0..50u64 {
                    let t = 4_000_000_000 + p * 1_000_003 + d * 7;
                    let (inc, tot) = match back { 0 => (t / 2, t / 2), 1 => (t - t / 2, t), _ => (0, t) };
                    figs.push((format!("logs-pattern{p:02}-2026.{d:04}#0"), inc, tot));
                }
            }
            let name = format!("nightly-{day:03}");
            assert!(book.fits("r", &name, figs.len()), "day {day}");
            book.put("r", &name, &figs);
            r.snapshots.insert(name, Snap { start: Some(day as i64 * 86_400_000), per_shard: true, ..measured(1, 1) });
        }
        assert_eq!(book.figures(), MAX_BOOK_FIGS);
        assert!(!book.fits("r", "one-more", 1), "past the bound");
        let mut f = ClusterFile::default();
        f.repos.insert("r".into(), r);
        let t = std::time::Instant::now();
        let b = book.to_bytes(&f).unwrap();
        drop(book);
        let back = ShardBook::from_bytes(&b).unwrap();
        let s = size_of(&f, &back, 1, None);
        eprintln!("bound: {} figures; file {} bytes ({:.1} MiB); encode+read+figure {:?}; peak memory (VmHWM) {:?} KiB before, {:?} KiB after",
                  back.figures(), b.len(), b.len() as f64 / 1048576.0, t.elapsed(), before, hwm());
        assert!(s.bytes.is_some(), "{s:?}");
        assert!((b.len() as u64) < MAX_BOOK_FILE_BYTES);
    }

    /* ----------------------------------------- the model ----------------------------------------- */

    /// A repository simulated file by file, as Elasticsearch keeps it: each shard's live files;
    /// a snapshot references them all, its incremental the files the repository did not hold
    /// (held = referenced by a snapshot kept at the time); deleting a snapshot drops the files no
    /// kept snapshot references. The kept-snapshot usage is the bytes of the files the kept
    /// snapshots reference. A Measure (`measure`) reads the listing into a file and book kept
    /// between Measures, as a run does.
    struct Model {
        rng: rand::rngs::StdRng,
        next_file: u64,
        sizes: HashMap<u64, u64>,
        /// shard key → live files.
        live: BTreeMap<String, Vec<u64>>,
        /// kept snapshots, oldest first: name, start (s), shard → files.
        kept: Vec<(String, i64, BTreeMap<String, Vec<u64>>)>,
        figs: HashMap<String, Vec<(String, u64, u64)>>,
        taken: i64,
        /// The start of the last snapshot taken (a tie takes it again).
        last_start: i64,
        repo: Repo,
        book: ShardBook,
    }

    impl Model {
        fn new(seed: u64) -> Model {
            use rand::SeedableRng;
            let mut m = Model { rng: rand::rngs::StdRng::seed_from_u64(seed), next_file: 0, sizes: HashMap::new(), live: BTreeMap::new(), kept: vec![],
                                figs: HashMap::new(), taken: 0, last_start: 0, repo: Repo { kind: "fs".into(), ..Default::default() }, book: ShardBook::default() };
            for i in 0..4 {
                let f = (0..3).map(|_| m.file()).collect();
                m.live.insert(format!("ix{i}#0"), f);
            }
            m
        }

        fn file(&mut self) -> u64 {
            use rand::Rng;
            self.next_file += 1;
            self.sizes.insert(self.next_file, self.rng.gen_range(1..1000));
            self.next_file
        }

        /// Indexing between snapshots: new segments, a merge now and then, an index rolled over.
        fn churn(&mut self) {
            use rand::Rng;
            let keys: Vec<String> = self.live.keys().cloned().collect();
            for k in keys {
                if self.rng.gen_bool(0.5) {
                    let f = self.file();
                    self.live.get_mut(&k).unwrap().push(f);
                }
                if self.rng.gen_bool(0.2) {
                    // A merge: some files go, one new takes their place.
                    let n = self.rng.gen_range(1..=self.live[&k].len());
                    let f = self.file();
                    let v = self.live.get_mut(&k).unwrap();
                    v.drain(..n);
                    v.push(f);
                }
            }
            if self.rng.gen_bool(0.15) {
                let i = self.next_file;
                let f = vec![self.file()];
                self.live.insert(format!("new{i}#0"), f);
            }
        }

        fn held(&self, key: &str) -> std::collections::HashSet<u64> {
            self.kept.iter().filter_map(|(_, _, s)| s.get(key)).flatten().copied().collect()
        }

        /// A snapshot; with `tie`, at the same start as the one before it.
        fn take(&mut self, tie: bool) {
            self.taken += 1;
            let name = format!("s{:04}", self.taken);
            let start = if tie && self.taken > 1 { self.last_start } else { self.taken * 10 };
            self.last_start = start;
            let mut figs = vec![];
            for (k, files) in &self.live {
                let held = self.held(k);
                let tot: u64 = files.iter().map(|f| self.sizes[f]).sum();
                let inc: u64 = files.iter().filter(|f| !held.contains(f)).map(|f| self.sizes[f]).sum();
                figs.push((k.clone(), inc, tot));
            }
            self.figs.insert(name.clone(), figs);
            self.kept.push((name, start, self.live.clone()));
        }

        fn used(&self) -> u64 {
            let mut all = std::collections::HashSet::new();
            for (_, _, s) in &self.kept {
                for files in s.values() {
                    all.extend(files.iter().copied());
                }
            }
            all.iter().map(|f| self.sizes[f]).sum()
        }

        /// A Measure: the listing applied, the snapshots not measured asked, as a run does.
        fn measure(&mut self) {
            let rows: Vec<Listed> = self.kept.iter().map(|(n, t, _)| Listed { id: n.clone(), state: "SUCCESS".into(), start: Some(t * 1000) }).collect();
            apply_listing(&mut self.repo, &rows, &self.book, "r");
            for (name, start, _) in &self.kept {
                let s = self.repo.snapshots.get_mut(name).unwrap();
                if s.measured() {
                    continue;
                }
                let figs = &self.figs[name];
                let (inc, tot) = figs.iter().fold((0, 0), |(a, b), (_, i, t)| (a + i, b + t));
                (s.incremental, s.total, s.per_shard, s.start_ms, s.measured_at) = (Some(inc), Some(tot), true, Some(start * 1000), Some(1));
                self.book.put("r", name, figs);
            }
            let f = ClusterFile { repos: [("r".to_string(), self.repo.clone())].into(), ..Default::default() };
            self.book.retain_listed(&f);
        }

        /// The figure, through the book's file and back, as a run reads it.
        fn figure(&self) -> RepoFigure {
            let f = ClusterFile { repos: [("r".to_string(), self.repo.clone())].into(), ..Default::default() };
            let book = ShardBook::from_bytes(&self.book.to_bytes(&f).unwrap()).unwrap();
            repo_figure("r", &f.repos["r"], &book)
        }
    }

    /// Random histories, four ways: retention only (the oldest deleted first) or deletions
    /// anywhere; measured once at the end or after every snapshot; some with snapshots that
    /// start at the same moment. Always: never above the kept snapshots' usage, and whole only
    /// when it is the usage, exactly, wherever deletions were seen between two Measures.
    #[test]
    fn the_figure_is_never_above_the_kept_snapshots_usage_and_is_it_under_retention() {
        use rand::Rng;
        let (mut exact, mut caught, mut short_unseen, mut seen_between, mut tied) = (0, 0, 0, 0, 0);
        for seed in 0..600u64 {
            let mut m = Model::new(seed);
            let (middle, every) = (seed % 4 == 1 || seed % 4 == 2, seed % 4 >= 2);
            let ties = (seed / 4) % 2 == 1;
            for _ in 0..m.rng.gen_range(3..14) {
                m.churn();
                let tie = ties && m.rng.gen_bool(0.3);
                m.take(tie);
                if m.kept.len() > 4 && m.rng.gen_bool(0.5) {
                    let at = if middle { m.rng.gen_range(0..m.kept.len() - 1) } else { 0 };
                    m.kept.remove(at);
                }
                if every {
                    m.measure();
                }
            }
            m.measure();
            let (f, used) = (m.figure(), m.used());
            let fig = f.bytes.or(f.at_least).unwrap();
            assert!(fig <= used, "seed {seed}: {fig} above the {used} the kept snapshots use: {f:?}");
            let has_tie = f.why.iter().any(|w| w.contains("same moment"));
            tied += has_tie as u32;
            if !middle {
                if ties {
                    // Retention with ties: whole is the usage; else the smaller order, said.
                    assert!(f.bytes.is_none_or(|b| b == used), "seed {seed}: {f:?} vs {used}");
                    assert!(f.why.iter().all(|w| !w.contains("deleted")), "seed {seed}: retention read as a deletion: {f:?}");
                } else {
                    assert_eq!((f.bytes, f.why.clone()), (Some(used), vec![]), "seed {seed}: retention only, the figure is the usage");
                    exact += 1;
                }
            } else if every {
                // Seen between two Measures: never a short figure read as whole.
                assert!(f.bytes.is_none_or(|b| b == used), "seed {seed}: a deletion between two Measures not caught: {f:?} vs {used}");
                seen_between += 1;
            } else if f.at_least.is_some() {
                caught += 1;
            } else if fig < used {
                short_unseen += 1;
            }
        }
        eprintln!("model: {exact} exact under retention; middle deletions before the first Measure: {caught} read \"at least\", {short_unseen} short with no sign; {seen_between} seen between Measures, never short unseen; {tied} with a tie said");
        assert_eq!((exact, seen_between), (150, 150));
        // Deleted before ElasticPro first measured (the stated limit): mostly read "at least" from
        // the statistics, some short with no sign — bounds from these seeds, so a change that
        // reads fewer, or misses more, fails here.
        assert!(caught >= CAUGHT_AT_LEAST, "{caught}");
        assert!(short_unseen <= SHORT_UNSEEN_AT_MOST, "{short_unseen}");
        assert!(tied > 0, "the ties were never exercised");
    }
    /// Review of d443d52, item 1: measured every third snapshot, deletions anywhere but the
    /// newest — so some snapshots are taken and deleted between two Measures, never listed by
    /// one. Those are under the stated limit: never above the usage, and how many end short with
    /// no sign is bounded here (and said in docs/HANDBOOK.md "Snapshot sizes").
    #[test]
    fn measured_every_few_snapshots_a_snapshot_no_measure_listed_is_the_stated_limit() {
        use rand::Rng;
        let (mut exact, mut caught, mut short_unseen) = (0u32, 0u32, 0u32);
        for seed in 0..300u64 {
            let mut m = Model::new(10_000 + seed);
            for step in 0..m.rng.gen_range(6..16) {
                m.churn();
                m.take(false);
                if m.kept.len() > 3 && m.rng.gen_bool(0.5) {
                    let at = m.rng.gen_range(0..m.kept.len() - 1);
                    m.kept.remove(at);
                }
                if step % 3 == 2 {
                    m.measure();
                }
            }
            m.measure();
            let (f, used) = (m.figure(), m.used());
            let fig = f.bytes.or(f.at_least).unwrap();
            assert!(fig <= used, "seed {seed}: {fig} above the {used} the kept snapshots use: {f:?}");
            match (f.bytes, f.at_least) {
                (Some(b), _) if b == used => exact += 1,
                (Some(_), _) => short_unseen += 1,
                _ => caught += 1,
            }
        }
        eprintln!("model, measured every third snapshot: {exact} exact, {caught} read \"at least\", {short_unseen} short with no sign (of 300)");
        assert!(short_unseen <= EVERY_THIRD_SHORT_UNSEEN_AT_MOST, "{short_unseen}");
        assert!(caught >= EVERY_THIRD_CAUGHT_AT_LEAST, "{caught}");
    }
    // From these 300 seeds (deterministic): 22 exact, 274 "at least", 4 short with no sign.
    const EVERY_THIRD_SHORT_UNSEEN_AT_MOST: u32 = 4;
    const EVERY_THIRD_CAUGHT_AT_LEAST: u32 = 274;

    // From these 600 seeds (deterministic): 110 caught, 10 short with no sign.
    const CAUGHT_AT_LEAST: u32 = 110;
    const SHORT_UNSEEN_AT_MOST: u32 = 10;
}
