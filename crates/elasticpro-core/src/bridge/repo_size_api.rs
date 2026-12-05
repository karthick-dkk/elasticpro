//! The core's side of the repository sizes (`repo_size`, docs/JOBS.md `repo.size`): the
//! measurement of one cluster when a person asks, and the messages `REPO_SIZE_GET` /
//! `REPO_SIZE_RUN`. Nothing measures on a timer (owner, 2026-12-04).
//!
//! Only reads (`GET`), so no write gate; but it is load on the cluster, so it obeys what the
//! collections obey: the emergency stop, the cluster's Snapshots switch and heavy-job hours (Edit
//! cluster › Collection), a busy cluster, and the job's lane (docs/JOBS.md "Governor"). One
//! cluster at a time, one `_status` at a time, paced, at most `cap` a run, and a time limit.
//!
//! A run started while another cluster is measured is *queued*; once it holds the permit every
//! gate is asked again before its first request. While it measures, the emergency stop, the
//! switch, the heavy-job hours closing, the cluster going away, a busy cluster, a cancel, the
//! time limit, or `FAIL_STOP` failures in a row end it, keeping what it measured. At its end the
//! figure is worked out (`repo_size::size_of`) and kept with when and by whom — the person who
//! pressed Measure, Run now or Retry.
//!
//! The per-shard book is the large part (up to `MAX_BOOK_FIGS` figures): it is read, encoded and
//! written, and the figure worked out, on the blocking pool (`spawn_blocking`), never on the
//! async threads.

use super::{Caller, Core};
use crate::fleet::now_ms;
use crate::http::EsRequest;
use crate::jobs::{self, Outcome, RunMeta, Trigger};
use crate::repo_size::{self as rs, ClusterFile, RunSummary, ShardBook};
use crate::volume::schedule as vsched;
use chrono::NaiveDateTime;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

fn bad(kind: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "kind": kind, "message": message.into() })
}

/// Who a run's figure is kept as: the person who pressed Measure, Run now or Retry.
fn repo_size_by(caller: Option<&Caller>) -> String {
    caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into())
}

/// The book and the file written, the book first (the file never says a snapshot's per-shard
/// sizes are kept before they are), on the blocking pool. The book comes back, with why a file
/// could not be written (`Err`): a run whose files were not kept does not end "completed".
/// What one save wrote: the sizes file (what every page shows) and the per-shard book (what the
/// next Measure counts on), each with why it was not written. Kept apart: only the sizes file of
/// the run's last save decides whether the run kept its figure (`Saved`).
struct SaveRes {
    file: Result<(), String>,
    book: Result<(), String>,
}

async fn save_off(store: &rs::Store, id: &str, f: &ClusterFile, book: ShardBook) -> (ShardBook, SaveRes) {
    let (store, id, f) = (store.clone(), id.to_string(), f.clone());
    tokio::task::spawn_blocking(move || {
        let book_res = store.write_book(&id, &book, &f).map_err(|e| {
            tracing::warn!(cluster = %id, error = %e, "repository sizes: the per-shard file could not be written");
            format!("the per-shard sizes could not be written: {e}")
        });
        let file = store.write(&id, &f).map_err(|e| {
            tracing::warn!(cluster = %id, error = %e, "repository sizes: the file could not be written");
            format!("the sizes file could not be written: {e}")
        });
        (book, SaveRes { file, book: book_res })
    }).await.unwrap_or_else(|e| {
        // Lost with the task: the snapshots it held read "not yet measured per shard" (at least)
        // until a Measure asks them again — never a figure it no longer has.
        tracing::warn!(error = %e, "repository sizes: writing the files failed");
        let why = format!("writing the files stopped: {e}");
        (ShardBook::default(), SaveRes { file: Err(why.clone()), book: Err(why) })
    })
}

/// The saves of one run, as they went. The run ends Failed only when its LAST save could not
/// write the sizes file: that is the file the pages read, so its figure is the one kept before.
/// A save before it that failed, and a per-shard book not written at the end, leave the figure
/// written — each is a note, not a failure: the earlier one was written over by the last save,
/// and a book not written only means the next Measure asks those snapshots again.
#[derive(Default)]
struct Saved {
    /// The first sizes file and the first book a save before the last could not write.
    file: Option<String>,
    book: Option<String>,
}

