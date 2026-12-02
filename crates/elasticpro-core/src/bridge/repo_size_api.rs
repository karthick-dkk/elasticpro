//! The core's side of the repository sizes (`repo_size`, docs/JOBS.md `repo.size`): the
//! measurement of one cluster, the timer that runs it every `EVERY_DAYS` days per cluster, and
//! the messages `REPO_SIZE_GET` / `REPO_SIZE_RUN`.
//!
//! Only reads (`GET`), so no write gate; but it is unattended load, so it obeys everything the
//! other collections obey: the emergency stop, the job's pause, the cluster's Snapshots switch
//! and heavy-job hours (Edit cluster › Collection), a busy cluster (deferred, then its quietest
//! hour), and the job's lane (docs/JOBS.md "Governor"). One cluster at a time, one `_status` at
//! a time, paced, at most `cap` a run, and a time limit.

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
    Halt(String),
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
            let f = store.read(&id);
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
        json!({
            "ok": true, "clusterId": id, "everyDays": rs::EVERY_DAYS, "capPerRun": self.repo_size.cap.load(Ordering::Relaxed),
            "measuredAt": f.measured_at, "lastScheduledDay": f.last_scheduled_day, "lastRun": f.last_run,
            "running": self.repo_size.running(id), "nextDueAt": next, "nextWhy": why,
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
        let mut at = rs::next_due(vsched::local_now(), planned, last);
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
        if let Some(d) = self.repo_size.last_day.lock().get(id) {
            return *d;
        }
        let d = store.read(id).last_day();
        self.repo_size.last_day.lock().insert(id.to_string(), d);
        d
    }

    /// Whether a run of `id` may start now; the refusal a person is answered with when not.
    /// `person`: a person asked (the once-a-minute limit applies, and is then taken).
    fn repo_size_may_start(&self, id: &str, person: bool) -> Result<(), Value> {
        if self.volume_stopped() {
            return Err(bad("stopped", "the emergency stop is on: nothing is measured until it is over"));
        }
        let coll = self.collection_for(id);
        if !coll.on(crate::collection::Switch::Snapshots) {
            return Err(bad("switched_off", crate::collection::off_text(crate::collection::Switch::Snapshots)));
        }
        if let Some(why) = coll.heavy_closed_why(vsched::local_now()) {
            return Err(bad("not_now", format!("not now — {why}")));
        }
        if self.volume_unreachable(id) {
            return Err(bad("unreachable", "the cluster is not answering; measure again when it is back"));
        }
        let now = now_ms();
        let mut runs = self.repo_size.runs.lock();
        let r = runs.entry(id.to_string()).or_default();
        if r.running {
            return Err(json!({ "ok": false, "kind": "already_running", "message": "this cluster is being measured now", "running": true }));
        }
        if person {
            if let Some(at) = r.asked_at.filter(|at| now.saturating_sub(*at) < rs::RUN_EVERY_MS) {
                let wait = rs::RUN_EVERY_MS - now.saturating_sub(at);
                return Err(json!({ "ok": false, "kind": "rate_limited", "retryAfterMs": wait,
                                   "message": format!("measured a moment ago: once a minute per cluster (again in {} s)", wait.div_ceil(1000)) }));
            }
            r.asked_at = Some(now);
        }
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
        if self.repo_size.ticking.swap(true, Ordering::SeqCst) {
            return vec![];
        }
        let members = self.spread_members();
        let mut specs = self.all_specs();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        let local_day = vsched::day_key(local.date());
        let now = now_ms() as i64;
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
            if self.repo_size.running(&id) || self.volume_unreachable(&id) || self.report_cluster_red(&id) {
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
                if e.1 >= rs::TICK_TRIES || (e.1 > 0 && now - e.2 < rs::RETRY_WAIT_MS) {
                    continue;
                }
                e.1 += 1;
                e.2 = now;
            }
            self.repo_size.quiet.lock().remove(&id);
            self.repo_size_start(id.clone(), Trigger::Timer, RunMeta::default(), Some(local_day.clone()));
            started.push(id);
        }
        self.repo_size.ticking.store(false, Ordering::SeqCst);
        started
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
    /// clusters started while some still go). `scheduled`: the timer's run, for this local day —
    /// the day the next one is counted from. Returns the run's id.
    pub(crate) fn repo_size_start(self: &Arc<Self>, id: String, trigger: Trigger, meta: RunMeta, scheduled: Option<String>) -> String {
        self.repo_size.runs.lock().entry(id.clone()).or_default().running = true;
        let part = self.jobs.join_with(jobs::REPO_SIZE, trigger.clone(), &id, now_ms(), meta);
        let run_id = part.id().to_string();
        let core = self.clone();
        tokio::spawn(async move {
            let permit = core.repo_size.permits.clone().acquire_owned().await;
            let key = part.id().to_string();
            let out = core.governed(&key, jobs::REPO_SIZE, core.repo_size_measure(&id, &trigger, &part, scheduled)).await;
            drop(permit);
            if let Some(r) = core.repo_size.runs.lock().get_mut(&id) {
                r.running = false;
            }
            if matches!(out.status, jobs::RunStatus::Deferred) && out.error.as_deref().is_some_and(|e| e.contains(" is busy: ")) {
                core.jobs.mark_waiting(jobs::REPO_SIZE, &id, part.id());
            }
            part.end(out);
        });
        run_id
    }

    /// Why the run must stop now, if it must.
    fn repo_size_halt(&self, id: &str, part: &jobs::Run, began: u64) -> Option<Stop> {
        if self.volume_stopped() {
            return Some(Stop::Halt("the emergency stop came on".into()));
        }
        if let Some(by) = part.cancel_asked() {
            return Some(Stop::Cancelled(by));
        }
        if now_ms().saturating_sub(began) > rs::RUN_LIMIT_MS {
            return Some(Stop::Halt(format!("the run's time limit ({} min) came", rs::RUN_LIMIT_MS / 60_000)));
        }
        if let Some(b) = self.cluster_busy(id) {
            return Some(Stop::Busy(b.reason));
        }
        None
    }

    async fn repo_size_get(self: &Arc<Self>, id: &str, path: String, timeout_ms: u64) -> Result<Value, (Option<u64>, String)> {
        let res = self.es_req(EsRequest {
            cluster_id: id.to_string(), method: "GET".into(), path, timeout_ms: Some(timeout_ms),
            origin: Some(rs::ORIGIN.into()), class: crate::gate::Class::Background, ..Default::default()
        }).await;
        if res.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(res.get("json").cloned().unwrap_or(Value::Null));
        }
        let status = res.get("status").and_then(Value::as_u64);
        Err((status, rs::failure_reason(&res)))
    }

    /// The measurement of one cluster: the repositories, each listing, then the snapshots not yet
    /// measured, one at a time. The file is written as it goes.
    async fn repo_size_measure(self: &Arc<Self>, id: &str, trigger: &Trigger, part: &jobs::Run, scheduled: Option<String>) -> Outcome {
        let Some(store) = &self.repo_size.store else { return Outcome::skipped("no data directory") };
        let began = now_ms();
        let mut f = store.read(id);
        let mut summary = RunSummary { started_at: began as i64, trigger: trigger.text(), ..Default::default() };
        let save = |f: &ClusterFile| {
            if let Err(e) = store.write(id, f) {
                tracing::warn!(cluster = %id, error = %e, "repository sizes: the file could not be written");
            }
        };
        // The repositories.
        let repos = match self.repo_size_get(id, crate::fleet::catalogue::REPOS_PATH.into(), rs::LIST_TIMEOUT_MS).await
            .and_then(|v| rs::parse_repos(&v).map_err(|e| (None, e)))
        {
            Ok(r) => r,
            Err((status, why)) => {
                let why = format!("the repositories could not be read: {why}");
                summary.ended_at = now_ms() as i64;
                summary.error = Some(why.clone());
                f.last_run = Some(summary);
                save(&f);
                if status == Some(429) {
                    return Outcome::deferred(format!("{id} is busy: it answered 429 Too Many Requests; tried again when it eases"), Some(0));
                }
                return Outcome::failed(why, Some(0));
            }
        };
        // Each listing; repositories no longer registered are gone from the file.
        f.repos.retain(|name, _| repos.iter().any(|(n, _, _)| n == name));
        let mut pruned = 0usize;
        for (name, kind, w) in &repos {
            let r = f.repos.entry(name.clone()).or_insert_with(Repo::default);
            r.kind = kind.clone();
            r.where_ = w.clone();
            match self.repo_size_get(id, rs::listing_path(name), rs::LIST_TIMEOUT_MS).await.and_then(|v| rs::parse_listing(&v).map_err(|e| (None, e))) {
                Ok(rows) => pruned += rs::apply_listing(r, &rows),
                Err((_, why)) => r.error = Some(why),
            }
        }
        f.measured_at = Some(now_ms() as i64);
        if let Some(day) = scheduled {
            f.last_scheduled_day = Some(day);
            self.repo_size.last_day.lock().insert(id.to_string(), f.last_day());
        }
        save(&f);
        // The snapshots not yet measured, newest first, at most the cap.
        let cap = self.repo_size.cap.load(Ordering::Relaxed);
        let pace = self.repo_size.pace_ms.load(Ordering::Relaxed);
        let todo = rs::plan(&f, cap);
        let mut stop: Option<Stop> = None;
        let (mut asked, mut measured) = (0u64, 0u64);
        for (i, (repo, snap)) in todo.iter().enumerate() {
            if let Some(s) = self.repo_size_halt(id, part, began) {
                stop = Some(s);
                break;
            }
            if i > 0 && pace > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(pace)).await;
            }
            asked += 1;
            let res = self.repo_size_get(id, rs::status_path(repo, snap), rs::STATUS_TIMEOUT_MS).await;
            let at = now_ms() as i64;
            let Some(s) = f.repos.get_mut(repo).and_then(|r| r.snapshots.get_mut(snap)) else { continue };
            match res.and_then(|v| rs::parse_status(&v).map_err(|e| (None, e))) {
                Ok((inc, total)) => {
                    s.incremental = Some(inc);
                    s.total = Some(total);
                    s.measured_at = Some(at);
                    s.error = None;
                    measured += 1;
                }
                Err((Some(429), _)) => {
                    stop = Some(Stop::Busy("it answered 429 Too Many Requests".into()));
                    break;
                }
                Err((_, why)) => s.error = Some(why),
            }
            if (asked as usize).is_multiple_of(rs::SAVE_EVERY) {
                save(&f);
                part.records(measured);
            }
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
            Some(Stop::Halt(why)) => Some(why.clone()),
            None if c.more > 0 => Some(format!("at most {cap} snapshots are measured a run")),
            None => None,
        };
        let text = rs::note(&c, summary.unlisted.len());
        f.last_run = Some(summary);
        save(&f);
        tracing::info!(cluster = %id, asked, measured, pruned, of = c.of, counted = c.counted, "repository sizes: measured");
        let records = Some(measured);
        match stop {
            Some(Stop::Cancelled(by)) => Outcome::cancelled(&by, records).with_note(Some(text)),
            Some(Stop::Busy(why)) => Outcome::deferred(format!("{id} is busy: {why}; tried again when it eases"), records).with_note(Some(text)),
            Some(Stop::Halt(why)) => Outcome::deferred(why, records).with_note(Some(text)),
            None => Outcome::completed(records).with_note(Some(text)),
        }
    }

    /// Tests: a smaller cap and pace than the product's.
    #[doc(hidden)]
    pub fn repo_size_tune(&self, cap: usize, pace_ms: u64) {
        self.repo_size.cap.store(cap, Ordering::Relaxed);
        self.repo_size.pace_ms.store(pace_ms, Ordering::Relaxed);
    }
}
