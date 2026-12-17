//! The core's half: the `REPORT_*` and `MAIL_*` messages, the workers, and the timer.
//!
//! A worker runs one job: it collects the period's missing days through the volume
//! collector (`Core::volume_collect`, origin `volume-report`), builds the file from
//! `volume::derive` (`build`), keeps it in `<data>/reports/` and mails it when asked. The
//! queue decides how many run (`jobs`); a worker that ends starts the next one.
//!
//! Collection takes the same two locks the daily run does — the cluster's run flag (one
//! collection per cluster at a time, the daily run included) and one of the two
//! collection permits — and gives them back between clusters. Both waits answer to
//! `REPORT_STOP`.

use super::build::{self, ClusterData};
use super::jobs::{FileRef, Format, Job, Kind, ReportKind, Status, Which, MAX_CONCURRENCY, MIN_CONCURRENCY};
use super::mail::{self, Auth, MailFailure, MailFile, PasswordFrom, Ready};
use super::period::{self, Period};
use super::schedule::{self as rsched, Cadence, Clock, LastSent, ReportSchedule, Retry, ScheduleFile};
use super::{xlsx, zip, MAX_DOWNLOAD_BYTES, SCHEDULE_BY, SCHEDULED_SENDS_HELD};
use crate::auth::{Caller, Edition, Role};
use crate::bridge::Core;
use crate::volume::run::CollectOpts;
use crate::volume::schedule::{self as vsched, day_key};
use crate::volume::VolumeSettings;
use chrono::NaiveDateTime;
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) fn now_ms() -> i64 {
    crate::fleet::now_ms() as i64
}

pub(super) fn bad(kind: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "kind": kind, "message": message.into() })
}

fn no_store() -> Value {
    bad("no_store", "this core keeps no files (no data directory), so it keeps no reports")
}

pub(super) fn who(caller: Option<&Caller>) -> String {
    caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into())
}

/// Portable has no accounts: its one person is the administrator.
fn is_admin(caller: Option<&Caller>) -> bool {
    caller.is_none_or(|c| c.role >= Role::Admin)
}

/// A job as the pages see it: without the desktop settings it carries, with whether a stop
/// was asked for.
pub(crate) fn job_view(j: &Job) -> Value {
    let mut v = serde_json::to_value(j).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("volume");
        o.remove("seq");
        o.remove("mailStartedAt");
        o.insert("stopping".into(), json!(j.stop_asked.is_some()));
        // Which report, always named (`report` is left out of jobs.json for volume): what
        // the health tab and the Exports list group jobs by.
        o.insert("reportKind".into(), json!(j.report.as_str()));
    }
    v
}

/// How a job ended, before it is written into the queue.
pub(super) struct JobEnd {
    pub(super) status: Status,
    pub(super) file: Option<FileRef>,
    pub(super) error: Option<String>,
    pub(super) mail_error: Option<String>,
    pub(super) warning: Option<String>,
    pub(super) stopped_by: Option<String>,
    /// It ended because of the emergency stop: the schedule tries its period again.
    pub(super) retry: bool,
    /// The mail's recipients, when it got as far as the mail.
    pub(super) recipients: usize,
}

impl JobEnd {
    pub(super) fn failed(e: impl Into<String>) -> JobEnd {
        JobEnd { status: Status::Failed, file: None, error: Some(e.into()), mail_error: None, warning: None, stopped_by: None, retry: false, recipients: 0 }
    }
    /// Failed because the emergency stop is (or came) on.
    pub(super) fn held(e: impl Into<String>) -> JobEnd {
        JobEnd { retry: true, ..JobEnd::failed(e) }
    }
    pub(super) fn stopped(by: String) -> JobEnd {
        JobEnd { status: Status::Stopped, stopped_by: Some(by), error: None, ..JobEnd::failed("") }
    }
    pub(super) fn done(file: FileRef, warning: Option<String>) -> JobEnd {
        JobEnd { status: Status::Done, file: Some(file), error: None, warning, ..JobEnd::failed("") }
    }

    /// The mailed report's last send, as this end says it went.
    fn last_sent(&self, at: i64) -> LastSent {
        let ok = self.status == Status::Done && self.mail_error.is_none();
        let error = (!ok).then(|| {
            self.error.clone().or_else(|| self.mail_error.clone())
                .or_else(|| self.stopped_by.as_ref().map(|by| format!("stopped by {by} before the mail went")))
                .unwrap_or_else(|| "not sent".into())
        });
        LastSent { at, to: self.recipients, ok, error }
    }
}

/// The cluster's run flag, held: given back when dropped, whatever way the job ends.
struct Slot<'a> {
    core: &'a Core,
    id: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(r) = self.core.volume.runs.lock().get_mut(&self.id) {
            r.running = false;
        }
    }
}

/// Every day of the period is settled in the record: nothing to ask the cluster. A day is
/// settled when its record is final, or gone from the cluster (`live: false`, never changed
/// again), or when it has no record and either comes before the oldest day the record keeps
/// or had ended before the last whole `_cat` listing (`listed_at`) — which would have given
/// it a record had it had an index. Today never is.
pub(crate) fn record_complete(store: &crate::volume::store::Store, id: &str, p: &Period, today: chrono::NaiveDate) -> bool {
    if p.to_date() >= today {
        return false;
    }
    let oldest = store.months(id).first()
        .and_then(|m| store.read_month(id, m).days.keys().next().and_then(|k| crate::volume::schedule::parse_day(k)));
    let listed = store.read_state(id).listed_at.map(vsched::utc_day);
    let kept: std::collections::HashMap<String, (bool, bool)> =
        store.days_between(id, p.from_date(), p.to_date()).into_iter().map(|d| (d.day, (d.is_final, d.live))).collect();
    p.days().iter().all(|d| match kept.get(&day_key(*d)) {
        Some((is_final, live)) => *is_final || !*live,
        None => oldest.is_some_and(|o| *d < o) || listed.is_some_and(|l| *d < l),
    })
}