impl Saved {
    /// A save before the last: what it could not write is kept, the first of each.
    fn earlier(&mut self, r: SaveRes) {
        self.file = self.file.take().or(r.file.err());
        self.book = self.book.take().or(r.book.err());
    }

    /// The last save: the sizes file not written is the run's failure (Err). The notes: what an
    /// earlier save could not write and the last one did, and a book the last could not write.
    fn last(self, r: SaveRes) -> (Result<(), String>, Vec<String>) {
        let mut notes = vec![];
        if let (Some(why), true) = (self.file, r.file.is_ok()) {
            notes.push(format!("an earlier save: {why} (the last save wrote it)"));
        }
        match (r.book, self.book) {
            (Err(why), _) => notes.push(format!("{why}: the figure is kept; the next Measure asks those snapshots again")),
            (Ok(()), Some(why)) => notes.push(format!("an earlier save: {why} (the last save wrote it)")),
            (Ok(()), None) => {}
        }
        (r.file, notes)
    }
}

/// The outcome of a run whose files could not all be written: failed, whatever it measured —
/// the figure the pages show is the one kept before.
fn not_kept(why: &str, records: Option<u64>) -> Outcome {
    Outcome::failed(format!("{why}: the figure the pages show is the one kept before; Measure again once the server's disk takes writes"), records)
}

/// Why a measurement stopped before it asked everything.
enum Stop {
    Cancelled(String),
    Busy(String),
    /// The stop, the switch, the hours, the cluster gone, or the time limit.
    Halt(String),
    /// `FAIL_STOP` requests in a row refused or failed.
    Failed(String),
}

/// A failed request: why in words, and what it says about the cluster.
struct Fail {
    why: String,
    kind: rs::FailKind,
}

impl Fail {
    fn answer(why: String) -> Fail {
        Fail { why, kind: rs::FailKind::Answer }
    }

    /// Whether the run stops at this failure: busy at once, the cluster's own at the
    /// `FAIL_STOP`th in a row (`fails` counts them; anything else ends a row).
    fn stop(&self, fails: &mut u32) -> Option<Stop> {
        match self.kind {
            rs::FailKind::Busy => Some(Stop::Busy(format!("it answered {}", self.why))),
            rs::FailKind::Cluster => {
                *fails += 1;
                (*fails >= rs::FAIL_STOP).then(|| Stop::Failed(format!(
                    "the cluster refused or failed {fails} requests in a row (the last: {}); the rest is asked by the next Measure", self.why)))
            }
            rs::FailKind::Gone | rs::FailKind::Answer => {
                *fails = 0;
                None
            }
        }
    }
}

/// A time limit in words: "20 min", "2 s".
fn limit_words(ms: u64) -> String {
    if ms >= 60_000 { format!("{} min", ms / 60_000) } else { format!("{} s", ms.div_ceil(1000)) }
}

impl Core {
    /* ------------------------------------------ messages ------------------------------------------ */

