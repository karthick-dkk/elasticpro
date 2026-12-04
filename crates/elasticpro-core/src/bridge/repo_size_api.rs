//! The core's side of the repository sizes (`repo_size`, docs/JOBS.md `repo.size`): the
//! measurement of one cluster, the timer that runs it every `EVERY_DAYS` days per cluster, and
//! the messages `REPO_SIZE_GET` / `REPO_SIZE_RUN`.
//!
//! Only reads (`GET`), so no write gate; but it is unattended load, so it obeys everything the
//! other collections obey: the emergency stop, the job's pause, the cluster's Snapshots switch
//! and heavy-job hours (Edit cluster › Collection), a busy cluster (deferred, then its quietest
//! hour), and the job's lane (docs/JOBS.md "Governor"). One cluster at a time, one `_status` at
//! a time, paced, at most `cap` a run, and a time limit.
//!
//! A run started while another cluster is measured is *queued*; once it holds the permit every
//! gate is asked again before its first request. While it measures, the emergency stop, the
//! switch, the heavy-job hours closing, the cluster going away, a busy cluster, a cancel, the
//! time limit, or `FAIL_STOP` failures in a row end it. Only a run that finished (or stopped at
//! the cap) is the timer's run of the day; one cut short leaves the cluster due.

use super::{Caller, Core};
use crate::fleet::now_ms;
use crate::http::EsRequest;
use crate::jobs::{self, Outcome, RunMeta, Trigger};
use crate::repo_size::{self as rs, ClusterFile, Repo, RunSummary};
use crate::volume::schedule as vsched;
use chrono::NaiveDateTime;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

fn bad(kind: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "kind": kind, "message": message.into() })
}

/// Why a measurement stopped before it asked everything.
enum Stop {
    Cancelled(String),
    Busy(String),
    /// The stop, the switch, the hours, the cluster gone (`End::Wait`), or the time limit
    /// (`End::Spent`).
    Halt(String, End),
    /// `FAIL_STOP` requests in a row refused or failed.
    Failed(String),
}