impl Core {
    /// Every `REPORT_*` / `MAIL_*` message. The gate has checked the role, and that the
    /// clusters `REPORT_RUN` names are the caller's.
    pub(crate) async fn report_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        if self.reports.data_dir().is_none() || self.volume.store.is_none() {
            return no_store();
        }
        // Role core: actions go to the report worker, after the checks only the core can make;
        // reads stay here, from the files the worker writes (docs/WORKER.md).
        if self.role == crate::worker::Role::Core && crate::worker::endpoint(t).is_some() {
            if let Some(refusal) = self.report_precheck(t, msg, caller) {
                return refusal;
            }
            return self.forward_to_worker(t, msg, caller).await;
        }
        match t {
            "REPORT_RUN" => self.report_run(msg, caller).await,
            "REPORT_JOBS" => self.report_jobs(caller),
            "REPORT_STOP" => self.report_stop(msg, caller),
            "REPORT_CLEAR" => self.report_clear(caller),
            "REPORT_DOWNLOAD" => self.report_download(msg, caller),
            "REPORT_CONCURRENCY_SET" => self.report_concurrency(msg, caller),
            "MAIL_SETTINGS_GET" => self.mail_settings_get(),
            "MAIL_SETTINGS_SET" => self.mail_settings_set(msg, caller),
            "MAIL_TEST" => self.mail_test(msg, caller).await,
            "REPORT_SCHEDULE_GET" | "REPORT_SCHEDULE_SET" | "REPORT_SEND_NOW" => {
                let kind = match ReportKind::of_message(msg) {
                    Ok(k) => k,
                    Err(e) => return bad("bad_request", e),
                };
                match t {
                    "REPORT_SCHEDULE_GET" => self.report_schedule_get(kind),
                    "REPORT_SCHEDULE_SET" => self.report_schedule_set(kind, msg, caller),
                    _ => self.report_send_now(kind, msg, caller),
                }
            }
            "HOSTS_QUERY" => self.hosts_query(msg, caller).await,
            _ => bad("bad_message", format!("Unknown message type {t:?}")),
        }
    }

    /// Role core, before an action goes to the worker: what the core can refuse itself, so a
    /// refusal does not wait on (or depend on) the worker. The worker checks all of it again
    /// against the live queue.
    fn report_precheck(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Option<Value> {
        let by = who(caller);
        match t {
            "REPORT_RUN" => {
                let kind = match ReportKind::of_message(msg) {
                    Ok(k) => k,
                    Err(e) => return Some(bad("bad_request", e)),
                };
                let ids: Vec<String> = match msg.get("clusterIds").and_then(Value::as_array) {
                    Some(a) if !a.is_empty() => a.iter().filter_map(Value::as_str).map(String::from).collect(),
                    _ => return Some(bad("bad_request", "clusterIds is required: one job per cluster")),
                };
                let mut unique = ids.clone();
                unique.sort();
                unique.dedup();
                if kind == ReportKind::Hosts && unique.len() > super::hosts::MAX_RUN_CLUSTERS {
                    return Some(bad("too_many_clusters", format!("volume by host runs for at most {} clusters at a time; {} were asked for",
                                                                super::hosts::MAX_RUN_CLUSTERS, unique.len())));
                }
                let mail = msg.get("mail").and_then(Value::as_bool).unwrap_or(false);
                let n = if kind == ReportKind::Volume { unique.len() } else { 1 };
                let mut q = self.reports.snapshot();
                if let Err((k, m)) = q.room(&by, n, if mail { n } else { 0 }, now_ms()) {
                    return Some(bad(k, m));
                }
                None
            }
            "REPORT_STOP" => {
                if msg.get("all").and_then(Value::as_bool) == Some(true) {
                    return None;
                }
                match msg.get("id").and_then(Value::as_str) {
                    Some(id) if self.reports.snapshot().get(id).is_some() => None,
                    Some(id) => Some(bad("not_found", format!("no job {id:?}"))),
                    None => Some(bad("bad_request", "id or all:true is required")),
                }
            }
            "REPORT_SEND_NOW" => {
                let kind = match ReportKind::of_message(msg) {
                    Ok(k) => k,
                    Err(e) => return Some(bad("bad_request", e)),
                };
                let (e, _) = self.report_schedule_effective(kind);
                if e.to.is_empty() {
                    return Some(bad("bad_request", "no recipients: set them in this report's schedule"));
                }
                self.mail_effective().problem().map(|p| bad("not_configured", p))
            }
            _ => None,
        }
    }

    /* ---------------------------------------- the queue ---------------------------------------- */

    /// A job is shown to whoever sees every cluster it covers; one whose clusters are not known
    /// only to an administrator who sees every cluster (`jobs::may_read`, JOBS_LIST's rule too).
    fn report_visible(&self, caller: Option<&Caller>) -> impl Fn(&Job) -> bool {
        let vis = self.visible_ids(caller);
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        move |j: &Job| super::jobs::may_read(vis.as_ref(), admin, j.covered().as_deref())
    }

    /// `REPORT_RUN {clusterIds, period, format, mail}`: one job per cluster. At most
    /// `MAX_PENDING_PER_USER` of a person's jobs wait or run at once, and at most
    /// `MAX_MAILED_PER_HOUR` mailed ones are asked for an hour (`too_many_jobs`,
    /// `too_many_mails`): the whole request is refused, nothing is queued.
    async fn report_run(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let kind = match ReportKind::of_message(msg) {
            Ok(k) => k,
            Err(e) => return bad("bad_request", e),
        };
        let ids: Vec<String> = match msg.get("clusterIds").and_then(Value::as_array) {
            Some(a) if !a.is_empty() => a.iter().filter_map(Value::as_str).map(String::from).collect(),
            _ => return bad("bad_request", "clusterIds is required: one job per cluster"),
        };
        if ids.len() > 500 {
            return bad("bad_request", "at most 500 clusters at once");
        }
        if kind != ReportKind::Volume {
            return self.report_run_kind(kind, ids, msg, caller);
        }
        let today = vsched::utc_day(now_ms());
        let period = match period::parse(msg.get("period").unwrap_or(&Value::Null), today) {
            Ok(p) => p,
            Err(e) => return bad("bad_request", e),
        };
        let fmt = msg.get("format").and_then(Value::as_str).unwrap_or("xlsx");
        let Some(format) = Format::parse(fmt) else { return bad("bad_request", "format must be xlsx or csvzip") };
        let mail = msg.get("mail").and_then(Value::as_bool).unwrap_or(false);
        // Desktop has no config file: the settings come with the message, as for VOLUME_*.
        let volume = msg.get("volume").filter(|v| v.is_object() && self.edition() != Edition::Hosted).cloned();
        let visible = self.fleet_visible(caller);
        let by = who(caller);
        let (mut jobs, mut refused, mut seen) = (vec![], vec![], std::collections::HashSet::new());
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            if !visible.contains(&id) {
                refused.push(json!({ "clusterId": id, "reason": "unknown" }));
                continue;
            }
            let name = self.spec_for(&id).and_then(|s| s.name).unwrap_or_else(|| id.clone());
            let mut job = Job::new(Kind::Cluster, vec![id], name, period.clone(), format, mail, &by, now_ms());
            job.volume = volume.clone();
            jobs.push(job);
        }
        // A cluster whose same report is already queued or running joins it (docs/JOBS.md
        // "Duplicates"); the rest queue.
        type Queued = (Vec<String>, Vec<String>);
        let queued: Result<Queued, (&str, String)> = self.reports.with(|q| {
            let (same, fresh): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| q.same_open(j).is_some());
            let joined: Vec<String> = same.iter().filter_map(|j| q.same_open(j)).map(|x| x.id.clone()).collect();
            let n = fresh.len();
            let mailed = if mail { n } else { 0 };
            if n > 0 {
                q.room(&by, n, mailed, now_ms())?;
                q.note_mailed(&by, mailed, now_ms());
            }
            Ok((fresh.into_iter().map(|j| q.push(j, crate::auth::random_hex(8))).chain(joined.clone()).collect(), joined))
        });
        let (ids, joined) = match queued {
            Ok(x) => x,
            Err((kind, message)) => return bad(kind, message),
        };
        self.report_pump();
        tracing::info!(user = %by, jobs = ids.len(), period = %period.label, "volume report: queued");
        let q = self.reports.queue.lock();
        let out: Vec<Value> = ids.iter().filter_map(|id| q.get(id)).map(|j| self.reports.view(j)).collect();
        let mut v = json!({ "ok": true, "jobs": out, "refused": refused });
        if !joined.is_empty() {
            v["joined"] = json!(joined.iter().map(|id| format!("report-{id}")).collect::<Vec<_>>());
        }
        v
    }

    fn report_jobs(self: &Arc<Self>, caller: Option<&Caller>) -> Value {
        // A queue left by a restart starts here too (desktop has no timer).
        if self.reports.writer() {
            self.report_pump();
        }
        let seen = self.report_visible(caller);
        // Role core: the worker's queue as it last wrote it.
        let q = self.reports.snapshot();
        let mut jobs: Vec<&Job> = q.jobs.iter().filter(|j| seen(j)).collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.seq));
        // `concurrency` is the setting (`overall.mostAtOnce`, which REPORT_CONCURRENCY_SET writes).
        let most = self.jobs.controls().overall.most_at_once;
        // `keepFileDays`: how long a file is kept, what the page says beside the list.
        let mut out = json!({ "ok": true, "jobs": jobs.into_iter().map(|j| self.reports.view(j)).collect::<Vec<_>>(),
                              "concurrency": most, "running": q.running(), "queued": q.queued(),
                              "keepFileDays": super::KEEP_FILE_DAYS });
        if let Some(w) = self.worker_line() {
            out["worker"] = w;
        }
        out
    }

    /// `REPORT_STOP {id}` or `{all:true}` (admin).
    pub(crate) fn report_stop(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let by = who(caller);
        let which = if msg.get("all").and_then(Value::as_bool) == Some(true) {
            Which::All
        } else {
            match msg.get("id").and_then(Value::as_str) {
                Some(id) => {
                    if self.reports.queue.lock().get(id).is_none() {
                        return bad("not_found", format!("no job {id:?}"));
                    }
                    Which::One(id)
                }
                None => return bad("bad_request", "id or all:true is required"),
            }
        };
        let (ended, asked) = self.reports.with(|q| q.stop(which, &by, now_ms()));
        // A mailed job stopped before it began is a send that did not happen, too.
        let mailed: Vec<Job> = {
            let q = self.reports.queue.lock();
            ended.iter().filter_map(|id| q.get(id)).filter(|j| j.kind == Kind::Mailed).cloned().collect()
        };
        for j in &mailed {
            let last = LastSent { at: now_ms(), to: 0, ok: false, error: Some(format!("stopped by {by} before it began")) };
            self.reports.mailed_ended(j, last, Retry::No);
        }
        tracing::info!(target: "audit", user = %by, stopped = ended.len(), stopping = asked.len(), "volume report: jobs stopped");
        json!({ "ok": true, "stopped": ended, "stopping": asked })
    }

    /// `REPORT_CLEAR`: the caller's finished jobs (an admin's: everyone's), and their files.
    fn report_clear(&self, caller: Option<&Caller>) -> Value {
        let by = who(caller);
        let mine = (!is_admin(caller)).then_some(by.as_str());
        let gone = self.reports.with(|q| q.clear(mine));
        for j in &gone {
            if let Some(p) = j.file.as_ref().and_then(|f| self.reports.file_path(&j.id, &f.name)) {
                let _ = std::fs::remove_file(p);
            }
        }
        json!({ "ok": true, "removed": gone.len() })
    }

    /// `REPORT_DOWNLOAD {id}`: the starter's or an admin's, while the file is kept.
    fn report_download(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(id) = msg.get("id").and_then(Value::as_str) else { return bad("bad_request", "id is required") };
        let Some(job) = self.reports.snapshot().get(id).cloned() else { return bad("not_found", format!("no job {id:?}")) };
        if !self.report_visible(caller)(&job) {
            return bad("not_found", format!("no job {id:?}"));
        }
        if !is_admin(caller) && job.by != who(caller) {
            return bad("forbidden", "only the person who started a report, or an administrator, may download it");
        }
        let Some(file) = &job.file else { return bad("not_found", "this job has no file (yet)") };
        // The list's `fileKept` is this same check (Reports::file_on_server).
        let (path, len) = match self.reports.file_on_server(&job.id, &file.name) {
            super::FileOnServer::Kept(path, len) => (path, len),
            super::FileOnServer::Removed => {
                return bad("not_found", format!("the file was removed (files are kept {} days)", super::KEEP_FILE_DAYS));
            }
            super::FileOnServer::Unknown(why) => return bad("io_error", format!("the file cannot be read: {why}")),
        };
        if len > MAX_DOWNLOAD_BYTES {
            return bad("too_large", "the file is too large to hand over this way");
        }
        match std::fs::read(&path) {
            Ok(bytes) => {
                use base64::Engine as _;
                json!({ "ok": true, "name": file.name, "mime": job.format.mime(), "bytes": bytes.len(),
                        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes) })
            }
            Err(e) => bad("io_error", e.to_string()),
        }
    }

    /// `REPORT_CONCURRENCY_SET {n}` (admin): 3..5 — the older name of `JOB_SETTINGS_SET
    /// {overall: {mostAtOnce}}`, which it writes (docs/JOBS.md "Governor": one setting). The core's
    /// file: handled where `JOB_SETTINGS_SET` is, never forwarded.
    fn report_concurrency(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let n = msg.get("n").and_then(Value::as_u64).unwrap_or(0) as usize;
        if !(MIN_CONCURRENCY..=MAX_CONCURRENCY).contains(&n) {
            return bad("bad_request", format!("n must be {MIN_CONCURRENCY} to {MAX_CONCURRENCY}"));
        }
        let by = who(caller);
        let set = json!({ "overall": { "mostAtOnce": n } });
        if let Err(e) = self.jobs.update_controls(&by, |c| c.apply(&set, |_| false)) {
            return bad("io_error", e);
        }
        tracing::info!(target: "audit", user = %by, concurrency = n, "volume report: concurrency set (overall.mostAtOnce)");
        self.report_pump();
        json!({ "ok": true, "concurrency": n })
    }

    /// Start whatever the queue lets start: as many as `mostAtOnce` leaves (`report_slots`).
    pub(crate) fn report_pump(self: &Arc<Self>) {
        if !self.reports.writer() {
            return;
        }
        let slots = self.report_slots();
        let started = {
            let mut q = self.reports.queue.lock();
            q.concurrency = slots;
            let s = q.promote(now_ms());
            if !s.is_empty() {
                self.reports.save(&q);
            }
            s
        };
        for id in started {
            let core = self.clone();
            tokio::spawn(async move { core.report_work(id).await });
        }
    }

    pub(super) fn report_progress(&self, id: &str, done: u64, total: u64) {
        if let Some(j) = self.reports.queue.lock().get_mut(id) {
            j.progress.done = done;
            j.progress.total = total;
        }
    }

    pub(super) fn report_stop_asked(&self, id: &str) -> Option<String> {
        self.reports.queue.lock().get(id).and_then(|j| j.stop_asked.clone())
    }

    /* ---------------------------------------- the workers ---------------------------------------- */

    async fn report_work(self: Arc<Self>, id: String) {
        let Some(job) = self.reports.queue.lock().get(&id).cloned() else { return };
        // The job's lane (docs/JOBS.md "Governor"): every request it sends waits there for room.
        let work = async {
            match (job.report, job.kind) {
                (ReportKind::Indices, _) => self.report_indices_job(&job).await,
                (ReportKind::Hosts, _) => self.report_hosts_job(&job).await,
                (ReportKind::LogDelay, _) => self.report_logdelay_job(&job).await,
                (ReportKind::Volume, Kind::Cluster) => self.report_cluster(&job).await,
                (ReportKind::Volume, Kind::Mailed) => self.report_mailed(&job).await,
            }
        };
        let end = self.governed(&format!("report-{id}"), &crate::jobs::report_job_id(&job), work).await;
        if job.kind == Kind::Mailed {
            // Every way a mailed job ends is its last send, sent or not; one the emergency
            // stop cut short gives the schedule its period back, so the next tick retries.
            let retry = if end.retry { Retry::Stop } else { Retry::No };
            self.reports.mailed_ended(&job, end.last_sent(now_ms()), retry);
        }
        let status = end.status;
        self.reports.with(|q| {
            if let Some(j) = q.get_mut(&id) {
                j.status = end.status;
                j.ended_at = Some(now_ms());
                if end.file.is_some() {
                    j.file = end.file;
                }
                j.error = end.error;
                j.mail_error = end.mail_error;
                j.warning = end.warning;
                j.stopped_by = end.stopped_by;
                j.stop_asked = None;
                if status == Status::Done {
                    j.progress.done = j.progress.total;
                }
            }
        });
        tracing::info!(job = %id, status = ?status, "volume report: job ended");
        // The reports record (data_routing.rs): the job as it ended, spooled for the writer's
        // tick — off the runtime, since it may read the file to carry it.
        if let Some(ended) = self.reports.queue.lock().get(&id).cloned() {
            let core = self.clone();
            tokio::task::spawn_blocking(move || core.routing_report_ended(&ended));
        }
        self.report_pump();
    }

    /// Hold the cluster's run flag, waiting while another collection (the daily run, another
    /// job) has it. `None` when the job was stopped while waiting.
    async fn report_claim(&self, cluster: &str, job_id: &str) -> Option<Slot<'_>> {
        loop {
            {
                let mut runs = self.volume.runs.lock();
                let r = runs.entry(cluster.to_string()).or_default();
                if !r.running {
                    r.running = true;
                    r.done = 0;
                    r.total = 0;
                    return Some(Slot { core: self, id: cluster.to_string() });
                }
            }
            if self.report_stop_asked(job_id).is_some() {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// One of the collection permits (two clusters at once, the daily run's included).
    async fn report_permit(&self, job_id: &str) -> Option<tokio::sync::OwnedSemaphorePermit> {
        loop {
            if let Ok(p) = self.volume.permits.clone().try_acquire_owned() {
                return Some(p);
            }
            if self.report_stop_asked(job_id).is_some() {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// Collect what the record is missing for one cluster and the period. `acc` is the
    /// job's progress so far (days done, days counted), for a job over several clusters.
    /// `Ok((warning, searched, total))`, or how the job ends. `by`: who the job is by — the
    /// schedule's own job never collects (`super::may_collect`): it builds from what the record
    /// holds, says so, and the file and mail name the days missing or not final (`describe`).
    async fn report_collect(self: &Arc<Self>, job_id: &str, by: &str, cluster: &str, s: &VolumeSettings, p: &Period, acc: (u64, u64))
        -> Result<(Option<String>, u64, u64), Box<JobEnd>>
    {
        let Some(store) = self.volume.store.as_ref() else { return Err(Box::new(JobEnd::failed("no data directory"))) };
        let today = vsched::utc_day(now_ms());
        if record_complete(store, cluster, p, today) {
            return Ok((None, 0, 0));
        }
        if self.spec_for(cluster).is_none() {
            return Ok((Some(format!("{cluster} is no longer configured: the file has what the record already held")), 0, 0));
        }
        if !super::may_collect(by) {
            return Ok((Some(format!("{cluster} not collected — {SCHEDULED_SENDS_HELD}")), 0, 0));
        }
        if self.volume_stopped() {
            return Err(Box::new(JobEnd::held("the emergency stop is on: nothing was sent to the cluster and no day was collected; run the report again when the stop is over")));
        }
        // A person's run tries every cluster they asked for, even one the poller holds down
        // (docs/JOBS.md "Unreachable clusters"): it fails with the cluster's own error if it does
        // not answer. Only the timers skip (and a scheduled mail asks no cluster at all, above).
        // Its heavy-job hours (Edit cluster › Collection) are a hard rule, a person's report too.
        if let Some(why) = self.collection_for(cluster).heavy_closed_why(crate::volume::schedule::local_now()) {
            return Ok((Some(format!("{cluster} not collected now — {why}: the file has what the record already held")), 0, 0));
        }
        let stopped = |me: &Self| me.report_stop_asked(job_id).unwrap_or_default();
        let Some(_slot) = self.report_claim(cluster, job_id).await else { return Err(Box::new(JobEnd::stopped(stopped(self)))) };
        let Some(_permit) = self.report_permit(job_id).await else { return Err(Box::new(JobEnd::stopped(stopped(self)))) };
        let stop = || {
            self.report_stop_asked(job_id).map(|by| format!("stopped by {by}"))
                .or_else(|| self.volume_stopped().then(|| "the emergency stop came on".to_string()))
        };
        let progress = |d: u64, t: u64| {
            self.volume_progress(cluster, d, t);
            self.report_progress(job_id, acc.0 + d, acc.1 + t + 1);
        };
        let to = p.to_date().min(today);
        let opts = CollectOpts { origin: "volume-report", period: Some((p.from_date(), to)), stop: &stop, progress: &progress, prune: false, final_margin_ms: 0, retry_days: None, backfill_only: None };
        let got = self.volume_collect(cluster, s, &opts).await
            .map_err(|e| Box::new(if self.volume_stopped() { JobEnd::held(e) } else { JobEnd::failed(e) }))?;
        if let Some(why) = got.interrupted {
            if let Some(by) = self.report_stop_asked(job_id) {
                return Err(Box::new(JobEnd::stopped(by)));
            }
            return Err(Box::new(JobEnd::held(format!("{cluster}: {why} after {} of {} days; run the report again when the stop is over", got.searched, got.total))));
        }
        Ok((got.error.map(|e| format!("{cluster}: {e}")), got.searched, got.total))
    }

    /// Keep a built file: written beside its place and renamed in, on a blocking thread.
    pub(super) async fn report_store_file(&self, job_id: &str, name: &str, bytes: Vec<u8>) -> Result<FileRef, String> {
        let path = self.reports.file_path(job_id, name).ok_or("no data directory")?;
        let n = bytes.len() as u64;
        self.report_cpu(move || crate::volume::store::write_atomic(&path, &bytes)).await??;
        self.reports.prune_files(std::time::SystemTime::now());
        Ok(FileRef { name: name.to_string(), bytes: n })
    }

    async fn report_cluster(self: &Arc<Self>, job: &Job) -> JobEnd {
        if self.volume.store.is_none() {
            return JobEnd::failed("no data directory");
        }
        // A config file that cannot be read: neither collect nor build under built-in
        // settings, which may count other fields and plot another basis than it says.
        let raw = match self.volume_config().await {
            Ok(raw) => raw,
            Err(e) => return JobEnd::failed(e),
        };
        // No `clusterId` in it: the cluster's override is `volume.clusters[id]` (desktop).
        let msg = job.volume.as_ref().map(|v| json!({ "volume": v }));
        let s = self.volume_resolve(raw.as_ref(), Some(&job.cluster_id), msg.as_ref()).settings;
        let warning = match self.report_collect(&job.id, &job.by, &job.cluster_id, &s, &job.period, (0, 0)).await {
            Ok((w, _, _)) => w,
            Err(end) => return *end,
        };
        if let Some(by) = self.report_stop_asked(&job.id) {
            return JobEnd::stopped(by);
        }
        let today = vsched::utc_day(now_ms());
        // The month files read and the file built on a report thread, not a runtime worker.
        let (core, j, s2, layouts) = (self.clone(), job.clone(), s.clone(), self.volume_layouts());
        let warned: Vec<String> = warning.iter().cloned().collect();
        let built = self.report_cpu(move || {
            let Some(store) = core.volume.store.as_ref() else { return Err("no data directory".to_string()) };
            let data = ClusterData::load(store, &j.cluster_id, &j.cluster_name, s2, &j.period).with_warnings(&warned);
            let mut about = build::volume_about(&j.period, now_ms());
            data.describe(&j.period, today, &mut about);
            match j.format {
                Format::Xlsx => {
                    let all: Vec<String> = build::SHEETS.iter().map(|s| s.to_string()).collect();
                    let mut sheets = build::sheets(&data, &j.period, &layouts, today, &all, false);
                    sheets.push(about.sheet());
                    xlsx::workbook(&sheets).map(|b| (build::file_name(&j.cluster_id, &j.period, "xlsx"), b, about.mail_lines()))
                }
                Format::CsvZip => {
                    let mut files = build::csv_files(&data, &j.period, today);
                    files.push(about.entry());
                    zip::write(&files).map(|b| (build::file_name(&j.cluster_id, &j.period, "zip"), b, about.mail_lines()))
                }
            }
        }).await.and_then(|r| r);
        let (name, bytes, about_lines) = match built {
            Ok(x) => x,
            Err(e) => return JobEnd::failed(format!("the file could not be built: {e}")),
        };
        let file = match self.report_store_file(&job.id, &name, bytes).await {
            Ok(f) => f,
            Err(e) => return JobEnd::failed(format!("the file could not be kept: {e}")),
        };
        let mut end = JobEnd::done(file, warning);
        if job.mail {
            if let Some(by) = self.report_stop_asked(&job.id) {
                end.status = Status::Stopped;
                end.stopped_by = Some(by);
                return end;
            }
            let (sched, _) = self.report_schedule_effective(ReportKind::Volume);
            let subject = format!("{} · {}", sched.subject_for(&job.period), job.cluster_name);
            let summary = match self.volume.store.as_ref() {
                Some(store) => build::mail_summary(store, &job.cluster_id, &job.cluster_name, &s, today),
                None => String::new(),
            };
            let body = format!("ElasticPro volume report · {} · {}\n\n{}\n{}\n{}", job.cluster_name, job.period.label, summary, about_lines, MAIL_FOOTER);
            if let Err(e) = self.report_mail_file(ReportKind::Volume, &job.by, &subject, &body, (&job.id, &name, job.format.mime())).await {
                end.mail_error = Some(e);
            }
        }
        end
    }

    async fn report_mailed(self: &Arc<Self>, job: &Job) -> JobEnd {
        let Some(store) = self.volume.store.as_ref() else { return JobEnd::failed("no data directory") };
        let raw = match self.volume_config().await {
            Ok(raw) => raw,
            Err(e) => return JobEnd::failed(e),
        };
        let (mut done, mut counted) = (0u64, 0u64);
        let mut warnings = vec![];
        let mut each: Vec<(String, VolumeSettings, Vec<String>)> = vec![];
        for id in &job.cluster_ids {
            let s = self.volume_resolve(raw.as_ref(), Some(id), None).settings;
            let before = warnings.len();
            match self.report_collect(&job.id, &job.by, id, &s, &job.period, (done, counted)).await {
                Ok((w, d, t)) => {
                    done += d;
                    counted += t;
                    warnings.extend(w);
                }
                // A person's stop ends the job; the emergency stop fails it (and the
                // schedule tries again when the stop is over).
                Err(end) if end.status == Status::Stopped || end.retry => return *end,
                // One cluster that could not be collected does not cost the others their
                // report: its sheets hold what the record has, and the job says so.
                Err(end) => warnings.push(format!("{id}: {}; its sheets hold what the record already had",
                                                  end.error.unwrap_or_else(|| "not collected".into()))),
            }
            each.push((id.clone(), s, warnings[before..].to_vec()));
        }
        if let Some(by) = self.report_stop_asked(&job.id) {
            return JobEnd::stopped(by);
        }
        let today = vsched::utc_day(now_ms());
        let layouts = self.volume_layouts();
        let which: Vec<String> = if job.sheets.is_empty() { build::SHEETS.iter().map(|s| s.to_string()).collect() } else { job.sheets.clone() };
        let named: Vec<(String, String, VolumeSettings, Vec<String>)> = each.into_iter()
            .map(|(id, s, w)| (id.clone(), self.spec_for(&id).and_then(|x| x.name).unwrap_or(id), s, w)).collect();
        let _ = store;
        // The month files read and the book built on a report thread, not a runtime worker.
        let (core, period) = (self.clone(), job.period.clone());
        let built = self.report_cpu(move || {
            let Some(store) = core.volume.store.as_ref() else { return Err("no data directory".to_string()) };
            let mut sheets = vec![];
            let mut body = format!("ElasticPro volume report · {}\n\n", period.label);
            let mut about = build::volume_about(&period, now_ms());
            for (id, name, s, w) in &named {
                let data = ClusterData::load(store, id, name, s.clone(), &period).with_warnings(w);
                data.describe(&period, today, &mut about);
                sheets.extend(build::sheets(&data, &period, &layouts, today, &which, true));
                drop(data);
                body.push_str(&build::mail_summary(store, id, name, s, today));
                body.push('\n');
            }
            body.push_str(&about.mail_lines());
            body.push('\n');
            body.push_str(MAIL_FOOTER);
            if sheets.is_empty() {
                return Err("no cluster to report on".to_string());
            }
            sheets.push(about.sheet());
            xlsx::workbook(&sheets).map(|b| (b, body)).map_err(|e| format!("the file could not be built: {e}"))
        }).await.and_then(|r| r);
        let (bytes, body) = match built {
            Ok(x) => x,
            Err(e) => return JobEnd::failed(e),
        };
        let name = format!("volume-report-{}_{}.xlsx", job.period.from, job.period.to);
        let file = match self.report_store_file(&job.id, &name, bytes).await {
            Ok(f) => f,
            Err(e) => return JobEnd::failed(format!("the file could not be kept: {e}")),
        };
        self.report_progress(&job.id, done + 1, counted + 1);
        if let Some(by) = self.report_stop_asked(&job.id) {
            let mut end = JobEnd::done(file, None);
            end.status = Status::Stopped;
            end.stopped_by = Some(by);
            return end;
        }
        let (sched, _) = self.report_schedule_effective(ReportKind::Volume);
        self.report_mail_started(&job.id).await;
        let sent = self.report_mail_file(ReportKind::Volume, &job.by, &sched.subject_for(&job.period), &body, (&job.id, &name, xlsx::MIME)).await;
        let mut end = JobEnd::done(file, (!warnings.is_empty()).then(|| warnings.join("; ")));
        end.recipients = *sent.as_ref().unwrap_or(&sched.recipients());
        end.mail_error = sent.err();
        end
    }

    /// A mailed job's session is about to begin: marked, and on disk, first — a restart from
    /// here on does not send the period again (it may have gone out).
    pub(super) async fn report_mail_started(self: &Arc<Self>, job_id: &str) {
        self.reports.with(|q| {
            if let Some(j) = q.get_mut(job_id) {
                j.mail_started_at = Some(now_ms());
            }
        });
        let reports = self.clone();
        let _ = tokio::task::spawn_blocking(move || reports.reports.flush()).await;
    }

    /// Mail a kept report file to `kind`'s recipients. A file over `UI_REPORT_MAIL_MAX_MB`
    /// (default 20) is not attached: the mail says where it is (Reports › Exports, 7 days).
    pub(super) async fn report_mail_file(&self, kind: ReportKind, by: &str, subject: &str, body: &str, file: (&str, &str, &str)) -> Result<usize, String> {
        let (job_id, name, mime) = file;
        let path = self.reports.file_path(job_id, name).ok_or("no data directory")?;
        let size = std::fs::metadata(&path).map_err(|e| format!("the file is gone: {e}"))?.len();
        let cap_mb = crate::settings::get().text("UI_REPORT_MAIL_MAX_MB").and_then(|v| v.parse::<u64>().ok()).unwrap_or(MAIL_MAX_MB_DEFAULT);
        if size > cap_mb * 1024 * 1024 {
            let note = format!(
                "{body}\nThe file {name} ({}) is larger than the {cap_mb} MB a mail may carry (UI_REPORT_MAIL_MAX_MB), so it is not attached: \
                 download it from ElasticPro, Reports › Exports (kept {} days).\n",
                build::human_bytes(Some(size)), super::KEEP_FILE_DAYS);
            return self.report_mail(kind, by, subject, &note, None).await;
        }
        let bytes = self.report_cpu(move || std::fs::read(&path)).await?.map_err(|e| e.to_string())?;
        self.report_mail(kind, by, subject, body, Some((name, mime, bytes))).await
    }

    /// Mail several kept files, with an HTML body and its plain-text copy. Files over
    /// `UI_REPORT_MAIL_MAX_MB` together are left out and the text says where they are.
    /// `kept_at`: where the files can be downloaded instead, said when they are too large to
    /// attach (`None`: Reports › Exports, kept `KEEP_FILE_DAYS`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn report_mail_parts(&self, kind: ReportKind, by: &str, subject: &str, text: &str, html: Option<&str>,
                                          files: Vec<(String, String, Vec<u8>)>, kept_at: Option<&str>) -> Result<usize, String> {
        self.report_mail_parts_why(kind, by, subject, text, html, files, kept_at).await.map_err(|f| f.why)
    }

    /// `report_mail_parts`, its failure typed: `may_have_gone` when the message had begun to go
    /// and no answer of the server's came (out of time, the connection ended or broke: the mail
    /// may be out), for a caller that must never send it twice.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn report_mail_parts_why(&self, kind: ReportKind, by: &str, subject: &str, text: &str, html: Option<&str>,
                                              files: Vec<(String, String, Vec<u8>)>, kept_at: Option<&str>) -> Result<usize, MailFailure> {
        let plain = |why: String| MailFailure { why, may_have_gone: false };
        let cap_mb = crate::settings::get().text("UI_REPORT_MAIL_MAX_MB").and_then(|v| v.parse::<u64>().ok()).unwrap_or(MAIL_MAX_MB_DEFAULT);
        let total: u64 = files.iter().map(|(_, _, b)| b.len() as u64).sum();
        let (files, text) = if total > cap_mb * 1024 * 1024 {
            let names: Vec<&str> = files.iter().map(|(n, _, _)| n.as_str()).collect();
            (vec![], format!("{text}
The files {} ({}) are larger than the {cap_mb} MB a mail may carry (UI_REPORT_MAIL_MAX_MB), so they are not attached: \
                              download them from ElasticPro, {}.
", names.join(", "), build::human_bytes(Some(total)),
                kept_at.map(String::from).unwrap_or_else(|| format!("Reports › Exports (kept {} days)", super::KEEP_FILE_DAYS))))
        } else {
            (files, text.to_string())
        };
        let (sched, _) = self.report_schedule_effective(kind);
        if sched.to.is_empty() {
            return Err(plain(format!("no recipients: set them under the {} report's schedule", kind.as_str())));
        }
        let ready = self.mail_ready().map_err(plain)?;
        let out = mail::message_parts(&ready.from, &sched.to, &sched.cc, &sched.bcc, subject, &text, html, files).map_err(plain)?;
        let steps = mail::session(&ready, Some(&out)).await;
        let failed = steps.iter().find(|s| !s.ok).map(|s| MailFailure { why: format!("{}: {}", s.step, s.detail), may_have_gone: s.may_have_gone });
        let ok = failed.is_none() && steps.iter().any(|s| s.step == "send");
        tracing::info!(target: "audit", user = %by, recipients = out.recipients, ok, report = kind.as_str(), "volume report mailed");
        match failed {
            None if ok => Ok(out.recipients),
            None => Err(plain("the mail was not sent".into())),
            Some(e) => Err(e),
        }
    }

    /* ---------------------------------------- mail ---------------------------------------- */

    pub(super) fn mail_effective(&self) -> mail::Effective {
        let file: MailFile = self.reports.read_json(mail::FILE);
        mail::effective(&file, crate::settings::get())
    }

    /// The settings with the password opened, ready for a session; or why not.
    fn mail_ready(&self) -> Result<Ready, String> {
        let e = self.mail_effective();
        if let Some(p) = e.problem() {
            return Err(p);
        }
        let credentials = match e.auth {
            Auth::None => None,
            Auth::Password => {
                let pw = match &e.password {
                    PasswordFrom::None => return Err("authentication is on but no password is set".into()),
                    PasswordFrom::Moved => return Err(mail::MOVED.into()),
                    // Opened for the destination in force only: sealed for another, it does not.
                    PasswordFrom::Stored(sealed) => self.cluster_secrets.open_own(&mail::seal_aad(&e.destination()), sealed)
                        .ok_or("the stored mail password does not open for this server with this server's key (was the key or the server changed?); type it again")?,
                    PasswordFrom::File(p) => std::fs::read_to_string(p)
                        .map_err(|err| format!("UI_SMTP_PASSWORD_FILE cannot be read: {err}"))?
                        .trim_end_matches(['\r', '\n']).to_string(),
                };
                if pw.is_empty() {
                    return Err("the mail password is empty".into());
                }
                Some((e.user.clone(), pw))
            }
        };
        Ok(Ready { host: e.host, port: e.port, security: e.security, credentials, from: e.from })
    }

    /// Send a report mail to the schedule's recipients. One audit line, whatever happens:
    /// who, how many recipients, whether it went — never the addresses, never the file.
    async fn report_mail(&self, kind: ReportKind, by: &str, subject: &str, body: &str, attachment: Option<(&str, &str, Vec<u8>)>) -> Result<usize, String> {
        let (sched, _) = self.report_schedule_effective(kind);
        if sched.to.is_empty() {
            return Err(format!("no recipients: set them under the {} report's schedule", kind.as_str()));
        }
        let ready = self.mail_ready()?;
        let out = mail::message(&ready.from, &sched.to, &sched.cc, &sched.bcc, subject, body, attachment)?;
        let steps = mail::session(&ready, Some(&out)).await;
        let failed = steps.iter().find(|s| !s.ok).map(|s| format!("{}: {}", s.step, s.detail));
        let ok = failed.is_none() && steps.iter().any(|s| s.step == "send");
        tracing::info!(target: "audit", user = %by, recipients = out.recipients, ok, report = kind.as_str(), "volume report mailed");
        match failed {
            None if ok => Ok(out.recipients),
            None => Err("the mail was not sent".into()),
            Some(e) => Err(e),
        }
    }

    fn mail_settings_get(&self) -> Value {
        let mut v = self.mail_effective().view();
        let store = self.cluster_secrets.can_seal_own();
        v["ok"] = json!(true);
        v["canStorePassword"] = json!(store.is_ok());
        v["passwordStoreProblem"] = json!(store.err());
        v
    }

    /// `MAIL_SETTINGS_SET` (admin): the fields given, under the same rules as config.txt.
    /// A field config.txt manages may be sent as it is, not changed. The password only when
    /// typed: empty or absent keeps the stored one, `clearPassword: true` removes it. A typed
    /// password is sealed for the destination these settings end with (host, port, security,
    /// user); a kept one stays bound to the destination it was typed for, so changing the
    /// server without typing it again leaves it unused (`passwordStale`), never sent there.
    fn mail_settings_set(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let m = msg.get("settings").filter(|v| v.is_object()).unwrap_or(msg);
        let s = crate::settings::get();
        let by = who(caller);
        {
            // The whole read-modify-write under the key rotation's shared hold, taken before the
            // settings lock (the order a rotation takes them in): a rotation runs wholly before
            // this reads the file, or wholly after it is written (cluster_secrets.rs, sealing).
            let ring = self.cluster_secrets.ring();
            let _sealing = ring.sealing();
            let _g = self.reports.settings_lock.lock();
            let mut file: MailFile = self.reports.read_json(mail::FILE);
            let before = mail::effective(&file, s);
            let pw_file = matches!(before.password, PasswordFrom::File(_));
            let locked = |field: &str, same: bool| -> Option<Value> {
                let by_key = mail::MANAGED_KEYS.iter().any(|(k, f)| *f == field && s.text(k).is_some());
                (before.managed.contains(&field) && !same).then(|| if by_key || !pw_file {
                    bad("managed", format!("{field} is managed by config.txt"))
                } else {
                    bad("managed", format!("{field} is locked while the password comes from UI_SMTP_PASSWORD_FILE (config.txt): \
                                            that password goes only to the server config.txt names"))
                })
            };
            let text = |k: &str| -> Result<Option<String>, Value> {
                match m.get(k) {
                    None => Ok(None),
                    Some(Value::String(v)) if !v.chars().any(char::is_control) && v.len() <= 320 => Ok(Some(v.trim().to_string())),
                    Some(Value::Null) => Ok(Some(String::new())),
                    _ => Err(bad("bad_request", format!("{k} must be text"))),
                }
            };
            macro_rules! take {
                ($e:expr) => {
                    match $e {
                        Ok(v) => v,
                        Err(r) => return r,
                    }
                };
            }
            if let Some(h) = take!(text("host")) {
                if let Some(r) = locked("host", h == before.host) {
                    return r;
                }
                file.host = h;
            }
            match m.get("port") {
                None => {}
                Some(Value::Null) => {
                    if let Some(r) = locked("port", false) {
                        return r;
                    }
                    file.port = None;
                }
                Some(v) => match v.as_u64().filter(|n| (1..=65_535).contains(n)) {
                    Some(n) => {
                        if let Some(r) = locked("port", n as u16 == before.port) {
                            return r;
                        }
                        file.port = Some(n as u16);
                    }
                    None => return bad("bad_request", "port must be 1-65535"),
                },
            }
            if let Some(v) = take!(text("security")) {
                let Some(sec) = mail::Security::parse(&v) else { return bad("bad_request", "security must be starttls, tls or none") };
                if let Some(r) = locked("security", sec == before.security) {
                    return r;
                }
                file.security = sec;
            }
            if let Some(v) = take!(text("auth")) {
                let a = match v.as_str() {
                    "password" => Auth::Password,
                    "none" => Auth::None,
                    _ => return bad("bad_request", "auth must be password or none"),
                };
                if let Some(r) = locked("auth", a == before.auth) {
                    return r;
                }
                file.auth = a;
            }
            if let Some(u) = take!(text("user")) {
                if let Some(r) = locked("user", u == before.user) {
                    return r;
                }
                file.user = u;
            }
            if let Some(f) = take!(text("from")) {
                if let Some(r) = locked("from", f == before.from) {
                    return r;
                }
                file.from = f;
            }
            let typed = match m.get("password") {
                None | Some(Value::Null) => None,
                Some(Value::String(p)) if p.is_empty() => None,
                Some(Value::String(p)) => {
                    if before.managed.contains(&"password") {
                        return bad("managed", "the password comes from UI_SMTP_PASSWORD_FILE (config.txt)");
                    }
                    Some(p.as_str())
                }
                Some(_) => return bad("bad_request", "password must be text"),
            };
            if m.get("clearPassword").and_then(Value::as_bool) == Some(true) {
                file.password = None;
                file.password_for = None;
            }
            if let Some(p) = typed {
                // Sealed for the server these settings end with, and for no other.
                let dest = mail::effective(&file, s).destination();
                match self.cluster_secrets.seal_own(&mail::seal_aad(&dest), p) {
                    Ok(sealed) => {
                        file.password = Some(sealed);
                        file.password_for = Some(dest);
                    }
                    Err(e) => return bad("cannot_store_password", e),
                }
            }
            let after = mail::effective(&file, s);
            if !after.host.is_empty() || !after.from.is_empty() {
                if let Err(e) = mail::validate(&after.host, after.port, after.security, after.auth, &after.user, &after.from) {
                    return bad("bad_request", e);
                }
            }
            file.set_by = Some(by.clone());
            file.set_at = Some(now_ms());
            if let Err(e) = self.reports.write_json(mail::FILE, &file) {
                return bad("io_error", e);
            }
        }
        tracing::info!(target: "audit", user = %by, "mail server settings saved");
        self.mail_settings_get()
    }

    /// `MAIL_TEST {to}` (admin): one test mail, step by step.
    async fn mail_test(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let by = who(caller);
        let Some(to) = msg.get("to").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return bad("bad_request", "to is required");
        };
        if let Err(e) = mail::check_addresses(&[to.to_string()], "to") {
            return bad("bad_request", e);
        }
        let ready = match self.mail_ready() {
            Ok(r) => r,
            Err(e) => return json!({ "ok": false, "kind": "not_configured", "message": e, "steps": [] }),
        };
        let body = format!(
            "This is a test message from ElasticPro, sent by {by} from Config › Volume fields › Mail server.\n\n\
             If you can read it, the volume report can be mailed through this server.\n"
        );
        let out = match mail::message(&ready.from, &[to.to_string()], &[], &[], "ElasticPro mail server test", &body, None) {
            Ok(o) => o,
            Err(e) => return bad("bad_request", e),
        };
        let steps = mail::session(&ready, Some(&out)).await;
        let ok = steps.iter().all(|s| s.ok) && steps.iter().any(|s| s.step == "send");
        tracing::info!(target: "audit", user = %by, recipients = 1, ok, "mail server test");
        let mut r = json!({ "ok": ok, "steps": steps });
        if !ok {
            r["kind"] = json!("smtp_failed");
            r["message"] = json!(steps.iter().find(|s| !s.ok).map(|s| format!("{}: {}", s.step, s.detail)).unwrap_or_default());
        }
        r
    }

    /* ---------------------------------------- the schedule ---------------------------------------- */

    /// A kind's schedule as decisions read it: its settings with the state over them, then
    /// config.txt over both.
    pub(super) fn report_schedule_effective(&self, kind: ReportKind) -> (ReportSchedule, Vec<&'static str>) {
        self.reports.schedule_view().get(kind).effective(crate::settings::get())
    }

    /// The clusters a schedule covers: its list, or every cluster.
    pub(super) fn report_schedule_clusters(&self, s: &ReportSchedule) -> Vec<String> {
        let mut all: Vec<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        all.sort();
        all.dedup();
        match s.cluster_ids() {
            None => all,
            Some(list) => list.into_iter().filter(|i| all.contains(i)).collect(),
        }
    }

    /// When the mailed schedule of `kind` next sends, epoch ms: `None` off hosted, or when it is
    /// off or has no recipients. One definition, for REPORT_SCHEDULE_GET and JOBS_LIST.
    pub(crate) fn report_next_send_at(&self, kind: ReportKind) -> Option<i64> {
        let (e, _) = self.report_schedule_effective(kind);
        self.edition().schedules().then(|| rsched::next_send(&e, Clock::now()).and_then(vsched::local_to_ms)).flatten()
    }

    fn report_schedule_get(&self, kind: ReportKind) -> Value {
        let (e, managed) = self.report_schedule_effective(kind);
        let next = self.report_next_send_at(kind);
        let mut v = json!({
            "ok": true, "kind": kind.as_str(), "enabled": e.enabled, "to": e.to, "cc": e.cc, "bcc": e.bcc, "schedule": e.schedule, "at": e.at,
            "period": e.period, "clusters": e.clusters, "subject": e.subject, "lastSent": e.last_sent,
            "managed": managed, "timer": self.edition().schedules(), "nextSendAt": next,
            "mailConfigured": self.mail_effective().problem().is_none(),
            // What the next send covers, for the page's "Download .xlsx" (one definition).
            "nextPeriod": rsched::next_period(&e, Clock::now()),
        });
        // Role core: whether the worker that sends it is there (Exports says so in amber).
        if let Some(w) = self.worker_line() {
            v["worker"] = w;
        }
        if kind == ReportKind::Volume {
            v["sheets"] = json!(e.sheets);
        }
        if kind == ReportKind::LogDelay {
            // The options in force (the defaults where the file names none), and what they may be.
            let s = self.logdelay_settings();
            let extras = self.logdelay_extras_union(&s);
            let opts = crate::logdelay::report::Options::default().apply(&e.options, &extras).unwrap_or_default();
            v["options"] = serde_json::to_value(&opts).unwrap_or(Value::Null);
            v["optionsChoices"] = json!({ "devices": ["delayed", "all"], "groupBy": std::iter::once("cluster".to_string()).chain(extras.iter().cloned()).collect::<Vec<_>>(),
                                          "columns": crate::logdelay::report::BASE_COLUMNS.iter().map(|c| c.to_string()).chain(extras.iter().cloned()).collect::<Vec<_>>(),
                                          "sections": crate::logdelay::report::SECTIONS, "pdf": "not built: no PDF writer in this build" });
        }
        if kind == ReportKind::Hosts {
            // The collection runs in its window whether or not the mail is on (docs/JOBS.md
            // "Windows"); UI_REPORT_HOSTS_AT is the mail's time only (0.3.105).
            let cfg = self.hosts_config();
            let s = crate::settings::get();
            let keys = ["UI_REPORT_HOSTS_FIELDS", "UI_REPORT_CLIENT_ID_FIELD", "UI_REPORT_BRANCH_FIELD", "UI_REPORT_BRANCH_DEFAULT",
                        "UI_REPORT_HOSTS_AT", "UI_REPORT_HOSTS_KEEP_MONTHS", "UI_REPORT_HOSTS_MAX_PAGES", "UI_REPORT_MAIL_MAX_MB"];
            let locked: Vec<&str> = keys.into_iter().filter(|k| s.text(k).is_some()).collect();
            let mail_max = s.text("UI_REPORT_MAIL_MAX_MB").and_then(|v| v.parse::<u64>().ok()).unwrap_or(MAIL_MAX_MB_DEFAULT);
            let win = self.job_windows();
            v["config"] = json!({ "collectWindow": format!("{} (retry {})", win.hosts.text(), win.retry.text()), "fields": cfg.fields, "keepMonths": cfg.keep_months, "maxPages": cfg.max_pages,
                                  "clientIdField": cfg.client_id_field, "branchField": cfg.branch_field, "branchDefault": cfg.branch_default,
                                  "mailMaxMb": mail_max, "managed": locked });
        }
        v
    }

    /// `REPORT_SCHEDULE_SET {kind?}` (admin): the fields given. Lists are arrays (or a comma list).
    fn report_schedule_set(&self, kind: ReportKind, msg: &Value, caller: Option<&Caller>) -> Value {
        let m = msg.get("settings").filter(|v| v.is_object()).unwrap_or(msg);
        let s = crate::settings::get();
        let by = who(caller);
        {
            let _g = self.reports.settings_lock.lock();
            // The settings file alone: the state (last send, last period) is the worker's.
            let mut whole: ScheduleFile = self.reports.schedule_settings();
            let file = whole.get_mut(kind);
            let (before, managed) = file.effective(s);
            let locked = |field: &str, same: bool| -> Option<Value> {
                (managed.contains(&field) && !same).then(|| bad("managed", format!("{field} is managed by config.txt")))
            };
            let list = |k: &str| -> Result<Option<Vec<String>>, Value> {
                match m.get(k) {
                    None => Ok(None),
                    Some(Value::Null) => Ok(Some(vec![])),
                    Some(Value::String(t)) => Ok(Some(rsched::comma_list(t))),
                    Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .collect::<Option<Vec<String>>>().map(|v| Some(v.into_iter().filter(|x| !x.is_empty()).collect()))
                        .ok_or_else(|| bad("bad_request", format!("{k} must be a list of text"))),
                    _ => Err(bad("bad_request", format!("{k} must be a list"))),
                }
            };
            for (k, slot) in [("to", 0), ("cc", 1), ("bcc", 2)] {
                let v = match list(k) {
                    Ok(v) => v,
                    Err(r) => return r,
                };
                let Some(v) = v else { continue };
                if let Err(e) = mail::check_addresses(&v, k) {
                    return bad("bad_request", e);
                }
                if slot == 0 {
                    if let Some(r) = locked("to", v == before.to) {
                        return r;
                    }
                    file.to = v;
                } else if slot == 1 {
                    file.cc = v;
                } else {
                    file.bcc = v;
                }
            }
            if let Some(v) = m.get("schedule") {
                let Some(c) = v.as_str().and_then(Cadence::parse).filter(|c| *c != Cadence::Hourly || kind == ReportKind::LogDelay) else {
                    return bad("bad_request", if kind == ReportKind::LogDelay { "schedule must be monthly, weekly, daily, hourly or manual" } else { "schedule must be monthly, weekly, daily or manual" })
                };
                if let Some(r) = locked("schedule", c == before.schedule) {
                    return r;
                }
                file.schedule = c;
            }
            if let Some(v) = m.get("at") {
                let Some(at) = v.as_str().filter(|a| vsched::parse_hhmm(a).is_some()) else { return bad("bad_request", "at must be HH:MM, 00:00 to 23:59") };
                if let Some(r) = locked("at", at == before.at) {
                    return r;
                }
                file.at = at.to_string();
            }
            if let Some(v) = m.get("period") {
                let Some(p) = v.as_str().and_then(rsched::PeriodChoice::parse) else {
                    return bad("bad_request", "period must be cadence, yesterday or monthSoFar");
                };
                file.period = p;
            }
            match m.get("clusters") {
                None => {}
                Some(Value::String(a)) if a == "all" => file.clusters = json!("all"),
                Some(Value::Array(a)) => {
                    let mut ids = vec![];
                    for x in a {
                        let Some(id) = x.as_str() else { return bad("bad_request", "clusters must be \"all\" or a list of cluster ids") };
                        if self.spec_for(id).is_none() {
                            return bad("bad_request", format!("no cluster {id:?}"));
                        }
                        if !ids.contains(&id.to_string()) {
                            ids.push(id.to_string());
                        }
                    }
                    if ids.is_empty() {
                        return bad("bad_request", "clusters: name at least one, or \"all\"");
                    }
                    file.clusters = json!(ids);
                }
                Some(_) => return bad("bad_request", "clusters must be \"all\" or a list of cluster ids"),
            }
            if let Some(v) = m.get("subject") {
                let Some(sub) = v.as_str().filter(|x| x.chars().count() <= 200 && !x.chars().any(char::is_control)) else {
                    return bad("bad_request", "subject: text, at most 200 characters");
                };
                file.subject = sub.trim().to_string();
            }
            match list("sheets") {
                Err(r) => return r,
                Ok(None) => {}
                Ok(Some(_)) if kind != ReportKind::Volume => return bad("bad_request", "sheets: only the volume report has a choice of sheets"),
                Ok(Some(v)) => {
                    let v = match rsched::check_sheets(&v) {
                        Ok(v) => v,
                        Err(e) => return bad("bad_request", e),
                    };
                    if let Some(r) = locked("sheets", v == before.sheets) {
                        return r;
                    }
                    file.sheets = v;
                }
            }
            if let Some(o) = m.get("options") {
                if kind != ReportKind::LogDelay {
                    return bad("bad_request", "options: only the log delay report has options");
                }
                let ls = self.logdelay_settings();
                let extras = self.logdelay_extras_union(&ls);
                let current = crate::logdelay::report::Options::default().apply(&file.options, &extras).unwrap_or_default();
                match current.apply(o, &extras) {
                    Ok(opts) => file.options = serde_json::to_value(&opts).unwrap_or(Value::Null),
                    Err(e) => return bad("bad_request", e),
                }
            }
            if let Some(v) = m.get("enabled") {
                let Some(on) = v.as_bool() else { return bad("bad_request", "enabled must be true or false") };
                file.enabled = on;
            }
            let (after, _) = file.effective(s);
            if after.enabled && after.to.is_empty() {
                return bad("bad_request", "add at least one recipient (to) before switching the report on");
            }
            // The period whose moment has passed counts as handled: decided here, taken in once by
            // whoever keeps the state (`schedule::merge`).
            file.mark_passed = None;
            if after.enabled && (!before.enabled || before.schedule != after.schedule || before.at != after.at || before.period != after.period) {
                let mut tmp = after.clone();
                tmp.last_period = None;
                rsched::mark_passed(&mut tmp, Clock::now());
                file.mark_passed = tmp.last_period;
            }
            // What was in force when this decision was made: config.txt changing it later is
            // noticed by the tick (`rsched::reconcile`).
            file.seen_schedule = Some(after.schedule);
            file.seen_at = Some(after.at.clone());
            file.set_by = Some(by.clone());
            file.set_at = Some(now_ms());
            if let Err(e) = self.reports.write_schedule_settings(&whole) {
                return bad("io_error", e);
            }
        }
        tracing::info!(target: "audit", user = %by, report = kind.as_str(), "volume report schedule saved");
        self.report_schedule_get(kind)
    }

    /// Queue a mailed report (one job, one workbook for all its clusters). A person's
    /// (`REPORT_SEND_NOW`) counts toward their waiting jobs; the schedule's does not.
    fn report_queue_mailed(self: &Arc<Self>, kind: ReportKind, ids: Vec<String>, p: Period, s: &ReportSchedule, by: &str) -> Result<String, (&'static str, String)> {
        self.report_queue_mailed_for(kind, ids, p, s, by, None)
    }

    /// Tests: the built-in schedule's mailed job of `kind` ("volume", "hosts", …) for these
    /// clusters and days, by the schedule, as its tick would queue it. The job's id.
    #[doc(hidden)]
    pub fn report_queue_scheduled_for_tests(self: &Arc<Self>, kind: &str, ids: Vec<String>, from: &str, to: &str) -> Result<String, String> {
        let kind = ReportKind::of_message(&json!({ "kind": kind }))?;
        let p: Period = serde_json::from_value(json!({ "from": from, "to": to, "label": format!("{from} – {to}") })).map_err(|e| e.to_string())?;
        let (s, _) = self.report_schedule_effective(kind);
        self.report_queue_mailed(kind, ids, p, &s, SCHEDULE_BY).map_err(|(_, e)| e)
    }

    /// `report_queue_mailed` for a created schedule (`schedule`: its id) or the built-in one
    /// (`None`). A schedule's job for a period its last job of the same schedule did not send
    /// (the period was given back) is recorded as that job's retry (docs/JOBS.md "Retry").
    pub(super) fn report_queue_mailed_for(self: &Arc<Self>, kind: ReportKind, ids: Vec<String>, p: Period, s: &ReportSchedule, by: &str,
                                          schedule: Option<&str>) -> Result<String, (&'static str, String)> {
        let name = match ids.as_slice() {
            [one] => self.spec_for(one).and_then(|x| x.name).unwrap_or_else(|| one.clone()),
            many => format!("{} clusters", many.len()),
        };
        let mut job = Job::new(Kind::Mailed, ids, name, p, Format::Xlsx, true, by, now_ms());
        job.cluster_id = "*".into();
        job.report = kind;
        job.schedule_id = schedule.map(String::from);
        if kind == ReportKind::Volume {
            job.sheets = s.sheets.clone();
        }
        let id = self.reports.with(|q| {
            if by != SCHEDULE_BY {
                q.room(by, 1, 0, now_ms())?;
            } else if let Some(prev) = q.jobs.iter().filter(|x| x.kind == Kind::Mailed && x.by == SCHEDULE_BY && x.report == kind
                    && x.schedule_id == job.schedule_id && x.period.from == job.period.from && x.period.to == job.period.to
                    && matches!(x.status, Status::Failed | Status::Stopped)).max_by_key(|x| x.seq) {
                job.retry_of = Some(prev.id.clone());
                job.attempt = prev.attempt + 1;
            }
            Ok(q.push(job, crate::auth::random_hex(8)))
        })?;
        self.report_pump();
        Ok(id)
    }

    /// `REPORT_SEND_NOW {kind?, period?}` (admin): a kind's mailed report for the current
    /// settings, at once. Without a period: the schedule's (previous month, previous week,
    /// yesterday, or the month so far); for a manual schedule, its manual period.
    /// `JOB_RUN report.schedule.<id>`: a created schedule's report, at once, for its own
    /// clusters, period and recipients (as `REPORT_SEND_NOW` is for the built-in one).
    pub(crate) fn report_send_now_created(self: &Arc<Self>, id: &str, caller: Option<&Caller>) -> Value {
        let Some((c, e)) = self.reports.created_view().into_iter().find(|(c, _)| c.job_id() == id || c.id == id) else {
            return bad("not_found", format!("no created schedule {id:?}"));
        };
        if let Some(p) = self.mail_effective().problem() {
            return bad("not_configured", p);
        }
        let ids = self.report_schedule_clusters(&e);
        if ids.is_empty() {
            return bad("bad_request", "no cluster to report on");
        }
        let by = who(caller);
        let p = rsched::send_now_period(&e, Clock::now());
        match self.report_queue_mailed_for(c.report, ids, p, &e, &by, Some(&c.id)) {
            Ok(jid) => {
                tracing::info!(target: "audit", user = %by, job = %jid, schedule = %c.id, "report schedule: send now");
                let q = self.reports.queue.lock();
                json!({ "ok": true, "job": q.get(&jid).map(|j| self.reports.view(j)), "runId": format!("report-{jid}") })
            }
            Err((k, m)) => bad(k, m),
        }
    }

    /// `JOB_RETRY report-<id>`: a failed or stopped report job queued again with the same
    /// clusters, dates, format, mail and options, `trigger: retry`, within the retry policy
    /// (`retry`: the attempt it would be and when it may start).
    pub(crate) fn report_retry(self: &Arc<Self>, id: &str, caller: Option<&Caller>, policy: &crate::jobs::controls::Overall) -> Value {
        let Some(j) = self.reports.snapshot().get(id).cloned() else { return bad("not_found", format!("no run report-{id}")) };
        if !matches!(j.status, Status::Failed | Status::Stopped) {
            return bad("bad_request", format!("only a failed or cancelled run is tried again; report-{id} is {:?}", j.status).to_lowercase());
        }
        if let Some(r) = crate::jobs::retry_refusal(j.attempt, j.ended_at.map(|t| t.max(0) as u64), policy, crate::fleet::now_ms()) {
            return r;
        }
        let by = who(caller);
        let mut n = Job::new(j.kind, j.cluster_ids.clone(), j.cluster_name.clone(), j.period.clone(), j.format, j.mail, &by, now_ms());
        n.cluster_id = j.cluster_id.clone();
        n.report = j.report;
        n.sheets = j.sheets.clone();
        n.collect_again = j.collect_again;
        n.options = j.options.clone();
        n.volume = j.volume.clone();
        n.schedule_id = j.schedule_id.clone();
        n.retry_of = Some(j.id.clone());
        n.attempt = j.attempt + 1;
        let queued = self.reports.with(|q| {
            q.room(&by, 1, usize::from(n.mail), now_ms())?;
            q.note_mailed(&by, usize::from(n.mail), now_ms());
            Ok::<String, (&'static str, String)>(q.push(n, crate::auth::random_hex(8)))
        });
        let nid = match queued {
            Ok(x) => x,
            Err((k, m)) => return bad(k, m),
        };
        self.report_pump();
        tracing::info!(target: "audit", user = %by, job = %nid, retry_of = %id, "report: retried");
        let q = self.reports.queue.lock();
        json!({ "ok": true, "runId": format!("report-{nid}"), "retryOf": format!("report-{id}"), "job": q.get(&nid).map(|j| self.reports.view(j)) })
    }

    pub(crate) fn report_send_now(self: &Arc<Self>, kind: ReportKind, msg: &Value, caller: Option<&Caller>) -> Value {
        let (e, _) = self.report_schedule_effective(kind);
        if e.to.is_empty() {
            return bad("bad_request", "no recipients: set them in this report's schedule");
        }
        if let Some(p) = self.mail_effective().problem() {
            return bad("not_configured", p);
        }
        let today = vsched::utc_day(now_ms());
        let parse = if kind == ReportKind::LogDelay { period::parse_log_delay } else { period::parse };
        let p = match msg.get("period").filter(|v| !v.is_null()) {
            Some(v) => match parse(v, today) {
                Ok(p) => p,
                Err(err) => return bad("bad_request", err),
            },
            // The schedule's period, from the UTC date like every period (the hour before, hourly).
            None => rsched::send_now_period(&e, Clock::now()),
        };
        let ids = self.report_schedule_clusters(&e);
        if ids.is_empty() {
            return bad("bad_request", "no cluster to report on");
        }
        let by = who(caller);
        let id = match self.report_queue_mailed(kind, ids, p, &e, &by) {
            Ok(id) => id,
            Err((k, message)) => return bad(k, message),
        };
        tracing::info!(target: "audit", user = %by, job = %id, report = kind.as_str(), "volume report: send now");
        let q = self.reports.queue.lock();
        json!({ "ok": true, "job": q.get(&id).map(|j| self.reports.view(j)), "runId": format!("report-{id}") })
    }

    /* ---------------------------------------- the timer ---------------------------------------- */

    /// Queued jobs after a restart, the 7-day prune, the mailed schedules and the daily hosts
    /// collection, once a minute. Hosted only; started by the bridge binary.
    pub fn start_report_timer(self: &Arc<Self>) {
        if !self.edition().schedules() || self.reports.data_dir().is_none() {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let clock = Clock::now();
                // From the instant: the hour a fall-back change repeats is told apart.
                core.hosts_tick(clock.local, clock.utc.and_utc().timestamp_millis()).await;
                core.report_tick(clock).await;
                core.ldr_tick().await;
            }
        });
        // No `user`: nobody asked. hosted-check counts audit lines that name one.
        tracing::info!(target: "audit", "volume report: timer started");
    }

    /// The day's scheduled collection has finished for every cluster the report covers (an
    /// unreachable one is not waited for: its run is skipped until it is back). The volume
    /// report waits for the daily volume run, the hosts report for the hosts collection; the
    /// indices report waits for nothing: it sends the listing held, saying when it was read.
    fn report_daily_collected(&self, kind: ReportKind, s: &ReportSchedule, local: NaiveDateTime) -> bool {
        let Some(store) = &self.volume.store else { return false };
        match kind {
            // The indices mail sends the listing held (never asks the cluster, docs/REPORTS.md); the
            // log delay report reads the built-in store as it is: neither waits for anything.
            ReportKind::Indices | ReportKind::LogDelay => true,
            ReportKind::Hosts => self.hosts_collected(s, local),
            ReportKind::Volume => {
                // Never past the close of today's volume window (docs/JOBS.md "Windows"): after it
                // nothing collects by itself until the retry window, and the mail keeps its own
                // schedule — a day not final yet is said so in it.
                if self.job_windows().main_over_today(crate::jobs::windows::Job::Volume, local) {
                    return true;
                }
                let today = day_key(local.date());
                self.report_schedule_clusters(s).iter().all(|id| {
                    self.volume_unreachable(id) || (store.read_state(id).tried_on(&today)
                        && !self.volume.runs.lock().get(id).is_some_and(|r| r.running))
                })
            }
        }
    }

    /// One tick at the given server local time (with the server's UTC offset at that time).
    /// Returns the mailed job queued, if a schedule was due (the first one, when several
    /// were). Public for the tests, which cannot wait for the 1st.
    #[doc(hidden)]
    pub async fn report_tick_at(self: &Arc<Self>, local: NaiveDateTime) -> Option<String> {
        self.report_tick(Clock::at_local(local)).await
    }

    async fn report_tick(self: &Arc<Self>, clock: Clock) -> Option<String> {
        use std::sync::atomic::Ordering;
        if self.reports.ticking.swap(true, Ordering::SeqCst) {
            return None;
        }
        struct Done<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _done = Done(&self.reports.ticking);
        self.report_pump();
        self.reports.prune_files(std::time::SystemTime::now());
        // config.txt changed a cadence or a time since the file last decided (it can only at
        // a start): the period whose moment passed is handled, as a save would do.
        // Written to the state file, which only this process writes; also where the old state
        // fields of report-schedule.json are migrated, on the first tick after an upgrade.
        {
            let reconciled = self.reports.with_schedule_state(|f| {
                let mut changed = false;
                for kind in ReportKind::ALL {
                    changed |= rsched::reconcile(f.get_mut(kind), crate::settings::get(), clock);
                }
                changed
            });
            match reconciled {
                Ok(true) => tracing::info!("volume report: config.txt changed a schedule; a period whose moment has passed counts as handled"),
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "volume report: the schedule could not be brought in line with config.txt; not sending, to avoid a late send");
                    return None;
                }
            }
        }
        // Stopped: nothing is marked, so the report goes out on the first tick after.
        if self.volume_stopped() {
            return None;
        }
        let mut first = None;
        for kind in ReportKind::ALL {
            // Paused or off (docs/JOBS.md): not marked, so a period still current when it is
            // resumed goes out then.
            if self.jobs.held(crate::jobs::mailed_id(kind)).is_some() {
                continue;
            }
            let (e, _) = self.report_schedule_effective(kind);
            let collected = e.schedule != Cadence::Daily || self.report_daily_collected(kind, &e, clock.local);
            let Some(p) = rsched::due(&e, clock, collected) else { continue };
            let ids = self.report_schedule_clusters(&e);
            if ids.is_empty() {
                continue;
            }
            // Remembered before the job runs: a send that brings the process down must not be
            // repeated by every restart.
            if let Err(err) = self.reports.with_schedule_state(|f| f.get_mut(kind).last_period = Some(rsched::period_key(&p))) {
                tracing::warn!(error = %err, "volume report: the schedule could not be marked; not sending, to avoid sending twice");
                continue;
            }
            tracing::info!(period = %p.label, clusters = ids.len(), report = kind.as_str(), "volume report: the mailed report is due");
            if let Ok(id) = self.report_queue_mailed(kind, ids, p, &e, SCHEDULE_BY) {
                first.get_or_insert(id);
            }
        }
        // The schedules people created (JOB_CREATE): the same rules, each its own state.
        for (c, e) in self.reports.created_view() {
            if self.jobs.held(&c.job_id()).is_some() {
                continue;
            }
            let collected = e.schedule != Cadence::Daily || self.report_daily_collected(c.report, &e, clock.local);
            let Some(p) = rsched::due(&e, clock, collected) else { continue };
            let ids = self.report_schedule_clusters(&e);
            if ids.is_empty() {
                continue;
            }
            if let Err(err) = self.reports.with_created_state(&c.id, |f| f.last_period = Some(rsched::period_key(&p))) {
                tracing::warn!(error = %err, schedule = %c.id, "report schedule: could not be marked; not sending, to avoid sending twice");
                continue;
            }
            tracing::info!(period = %p.label, clusters = ids.len(), report = c.report.as_str(), schedule = %c.id, "report schedule: due");
            if let Ok(id) = self.report_queue_mailed_for(c.report, ids, p, &e, SCHEDULE_BY, Some(&c.id)) {
                first.get_or_insert(id);
            }
        }
        first
    }
}

/// `UI_REPORT_MAIL_MAX_MB` when config.txt does not set it.
pub(super) const MAIL_MAX_MB_DEFAULT: u64 = 20;

const MAIL_FOOTER: &str = "The attachment has the period's days, months and breakdowns. Sizes are 1024-based \
(GB = 1024³ bytes); \"not measured\" marks a figure Elasticsearch could not report, and the breakdown's \
primary size per value is an estimate (est.).\n";