    /// `REPO_SIZE_GET {clusterId, statusOnly?, sizeOnly?}` (user) and `REPO_SIZE_RUN {clusterId}`
    /// (user, ≤ 1/min/cluster), on the clusters the caller sees. `statusOnly`: whether a run is
    /// going, from memory — the file is not read. `sizeOnly`: the figure without the snapshots.
    /// A display link (Play) may send only `REPO_SIZE_GET sizeOnly`, of its own clusters, and is
    /// answered its own view (`repo_size_play_view`), not the users' `sizeOnly` one.
    pub(crate) async fn repo_size_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let id = msg.get("clusterId").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if id.is_empty() {
            return bad("bad_request", "clusterId is required");
        }
        let size_only = msg.get("sizeOnly").and_then(Value::as_bool) == Some(true);
        if caller.is_some_and(|c| c.play_only()) && (t != "REPO_SIZE_GET" || !size_only) {
            return bad("forbidden", format!("{}: it may read only a cluster's repository size (sizeOnly)", crate::auth::PLAY_REFUSED));
        }
        if !self.fleet_visible(caller).contains(&id) {
            return bad("forbidden", "that is not a cluster you can see");
        }
        let Some(store) = &self.repo_size.store else {
            return bad("not_configured", "no data directory: repository sizes are kept only on a hosted server");
        };
        if t == "REPO_SIZE_GET" {
            if caller.is_some_and(|c| c.play_only()) {
                return match self.repo_size_read(store, &id) {
                    Ok(f) => self.repo_size_play_view(&id, &f),
                    Err(_) => bad("unreadable", "the stored repository size could not be read"),
                };
            }
            if msg.get("statusOnly").and_then(Value::as_bool) == Some(true) {
                let (running, queued) = self.repo_size.status(&id);
                return json!({ "ok": true, "clusterId": id, "running": running, "queued": queued });
            }
            let f = match self.repo_size_read(store, &id) {
                Ok(f) => f,
                Err(e) => return bad("unreadable", format!("the stored repository sizes could not be read ({e}); they are left as they are and a run measures nothing until the file is readable or removed")),
            };
            return self.repo_size_view(&id, f, size_only);
        }
        let by = repo_size_by(caller);
        match self.repo_size_may_start(&id, true) {
            Err(v) => v,
            Ok(()) => {
                let run_id = self.repo_size_start(id.clone(), Trigger::manual(&by), by.clone(), RunMeta::default());
                tracing::info!(target: "audit", user = %by, cluster = %id, run = %run_id, "repository sizes: measure now");
                json!({ "ok": true, "started": true, "clusterId": id, "runId": run_id })
            }
        }
    }

    /// The file as the pages read it: the figure the last run worked out (`size`), each
    /// snapshot's sizes (not with `size_only`), and whether a run is going. Never a per-shard size.
    fn repo_size_view(&self, id: &str, f: ClusterFile, size_only: bool) -> Value {
        let c = f.counts();
        let (running, queued) = self.repo_size.status(id);
        let mut v = json!({
            "ok": true, "clusterId": id, "capPerRun": self.repo_size.cap.load(Ordering::Relaxed),
            "measuredAt": f.measured_at, "lastRun": f.last_run, "size": f.size,
            "running": running, "queued": queued,
            "counts": { "of": c.of, "counted": c.counted, "failed": c.failed, "more": c.more, "inProgress": c.in_progress },
            "unlisted": f.unlisted(),
        });
        if !size_only {
            v["repos"] = json!(f.repos);
        }
        v
    }

    /// What a display link (Play) is answered: only what the Play slide draws — the figure (the
    /// same `size` the pages read), when it was measured, whether a run is going, and one fixed
    /// reason when it is not whole (`rs::play_reason`). Never who measured, the repositories,
    /// the snapshots, the last run or the counts: a wall's link is held by whoever was given it.
    fn repo_size_play_view(&self, id: &str, f: &ClusterFile) -> Value {
        let (running, queued) = self.repo_size.status(id);
        let size = f.size.as_ref().map(|s| json!({
            "def": s.def, "at": s.at, "bytes": s.bytes, "atLeast": s.at_least, "counted": s.counted, "of": s.of,
            "why": rs::play_reason(s, f).into_iter().collect::<Vec<_>>(),
        }));
        json!({ "ok": true, "clusterId": id, "running": running, "queued": queued, "size": size })
    }

    /// The cluster's address as the file keeps it (userinfo removed).
    fn repo_size_url(&self, id: &str) -> Option<String> {
        self.spec_for(id).map(|s| crate::config_diff::redact_url(&s.url))
    }

    /// The cluster's file, or an empty one when it was measured at another address: the id now
    /// names another cluster, whose snapshots are not those.
    fn repo_size_read(&self, store: &rs::Store, id: &str) -> Result<ClusterFile, String> {
        let f = store.read(id)?;
        match (&f.url, self.repo_size_url(id)) {
            (Some(was), Some(now)) if *was != now => Ok(ClusterFile::default()),
            _ => Ok(f),
        }
    }

    /// Server local time, as the gates read it.
    fn repo_size_local(&self) -> NaiveDateTime {
        (*self.repo_size.clock.lock()).unwrap_or_else(vsched::local_now)
    }

    /// Whether a run of `id` may start now; the refusal a person is answered with when not. On
    /// yes the cluster is taken (queued) in the same lock as the check, so two callers never
    /// both start it. `person`: a person asked on the page (the once-a-minute limit applies, and
    /// is then taken).
    fn repo_size_may_start(&self, id: &str, person: bool) -> Result<(), Value> {
        if self.volume_stopped() {
            return Err(bad("stopped", "the emergency stop is on: nothing is measured until it is over"));
        }
        let coll = self.collection_for(id);
        if !coll.on(crate::collection::Switch::Snapshots) {
            return Err(bad("switched_off", crate::collection::off_text(crate::collection::Switch::Snapshots)));
        }
        if let Some(why) = coll.heavy_closed_why(self.repo_size_local()) {
            return Err(bad("not_now", format!("not now — {why}")));
        }
        if self.volume_unreachable(id) {
            return Err(bad("unreachable", "the cluster is not answering; measure again when it is back"));
        }
        let now = now_ms();
        let mut runs = self.repo_size.runs.lock();
        let r = runs.entry(id.to_string()).or_default();
        if r.running || r.queued {
            let message = if r.running { "this cluster is being measured now" } else { "this cluster is queued: it is measured when the one before it ends" };
            return Err(json!({ "ok": false, "kind": "already_running", "message": message, "running": r.running, "queued": r.queued }));
        }
        if person {
            if let Some(at) = r.asked_at.filter(|at| now.saturating_sub(*at) < rs::RUN_EVERY_MS) {
                let wait = rs::RUN_EVERY_MS - now.saturating_sub(at);
                return Err(json!({ "ok": false, "kind": "rate_limited", "retryAfterMs": wait,
                                   "message": format!("measured a moment ago: once a minute per cluster (again in {} s)", wait.div_ceil(1000)) }));
            }
            r.asked_at = Some(now);
        }
        r.queued = true;
        Ok(())
    }

    /// `JOB_RUN repo.size {clusterIds?}` (a person's Run now on Jobs, or a retry they pressed):
    /// each cluster named (every one the caller sees when none is), now; one already being
    /// measured is left be. The figure is kept as the caller's, whichever they pressed.
    pub(crate) async fn repo_size_run_now(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>, trigger: Trigger, meta: RunMeta) -> Value {
        if self.repo_size.store.is_none() {
            return bad("not_configured", "no data directory: repository sizes are kept only on a hosted server");
        }
        let by = repo_size_by(caller);
        let visible = self.fleet_visible(caller);
        let ids: Vec<String> = match msg.get("clusterIds").and_then(Value::as_array) {
            Some(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
            None => visible.clone(),
        };
        let (mut started, mut already, mut skipped, mut run_id) = (vec![], vec![], vec![], None);
        for id in ids {
            if !visible.contains(&id) {
                skipped.push(json!({ "clusterId": id, "reason": "unknown" }));
                continue;
            }
            match self.repo_size_may_start(&id, false) {
                Ok(()) => {
                    run_id.get_or_insert(self.repo_size_start(id.clone(), trigger.clone(), by.clone(), meta.clone()));
                    started.push(id);
                }
                Err(v) if v["kind"] == "already_running" => already.push(id),
                Err(v) => skipped.push(json!({ "clusterId": id, "reason": v["message"] })),
            }
        }
        let run_id = run_id.or_else(|| self.jobs.running(jobs::REPO_SIZE));
        json!({ "ok": true, "started": started, "already": already, "skipped": skipped, "runId": run_id })
    }

    /* ------------------------------------------- the run ------------------------------------------- */

    /// Measure one cluster in the background, as a part of the job's run (one run for the
    /// clusters started while some still go). The caller has taken the cluster
    /// (`repo_size_may_start`): it is queued until it holds the permit and passes the gates
    /// again. Returns the run's id.
    pub(crate) fn repo_size_start(self: &Arc<Self>, id: String, trigger: Trigger, by: String, meta: RunMeta) -> String {
        let part = self.jobs.join_with(jobs::REPO_SIZE, trigger.clone(), &id, now_ms(), meta);
        let run_id = part.id().to_string();
        let core = self.clone();
        tokio::spawn(async move {
            let permit = core.repo_size.permits.clone().acquire_owned().await;
            let key = part.id().to_string();
            let out = core.governed(&key, jobs::REPO_SIZE, core.repo_size_measure(&id, &trigger, &by, &part)).await;
            drop(permit);
            // The record first, then the cluster free: whoever sees it free sees the run ended.
            part.end(out);
            core.repo_size.end(&id);
        });
        run_id
    }

    /// The gates of a start, asked again once the run holds the permit — a queued run may have
    /// waited long — before any request. `Some`: the run ends there, nothing asked.
    fn repo_size_gate(&self, id: &str) -> Option<Outcome> {
        use crate::collection::{off_text, Switch};
        if self.volume_stopped() {
            return Some(Outcome::skipped("the emergency stop is on: nothing measured"));
        }
        let coll = self.collection_for(id);
        if !coll.on(Switch::Snapshots) {
            return Some(Outcome::skipped(format!("{id}: {}", off_text(Switch::Snapshots))));
        }
        if let Some(why) = coll.heavy_closed_why(self.repo_size_local()) {
            return Some(Outcome::deferred(format!("{id} waits for its heavy-job hours: {why}; press Measure again when they open"), Some(0)));
        }
        if self.volume_unreachable(id) {
            return Some(Outcome::deferred(format!("{id} is not answering: press Measure again when it is back"), Some(0)));
        }
        if let Some(b) = self.cluster_busy(id) {
            return Some(Outcome::deferred(format!("{id} is busy: {}; press Measure again when it eases", b.reason), Some(0)));
        }
        None
    }

    /// Why the run must stop now, if it must: before every request.
    fn repo_size_halt(&self, id: &str, part: &jobs::Run, began: u64) -> Option<Stop> {
        use crate::collection::Switch;
        if self.volume_stopped() {
            return Some(Stop::Halt("the emergency stop came on".into()));
        }
        if let Some(by) = part.cancel_asked() {
            return Some(Stop::Cancelled(by));
        }
        let coll = self.collection_for(id);
        if !coll.on(Switch::Snapshots) {
            return Some(Stop::Halt("the cluster's Snapshots switch was turned off".into()));
        }
        if let Some(why) = coll.heavy_closed_why(self.repo_size_local()) {
            return Some(Stop::Halt(format!("its heavy-job hours closed ({why}); Measure again goes on when they open")));
        }
        if self.volume_unreachable(id) {
            return Some(Stop::Halt("the cluster stopped answering; Measure again goes on when it is back".into()));
        }
        let limit = self.repo_size.run_limit_ms.load(Ordering::Relaxed);
        if now_ms().saturating_sub(began) > limit {
            return Some(Stop::Halt(format!("the run's time limit ({}) came; Measure again goes on", limit_words(limit))));
        }
        if let Some(b) = self.cluster_busy(id) {
            return Some(Stop::Busy(b.reason));
        }
        None
    }

    async fn repo_size_get(self: &Arc<Self>, id: &str, path: String, timeout_ms: u64) -> Result<Value, Fail> {
        let res = self.es_req(EsRequest {
            cluster_id: id.to_string(), method: "GET".into(), path, timeout_ms: Some(timeout_ms),
            origin: Some(rs::ORIGIN.into()), class: crate::gate::Class::Background, ..Default::default()
        }).await;
        if res.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(res.get("json").cloned().unwrap_or(Value::Null));
        }
        Err(Fail { why: rs::failure_reason(&res), kind: rs::fail_kind(&res) })
    }

    /// The measurement of one cluster: the gates again, the repositories, each listing, then the
    /// snapshots not yet measured, one at a time; then the figure. The files are written as it goes.
    async fn repo_size_measure(self: &Arc<Self>, id: &str, trigger: &Trigger, by: &str, part: &jobs::Run) -> Outcome {
        let Some(store) = &self.repo_size.store else { return Outcome::skipped("no data directory") };
        if let Some(ended) = self.repo_size_gate(id) {
            return ended;
        }
        // A file that cannot be read is left as it is: never replaced by what this run alone saw.
        let mut f = match self.repo_size_read(store, id) {
            Ok(f) => f,
            Err(e) => return Outcome::failed(format!("the stored repository sizes could not be read ({e}); nothing asked, the file left as it is"), Some(0)),
        };
        // The per-shard sizes, read off the async threads. A book that cannot be read (or is
        // larger than a run may keep) is asked anew: the snapshots it held are asked again for
        // them (nothing is lost that a Measure cannot ask again).
        let (st, cid) = (store.clone(), id.to_string());
        let read = tokio::task::spawn_blocking(move || st.read_book(&cid)).await.unwrap_or_else(|e| Err(e.to_string()));
        let mut book = read.unwrap_or_else(|e| {
            tracing::warn!(cluster = %id, error = %e, "repository sizes: the per-shard file could not be read; the snapshots are asked again for it");
            ShardBook::default()
        });
        // Only what the file says is measured per shard; what it says and the book has not is asked again.
        book.retain_listed(&f);
        for (rn, r) in f.repos.iter_mut() {
            for (sn, s) in r.snapshots.iter_mut() {
                if s.per_shard && book.get(rn, sn).is_none() {
                    s.per_shard = false;
                }
            }
        }
        self.repo_size.begin(id);
        let began = now_ms();
        f.url = self.repo_size_url(id);
        f.book_full = false;
        let mut summary = RunSummary { started_at: began as i64, trigger: trigger.text(), ..Default::default() };
        // The repositories.
        let repos = match self.repo_size_get(id, crate::fleet::catalogue::REPOS_PATH.into(), rs::LIST_TIMEOUT_MS).await
            .and_then(|v| rs::parse_repos(&v).map_err(Fail::answer))
        {
            Ok(r) => r,
            Err(fail) => {
                let why = format!("the repositories could not be read: {}", fail.why);
                summary.ended_at = now_ms() as i64;
                summary.error = Some(why.clone());
                f.last_run = Some(summary);
                // Failed (or deferred) either way; a file not written is said in the log.
                let _ = save_off(store, id, &f, book).await;
                if fail.kind == rs::FailKind::Busy {
                    return Outcome::deferred(format!("{id} is busy: it answered {}; press Measure again when it eases", fail.why), Some(0));
                }
                return Outcome::failed(why, Some(0));
            }
        };
        let mut stop: Option<Stop> = None;
        // Requests in a row the cluster refused or failed.
        let mut fails = 0u32;
        // Repositories no longer registered are gone from the file; the rest take what the
        // registration says now.
        f.repos.retain(|name, _| repos.iter().any(|r| r.name == *name));
        for reg in &repos {
            let r = f.repos.entry(reg.name.clone()).or_default();
            r.kind = reg.kind.clone();
            r.where_ = reg.where_.clone();
            r.via = reg.via.clone();
            r.readonly = reg.readonly;
        }
        // One registered at the same place as another holds the other's snapshots: not listed,
        // not asked; its figure is the other's (`size_of`).
        let twice = rs::same_place_of(&f.repos);
        for name in twice.keys() {
            if let Some(r) = f.repos.get_mut(name) {
                (r.snapshots, r.deleted, r.in_progress, r.error) = (Default::default(), vec![], 0, None);
            }
        }
        // Each listing.
        let (mut pruned, mut reached) = (0usize, 0usize);
        let listed: Vec<&rs::Registered> = repos.iter().filter(|r| !twice.contains_key(&r.name)).collect();
        for reg in &listed {
            if let Some(s) = self.repo_size_halt(id, part, began) {
                stop = Some(s);
                break;
            }
            reached += 1;
            let res = self.repo_size_get(id, rs::listing_path(&reg.name), rs::LIST_TIMEOUT_MS).await.and_then(|v| rs::parse_listing(&v).map_err(Fail::answer));
            let r = f.repos.entry(reg.name.clone()).or_default();
            match res {
                Ok(rows) => {
                    fails = 0;
                    pruned += rs::apply_listing(r, &rows, &book, &reg.name);
                }
                Err(fail) => {
                    r.error = Some(fail.why.clone());
                    stop = fail.stop(&mut fails);
                    if stop.is_some() {
                        break;
                    }
                }
            }
        }
        // The ones the run stopped before were not listed this time: their snapshots are those of
        // the run before, and the figure says so.
        for reg in listed.iter().skip(reached) {
            f.repos.entry(reg.name.clone()).or_default().error = Some("not listed: the Measure stopped before it".into());
        }
        book.retain_listed(&f);
        f.measured_at = Some(now_ms() as i64);
        // What a save could not write before the last: said in the note (`Saved`).
        let mut saved = Saved::default();
        let (b, res) = save_off(store, id, &f, book).await;
        book = b;
        saved.earlier(res);
        // The snapshots not yet measured, newest first, at most the cap.
        let cap = self.repo_size.cap.load(Ordering::Relaxed);
        let pace = self.repo_size.pace_ms.load(Ordering::Relaxed);
        let todo = if stop.is_none() { rs::plan(&f, cap) } else { vec![] };
        let (mut asked, mut measured) = (0u64, 0u64);
        for (i, (repo, snap)) in todo.iter().enumerate() {
            if i > 0 && pace > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(pace)).await;
            }
            if let Some(s) = self.repo_size_halt(id, part, began) {
                stop = Some(s);
                break;
            }
            asked += 1;
            let res = self.repo_size_get(id, rs::status_path(repo, snap), rs::STATUS_TIMEOUT_MS).await;
            let at = now_ms() as i64;
            let Some(s) = f.repos.get_mut(repo).and_then(|r| r.snapshots.get_mut(snap)) else { continue };
            match res.and_then(|v| rs::parse_status(&v).map(|sizes| (sizes, rs::parse_shards(&v), rs::parse_start_ms(&v))).map_err(Fail::answer)) {
                Ok(((inc, total), shards, start_ms)) => {
                    // Past the bound the run stops counting: this snapshot stays unmeasured.
                    if let Some(x) = shards.as_ref().filter(|x| !book.fits(repo, snap, x.figs.len())) {
                        tracing::warn!(cluster = %id, figures = book.figures(), more = x.figs.len(), "repository sizes: the per-shard bound is reached; the run stops counting");
                        f.book_full = true;
                        stop = Some(Stop::Halt(format!("the per-shard sizes reached ElasticPro's limit for one cluster ({} shard figures); the figure is \"at least\"", rs::MAX_BOOK_FIGS)));
                        break;
                    }
                    s.incremental = Some(inc);
                    s.total = Some(total);
                    s.start_ms = start_ms;
                    s.measured_at = Some(at);
                    s.error = None;
                    s.no_shards = shards.is_none();
                    s.per_shard = shards.is_some();
                    s.unfinished = shards.as_ref().map_or(0, |x| x.unfinished);
                    match &shards {
                        Some(x) => book.put(repo, snap, &x.figs),
                        None => book.remove(repo, snap),
                    }
                    measured += 1;
                    fails = 0;
                }
                Err(fail) => {
                    // Busy: not this snapshot's fault, it is asked again unmarked.
                    if fail.kind != rs::FailKind::Busy {
                        s.error = Some(fail.why.clone());
                    }
                    stop = fail.stop(&mut fails);
                    if stop.is_some() {
                        break;
                    }
                }
            }
            if (asked as usize).is_multiple_of(rs::SAVE_EVERY) {
                let (b, res) = save_off(store, id, &f, book).await;
                book = b;
                saved.earlier(res);
                part.records(measured);
            }
        }
        let unlisted = f.unlisted();
        let c = f.counts();
        summary.ended_at = now_ms() as i64;
        summary.asked = asked;
        summary.measured = measured;
        summary.of = c.of;
        summary.counted = c.counted;
        summary.failed = c.failed;
        summary.more = c.more;
        summary.in_progress = c.in_progress;
        summary.unlisted = unlisted.clone();
        summary.stopped = match &stop {
            Some(Stop::Cancelled(by)) => Some(format!("cancelled by {by}")),
            Some(Stop::Busy(why)) => Some(format!("the cluster is busy: {why}")),
            Some(Stop::Halt(why)) | Some(Stop::Failed(why)) => Some(why.clone()),
            None if !unlisted.is_empty() => Some(format!("not listed: {}; Measure again lists them", unlisted.join(", "))),
            None if c.more > 0 => Some(format!("at most {cap} snapshots are measured a run")),
            None => None,
        };
        // The figure, worked out once here (off the async threads) and kept: the pages and the
        // scraper only show it.
        let (fc, ended, who) = (f.clone(), summary.ended_at, by.to_string());
        let (size, back) = match tokio::task::spawn_blocking(move || (rs::size_of(&fc, &book, ended, Some(who)), book)).await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(cluster = %id, error = %e, "repository sizes: the figure could not be worked out");
                summary.error = Some("the figure could not be worked out; Measure again".into());
                f.last_run = Some(summary);
                f.size = None;
                let _ = store.write(id, &f);
                return Outcome::failed("the figure could not be worked out; Measure again", Some(measured));
            }
        };
        f.size = Some(size);
        let mut text = rs::note(&c, summary.unlisted.len());
        f.last_run = Some(summary);
        let (_, res) = save_off(store, id, &f, back).await;
        let (kept, notes) = saved.last(res);
        for n in notes {
            text.push_str(&format!(" · {n}"));
        }
        tracing::info!(cluster = %id, asked, measured, pruned, of = c.of, counted = c.counted, "repository sizes: measured");
        let records = Some(measured);
        if let Err(why) = kept {
            return not_kept(&why, records).with_note(Some(text));
        }
        let out = match stop {
            Some(Stop::Cancelled(by)) => Outcome::cancelled(&by, records),
            Some(Stop::Busy(why)) => Outcome::deferred(format!("{id} is busy: {why}; press Measure again when it eases"), records),
            Some(Stop::Halt(why)) => Outcome::deferred(why, records),
            Some(Stop::Failed(why)) => Outcome::failed(why, records),
            None if !unlisted.is_empty() => Outcome::failed(format!("{} could not be listed ({}); Measure again lists them",
                if unlisted.len() == 1 { "1 repository".to_string() } else { format!("{} repositories", unlisted.len()) }, unlisted.join(", ")), records),
            None => Outcome::completed(records),
        };
        out.with_note(Some(text))
    }

    /// Tests: a smaller cap and pace than the product's.
    #[doc(hidden)]
    pub fn repo_size_tune(&self, cap: usize, pace_ms: u64) {
        self.repo_size.cap.store(cap, Ordering::Relaxed);
        self.repo_size.pace_ms.store(pace_ms, Ordering::Relaxed);
    }

    /// Tests: a run's time limit.
    #[doc(hidden)]
    pub fn repo_size_run_limit_for_tests(&self, ms: u64) {
        self.repo_size.run_limit_ms.store(ms, Ordering::Relaxed);
    }

    /// Tests: the server local time the gates and the halt read (`None`: the clock).
    #[doc(hidden)]
    pub fn repo_size_clock_for_tests(&self, at: Option<NaiveDateTime>) {
        *self.repo_size.clock.lock() = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(file: Option<&str>, book: Option<&str>) -> SaveRes {
        SaveRes { file: file.map_or(Ok(()), |e| Err(e.to_string())), book: book.map_or(Ok(()), |e| Err(e.to_string())) }
    }

    /// 0.3.108: only the last save's sizes file decides Failed; an earlier failure the last save
    /// wrote over, and a book the last save could not write, are notes.
    #[test]
    fn only_the_last_sizes_file_fails_a_run() {
        let mut s = Saved::default();
        s.earlier(res(Some("file A"), None));
        s.earlier(res(Some("file B"), Some("book A")));
        let (kept, notes) = s.last(res(None, None));
        assert!(kept.is_ok());
        assert_eq!(notes, vec!["an earlier save: file A (the last save wrote it)", "an earlier save: book A (the last save wrote it)"]);

        let mut s = Saved::default();
        s.earlier(res(None, Some("book A")));
        let (kept, notes) = s.last(res(None, Some("book B")));
        assert!(kept.is_ok(), "a book not written is not a failed run");
        assert_eq!(notes, vec!["book B: the figure is kept; the next Measure asks those snapshots again"]);

        let mut s = Saved::default();
        s.earlier(res(Some("file A"), None));
        let (kept, notes) = s.last(res(Some("file B"), None));
        assert_eq!(kept, Err("file B".to_string()), "the last sizes file not written: failed");
        assert!(notes.is_empty(), "{notes:?}");
    }
}