/// How a run ended, for the timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// Finished, or stopped at the cap: the timer's run of the day.
    Done,
    /// Cut short by a busy cluster: its try is given back; tried again when it eases.
    Busy,
    /// Cut short by something that passes (the stop, the hours, the switch, the cluster gone):
    /// its try is given back.
    Wait,
    /// Cut short and it counts as a try (cancelled, the time limit, failures): the timer tries
    /// again `RETRY_WAIT_MS` later, at most `TICK_TRIES` a day.
    Spent,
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
                    "the cluster refused or failed {fails} requests in a row (the last: {}); the rest is asked by a later run", self.why)))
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

    /// `REPO_SIZE_GET {clusterId}` (user) and `REPO_SIZE_RUN {clusterId}` (user, ≤ 1/min/cluster),
    /// on the clusters the caller sees.
    pub(crate) async fn repo_size_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let id = msg.get("clusterId").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if id.is_empty() {
            return bad("bad_request", "clusterId is required");
        }
        if !self.fleet_visible(caller).contains(&id) {
            return bad("forbidden", "that is not a cluster you can see");
        }
        let Some(store) = &self.repo_size.store else {
            return bad("not_configured", "no data directory: repository sizes are kept only on a hosted server");
        };
        if t == "REPO_SIZE_GET" {
            let f = match self.repo_size_read(store, &id) {
                Ok(f) => f,
                Err(e) => return bad("unreadable", format!("the stored repository sizes could not be read ({e}); they are left as they are and a run measures nothing until the file is readable or removed")),
            };
            if msg.get("statusOnly").and_then(Value::as_bool) == Some(true) {
                let (running, queued) = self.repo_size.status(&id);
                return json!({ "ok": true, "clusterId": id, "running": running, "queued": queued,
                               "measuredAt": f.measured_at, "lastRun": f.last_run });
            }
            return self.repo_size_view(&id, f);
        }
        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
        match self.repo_size_may_start(&id, true) {
            Err(v) => v,
            Ok(()) => {
                let run_id = self.repo_size_start(id.clone(), Trigger::manual(&by), RunMeta::default(), None);
                tracing::info!(target: "audit", user = %by, cluster = %id, run = %run_id, "repository sizes: measure now");
                json!({ "ok": true, "started": true, "clusterId": id, "runId": run_id })
            }
        }
    }

    /// The file as the pages read it, with whether a run is going and when the timer runs next.
    fn repo_size_view(&self, id: &str, f: ClusterFile) -> Value {
        let c = f.counts();
        let (next, why) = self.repo_size_next(id, f.last_day());
        let (running, queued) = self.repo_size.status(id);
        json!({
            "ok": true, "clusterId": id, "everyDays": rs::EVERY_DAYS, "capPerRun": self.repo_size.cap.load(Ordering::Relaxed),
            "measuredAt": f.measured_at, "lastScheduledDay": f.last_scheduled_day, "lastRun": f.last_run,
            "running": running, "queued": queued, "nextDueAt": next, "nextWhy": why,
            "counts": { "of": c.of, "counted": c.counted, "failed": c.failed, "more": c.more, "inProgress": c.in_progress },
            "unlisted": f.unlisted(), "repos": f.repos,
        })
    }

    /// When the timer next measures `id` (epoch ms), or why it does not.
    fn repo_size_next(&self, id: &str, last: Option<chrono::NaiveDate>) -> (Option<i64>, Option<String>) {
        if !self.edition().schedules() {
            return (None, Some("the background measurement runs only on a hosted server".into()));
        }
        if let Some(h) = self.jobs.held(jobs::REPO_SIZE) {
            return (None, Some(format!("not scheduled: {}", h.text())));
        }
        let coll = self.collection_for(id);
        if !coll.on(crate::collection::Switch::Snapshots) {
            return (None, Some(crate::collection::off_text(crate::collection::Switch::Snapshots)));
        }
        let planned = crate::jobs::spread::scheduled_at(&self.spread_members(), id, rs::at_time(), rs::WINDOW_MS);
        let mut at = rs::next_due(self.repo_size_local(), planned, last);
        if let Some(h) = coll.heavy_hours {
            at = h.next_open(at);
        }
        (vsched::local_to_ms(at), None)
    }

    /// The earliest next run of any cluster, for the Jobs page.
    pub(crate) fn repo_size_next_any(&self) -> (Option<i64>, Option<String>) {
        let Some(store) = &self.repo_size.store else { return (None, Some("no data directory".into())) };
        let ids: Vec<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        if ids.is_empty() {
            return (None, Some("no cluster to measure".into()));
        }
        let mut best: Option<i64> = None;
        let mut why = None;
        for id in ids {
            let last = self.repo_size_last_day(store, &id);
            match self.repo_size_next(&id, last) {
                (Some(t), _) => best = Some(best.map_or(t, |b| b.min(t))),
                (None, w) => why = why.or(w),
            }
        }
        match best {
            Some(t) => (Some(t), None),
            None => (None, why),
        }
    }

    fn repo_size_last_day(&self, store: &rs::Store, id: &str) -> Option<chrono::NaiveDate> {
        let url = self.repo_size_url(id);
        if let Some((u, d)) = self.repo_size.last_day.lock().get(id) {
            if *u == url {
                return *d;
            }
        }
        // Unreadable: due (the run then says why it cannot measure).
        let d = self.repo_size_read(store, id).ok().and_then(|f| f.last_day());
        self.repo_size.last_day.lock().insert(id.to_string(), (url, d));
        d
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
    /// both start it. `person`: a person asked (the once-a-minute limit applies, and is then
    /// taken).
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

    /// `JOB_RUN repo.size {clusterIds?}`: each cluster named (every one the caller sees when none
    /// is), now; one already being measured is left be.
    pub(crate) async fn repo_size_run_now(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>, trigger: Trigger, meta: RunMeta) -> Value {
        if self.repo_size.store.is_none() {
            return bad("not_configured", "no data directory: repository sizes are kept only on a hosted server");
        }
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
                    run_id.get_or_insert(self.repo_size_start(id.clone(), trigger.clone(), meta.clone(), None));
                    started.push(id);
                }
                Err(v) if v["kind"] == "already_running" => already.push(id),
                Err(v) => skipped.push(json!({ "clusterId": id, "reason": v["message"] })),
            }
        }
        let run_id = run_id.or_else(|| self.jobs.running(jobs::REPO_SIZE));
        json!({ "ok": true, "started": started, "already": already, "skipped": skipped, "runId": run_id })
    }

    /* ------------------------------------------- the timer ------------------------------------------- */

    /// Hosted only; started by the bridge binary in the process that serves people.
    pub fn start_repo_size(self: &Arc<Self>) {
        if !self.edition().schedules() || self.repo_size.store.is_none() {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                core.repo_size_tick_at(vsched::local_now()).await;
            }
        });
        tracing::info!(target: "audit", "repository sizes: timer started");
    }

    /// One tick at the given server local time: each cluster due (`EVERY_DAYS` since its last
    /// scheduled run, at its place in the window from 02:00) is measured, unless something stands
    /// in the way — the same rules as the hosts collection (docs/JOBS.md "Per-cluster switches",
    /// "Busy clusters", "Quiet hours"). Returns the clusters started. Public for the tests.
    #[doc(hidden)]
    pub async fn repo_size_tick_at(self: &Arc<Self>, local: NaiveDateTime) -> Vec<String> {
        let Some(store) = &self.repo_size.store else { return vec![] };
        if self.volume_stopped() || self.jobs.held(jobs::REPO_SIZE).is_some() {
            return vec![];
        }
        // Most jobs at once (docs/JOBS.md "Governor"): no new run while as many as `mostAtOnce`
        // allows already run; the next tick tries again. A run already open takes more in.
        if !self.governor_room(jobs::REPO_SIZE) {
            return vec![];
        }
        if self.repo_size.ticking.swap(true, Ordering::SeqCst) {
            return vec![];
        }
        let members = self.spread_members();
        let mut specs = self.all_specs();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        let local_day = vsched::day_key(local.date());
        // The tick's own time (a test's ticks are minutes apart in a second), for the retry wait.
        let now = vsched::local_to_ms(local).unwrap_or(now_ms() as i64);
        let mut started = vec![];
        for spec in specs {
            let id = spec.id;
            let coll = spec.collection;
            let planned = crate::jobs::spread::scheduled_at(&members, &id, rs::at_time(), rs::WINDOW_MS);
            let last = self.repo_size_last_day(store, &id);
            let place_allowed = coll.heavy_hours.is_none_or(|h| h.contains(chrono::Timelike::hour(&planned)));
            let quiet = self.repo_size.quiet.lock().get(&id).copied();
            if quiet.is_some_and(|t| local < t) {
                continue;
            }
            let is_due = rs::due(local, planned, last, !place_allowed || quiet.is_some());
            if !is_due {
                // Measured since: a wait left from a run cut short is over.
                self.jobs.eased(jobs::REPO_SIZE, &id);
                continue;
            }
            if !coll.on(crate::collection::Switch::Snapshots) {
                self.jobs.skip_switched_off(jobs::REPO_SIZE, Trigger::Timer, &id,
                                            &crate::collection::off_text(crate::collection::Switch::Snapshots), &local_day, now_ms());
                continue;
            }
            if let Some(why) = coll.heavy_closed_why(local) {
                if !self.jobs.waiting(jobs::REPO_SIZE, &id) {
                    let opens = coll.heavy_hours.map(|h| h.next_open(local).format("%H:%M").to_string()).unwrap_or_default();
                    let b = crate::jobs::load::Busy { cluster: id.clone(), signal: "hours".into(), reason: why.clone(), since: None };
                    self.jobs.defer_with(jobs::REPO_SIZE, Trigger::Timer, &b, Some(format!("{id} waits for {opens}: {why}")), now_ms());
                }
                continue;
            }
            self.jobs.ease_signal(jobs::REPO_SIZE, &id, "hours");
            if self.repo_size.taken(&id) || self.volume_unreachable(&id) || self.report_cluster_red(&id) {
                continue;
            }
            if let Some(b) = self.cluster_busy(&id) {
                if !self.jobs.waiting(jobs::REPO_SIZE, &id) {
                    let note = self.repo_size_note_deferral(&id, &b.reason, local);
                    self.jobs.defer_with(jobs::REPO_SIZE, Trigger::Timer, &b, note, now_ms());
                }
                continue;
            }
            self.jobs.eased(jobs::REPO_SIZE, &id);
            {
                let mut tries = self.repo_size.tries.lock();
                let e = tries.entry(id.clone()).or_insert((local_day.clone(), 0, 0));
                if e.0 != local_day {
                    *e = (local_day.clone(), 0, 0);
                }
                // Spaced from the last try whatever became of it: a try given back (busy, the
                // core's own gate full) is not one more run and listing every tick.
                if e.1 >= rs::TICK_TRIES || (e.2 > 0 && now - e.2 < rs::RETRY_WAIT_MS) {
                    continue;
                }
                e.1 += 1;
                e.2 = now;
            }
            if !self.repo_size.reserve(&id) {
                self.repo_size_give_back_try(&id);
                continue;
            }
            self.repo_size.quiet.lock().remove(&id);
            self.repo_size_start(id.clone(), Trigger::Timer, RunMeta::default(), Some(local_day.clone()));
            started.push(id);
        }
        self.repo_size.ticking.store(false, Ordering::SeqCst);
        started
    }

    /// A timer run cut short by something that passes: the try it took is given back, so the
    /// cluster is tried again (when it eases, when its hours open) rather than counted.
    fn repo_size_give_back_try(&self, id: &str) {
        if let Some(e) = self.repo_size.tries.lock().get_mut(id) {
            e.1 = e.1.saturating_sub(1);
        }
    }

    /// A busy wait begins: from the second of the day the cluster moves to its quietest hour when
    /// its profile is known (docs/JOBS.md "Quiet hours"). The deferred run's words then.
    fn repo_size_note_deferral(&self, id: &str, reason: &str, local: NaiveDateTime) -> Option<String> {
        let day = vsched::day_key(local.date());
        let n = {
            let mut m = self.repo_size.deferrals.lock();
            let e = m.entry(id.to_string()).or_insert((day.clone(), 0));
            if e.0 != day {
                *e = (day, 0);
            }
            e.1 += 1;
            e.1
        };
        if n < 2 {
            return None;
        }
        let (hour, when) = self.quiet_next(id, local)?;
        self.repo_size.quiet.lock().insert(id.to_string(), when);
        Some(format!("{id} is busy: {reason}; waits for {hour:02}:00, this cluster's quietest hour"))
    }

    /* ------------------------------------------- the run ------------------------------------------- */

    /// Measure one cluster in the background, as a part of the job's run (one run for the
    /// clusters started while some still go). The caller has taken the cluster (`reserve`, or
    /// `repo_size_may_start`): it is queued until it holds the permit and passes the gates
    /// again. `scheduled`: the timer's run, for this local day — the day the next one is counted
    /// from, when it finishes. Returns the run's id.
    pub(crate) fn repo_size_start(self: &Arc<Self>, id: String, trigger: Trigger, meta: RunMeta, scheduled: Option<String>) -> String {
        let part = self.jobs.join_with(jobs::REPO_SIZE, trigger.clone(), &id, now_ms(), meta);
        let run_id = part.id().to_string();
        let core = self.clone();
        tokio::spawn(async move {
            let permit = core.repo_size.permits.clone().acquire_owned().await;
            let key = part.id().to_string();
            let timer = scheduled.is_some();
            let (mut out, end) = core.governed(&key, jobs::REPO_SIZE, core.repo_size_measure(&id, &trigger, &part, scheduled)).await;
            drop(permit);
            if timer {
                match end {
                    End::Done | End::Spent => {}
                    End::Wait => core.repo_size_give_back_try(&id),
                    End::Busy => {
                        core.repo_size_give_back_try(&id);
                        // "<id> is busy: <reason>; tried again when it eases" — the reason, for the note.
                        let err = out.error.clone().unwrap_or_default();
                        let why = err.strip_prefix(&format!("{id} is busy: ")).unwrap_or(&err).trim_end_matches("; tried again when it eases").to_string();
                        if let Some(note) = core.repo_size_note_deferral(&id, &why, core.repo_size_local()) {
                            out.error = Some(note);
                        }
                        core.jobs.mark_waiting(jobs::REPO_SIZE, &id, part.id());
                    }
                }
            }
            // The record first, then the cluster free: whoever sees it free sees the run ended.
            part.end(out);
            core.repo_size.end(&id);
        });
        run_id
    }

    /// The gates of a start, asked again once the run holds the permit — a queued run may have
    /// waited long — before any request. `Some`: the run ends there, nothing asked.
    fn repo_size_gate(&self, id: &str, timer: bool) -> Option<(Outcome, End)> {
        use crate::collection::{off_text, Switch};
        let local = self.repo_size_local();
        if self.volume_stopped() {
            return Some((Outcome::skipped("the emergency stop is on: nothing measured"), End::Wait));
        }
        if timer {
            if let Some(h) = self.jobs.held(jobs::REPO_SIZE) {
                return Some((Outcome::skipped(format!("not measured: {}", h.text())), End::Wait));
            }
        }
        let coll = self.collection_for(id);
        if !coll.on(Switch::Snapshots) {
            return Some((Outcome::skipped(format!("{id}: {}", off_text(Switch::Snapshots))), End::Wait));
        }
        if let Some(why) = coll.heavy_closed_why(local) {
            return Some((Outcome::deferred(format!("{id} waits for its heavy-job hours: {why}"), Some(0)), End::Wait));
        }
        if timer {
            if let Some(t) = self.repo_size.quiet.lock().get(id).copied().filter(|t| local < *t) {
                return Some((Outcome::deferred(format!("{id} waits for {}, its quietest hour", t.format("%H:%M")), Some(0)), End::Wait));
            }
        }
        if self.volume_unreachable(id) {
            return Some((Outcome::deferred(format!("{id} is not answering: measured when it is back"), Some(0)), End::Wait));
        }
        if timer && self.report_cluster_red(id) {
            return Some((Outcome::deferred(format!("{id} is red: measured when it is not"), Some(0)), End::Wait));
        }
        if let Some(b) = self.cluster_busy(id) {
            return Some((Outcome::deferred(format!("{id} is busy: {}; tried again when it eases", b.reason), Some(0)), End::Busy));
        }
        None
    }

    /// Why the run must stop now, if it must: before every request.
    fn repo_size_halt(&self, id: &str, part: &jobs::Run, began: u64) -> Option<Stop> {
        use crate::collection::Switch;
        if self.volume_stopped() {
            return Some(Stop::Halt("the emergency stop came on".into(), End::Wait));
        }
        if let Some(by) = part.cancel_asked() {
            return Some(Stop::Cancelled(by));
        }
        let coll = self.collection_for(id);
        if !coll.on(Switch::Snapshots) {
            return Some(Stop::Halt("the cluster's Snapshots switch was turned off".into(), End::Wait));
        }
        if let Some(why) = coll.heavy_closed_why(self.repo_size_local()) {
            return Some(Stop::Halt(format!("its heavy-job hours closed ({why}); goes on when they open"), End::Wait));
        }
        if self.volume_unreachable(id) {
            return Some(Stop::Halt("the cluster stopped answering; goes on when it is back".into(), End::Wait));
        }
        let limit = self.repo_size.run_limit_ms.load(Ordering::Relaxed);
        if now_ms().saturating_sub(began) > limit {
            return Some(Stop::Halt(format!("the run's time limit ({}) came", limit_words(limit)), End::Spent));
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
    /// snapshots not yet measured, one at a time. The file is written as it goes.
    async fn repo_size_measure(self: &Arc<Self>, id: &str, trigger: &Trigger, part: &jobs::Run, scheduled: Option<String>) -> (Outcome, End) {
        let Some(store) = &self.repo_size.store else { return (Outcome::skipped("no data directory"), End::Spent) };
        if let Some(ended) = self.repo_size_gate(id, scheduled.is_some()) {
            return ended;
        }
        // A file that cannot be read is left as it is: never replaced by what this run alone saw.
        let mut f = match self.repo_size_read(store, id) {
            Ok(f) => f,
            Err(e) => return (Outcome::failed(format!("the stored repository sizes could not be read ({e}); nothing asked, the file left as it is"), Some(0)), End::Spent),
        };
        self.repo_size.begin(id);
        let began = now_ms();
        f.url = self.repo_size_url(id);
        let mut summary = RunSummary { started_at: began as i64, trigger: trigger.text(), ..Default::default() };
        let save = |f: &ClusterFile| {
            if let Err(e) = store.write(id, f) {
                tracing::warn!(cluster = %id, error = %e, "repository sizes: the file could not be written");
            }
        };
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
                save(&f);
                if fail.kind == rs::FailKind::Busy {
                    return (Outcome::deferred(format!("{id} is busy: it answered {}; tried again when it eases", fail.why), Some(0)), End::Busy);
                }
                return (Outcome::failed(why, Some(0)), End::Spent);
            }
        };
        let mut stop: Option<Stop> = None;
        // Requests in a row the cluster refused or failed.
        let mut fails = 0u32;
        // Each listing; repositories no longer registered are gone from the file.
        f.repos.retain(|name, _| repos.iter().any(|(n, _, _)| n == name));
        let mut pruned = 0usize;
        for (name, kind, w) in &repos {
            if let Some(s) = self.repo_size_halt(id, part, began) {
                stop = Some(s);
                break;
            }
            let r = f.repos.entry(name.clone()).or_insert_with(Repo::default);
            r.kind = kind.clone();
            r.where_ = w.clone();
            match self.repo_size_get(id, rs::listing_path(name), rs::LIST_TIMEOUT_MS).await.and_then(|v| rs::parse_listing(&v).map_err(Fail::answer)) {
                Ok(rows) => {
                    fails = 0;
                    pruned += rs::apply_listing(r, &rows);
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
        f.measured_at = Some(now_ms() as i64);
        save(&f);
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
            match res.and_then(|v| rs::parse_status(&v).map(|sizes| (sizes, rs::parse_shards(&v))).map_err(Fail::answer)) {
                Ok(((inc, total), shards)) => {
                    s.incremental = Some(inc);
                    s.total = Some(total);
                    s.measured_at = Some(at);
                    s.error = None;
                    s.no_shards = shards.is_none();
                    s.shards = shards;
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
                save(&f);
                part.records(measured);
            }
        }
        // A repository whose listing could not be read was not measured: not the day's run.
        let unlisted = f.unlisted();
        let end = match &stop {
            None if !unlisted.is_empty() => End::Spent,
            None => End::Done,
            Some(Stop::Busy(_)) => End::Busy,
            Some(Stop::Halt(_, e)) => *e,
            Some(Stop::Cancelled(_)) | Some(Stop::Failed(_)) => End::Spent,
        };
        // Only a run that finished (or stopped at the cap) is the timer's run of the day.
        if let (End::Done, Some(day)) = (end, scheduled) {
            f.last_scheduled_day = Some(day);
            self.repo_size.last_day.lock().insert(id.to_string(), (f.url.clone(), f.last_day()));
        }
        let c = f.counts();
        summary.ended_at = now_ms() as i64;
        summary.asked = asked;
        summary.measured = measured;
        summary.of = c.of;
        summary.counted = c.counted;
        summary.failed = c.failed;
        summary.more = c.more;
        summary.in_progress = c.in_progress;
        summary.unlisted = f.unlisted();
        summary.stopped = match &stop {
            Some(Stop::Cancelled(by)) => Some(format!("cancelled by {by}")),
            Some(Stop::Busy(why)) => Some(format!("the cluster is busy: {why}")),
            Some(Stop::Halt(why, _)) | Some(Stop::Failed(why)) => Some(why.clone()),
            None if !unlisted.is_empty() => Some(format!("not listed: {}; tried again later", unlisted.join(", "))),
            None if c.more > 0 => Some(format!("at most {cap} snapshots are measured a run")),
            None => None,
        };
        let text = rs::note(&c, summary.unlisted.len());
        f.last_run = Some(summary);
        save(&f);
        tracing::info!(cluster = %id, asked, measured, pruned, of = c.of, counted = c.counted, ?end, "repository sizes: measured");
        let records = Some(measured);
        let out = match stop {
            Some(Stop::Cancelled(by)) => Outcome::cancelled(&by, records),
            Some(Stop::Busy(why)) => Outcome::deferred(format!("{id} is busy: {why}; tried again when it eases"), records),
            Some(Stop::Halt(why, _)) => Outcome::deferred(why, records),
            Some(Stop::Failed(why)) => Outcome::failed(why, records),
            None if !unlisted.is_empty() => Outcome::failed(format!("{} could not be listed ({}); tried again later",
                if unlisted.len() == 1 { "1 repository".to_string() } else { format!("{} repositories", unlisted.len()) }, unlisted.join(", ")), records),
            None => Outcome::completed(records),
        };
        (out.with_note(Some(text)), end)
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
