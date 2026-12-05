//! Volume reports and the mail that carries them (docs/VOLUME.md "Reports and mail").
//!
//! ```text
//!   REPORT_RUN ──▶ one job per cluster ─┐                      ┌─▶ <data>/reports/<id>-volume-….xlsx
//!   schedule tick / REPORT_SEND_NOW ────┴▶ queue (mostAtOnce)   ┤      (REPORT_DOWNLOAD, 7 days)
//!                                          FIFO, jobs.json      └─▶ SMTP (mail.json + config.txt)
//!   a job:  collect the period's missing days (volume's collector, stoppable between days)
//!           → build the file (every figure from volume::derive) → mail it when asked
//! ```
//!
//! * `jobs` — the queue's rules, pure; `period` — which days; `schedule` — the mailed
//!   report's settings and when it is due; `build` — sheets and CSV from `volume::derive`;
//!   `xlsx`/`zip` — the file format; `mail` — the mail server and one SMTP session.
//! * Nothing here writes to a cluster: a job only reads, through the collector, under the
//!   same rules as the daily run (Background class, the emergency stop, one request at a
//!   time per cluster, at most two clusters collecting at once).
//! * The timer (queued jobs after a restart, the 7-day prune, the mailed schedule) exists
//!   only on hosted and is started by the bridge binary, like the volume timer.
//!
//! The emergency stop: a job that meets it fails, saying so — it does not sit in a slot
//! waiting for an end nobody has announced. Run it again when the stop is over. A job whose
//! period the record already holds in full (every day final, gone from the cluster, or
//! never there) asks the cluster nothing, so it is built under the stop too. The mailed
//! schedule does not fail: it is simply not due while the stop is on, and goes out on the
//! first tick after; a scheduled job the stop (or a restart) cuts short gives its period
//! back to the schedule, so that tick tries it again.

pub mod about;
pub mod build;
pub mod control;
pub mod created;
pub mod hosts;
pub mod indices;
pub mod jobs;
pub mod late_xlsx;
pub mod mail;
pub mod period;
pub mod schedule;
pub mod xlsx;
pub mod zip;
mod late_job;
mod logdelay_job;
mod run;
mod run_types;
pub(crate) use run::job_view;

use crate::volume::store::write_atomic;
use jobs::{Job, Kind, Queue};
use schedule::{LastSent, Retry, ScheduleFile, StateFile};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const JOBS_FILE: &str = "jobs.json";
/// Who the schedule's jobs and mails are by: nobody asked.
pub const SCHEDULE_BY: &str = "(schedule)";
/// Why a scheduled mail's cluster was not asked (docs/JOBS.md "Windows", owner's decision
/// 2026-12-04): a scheduled mail never collects; it sends what is held, and the file and the mail
/// name, per cluster and day, what is missing or not final. A person's Send now may still collect.
pub const SCHEDULED_SENDS_HELD: &str =
    "a scheduled mail never asks the cluster (collections run in their windows): it sends what is already held";

/// Whether a report job may ask the cluster: every job but the schedule's own.
pub(crate) fn may_collect(by: &str) -> bool {
    by != SCHEDULE_BY
}
/// Days a report file is kept in `<data>/reports/`.
pub const KEEP_FILE_DAYS: u64 = 7;
/// The largest file `REPORT_DOWNLOAD` hands back through the message API (base64).
pub const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// The core's handle on reports: the queue and where its files are.
pub struct Reports {
    data: Option<PathBuf>,
    /// This process runs the reports (role `worker` or `all`) and so writes `jobs.json` and the
    /// schedules' state. In role `core` both are another process's: read from disk, never
    /// written (docs/WORKER.md, "Who owns what").
    writer: bool,
    pub(crate) queue: parking_lot::Mutex<Queue>,
    /// One tick at a time.
    pub(crate) ticking: std::sync::atomic::AtomicBool,
    /// One read-modify-write of `mail.json` or `report-schedule.json` at a time.
    pub(crate) settings_lock: parking_lot::Mutex<()>,
    /// Writes `jobs.json` off the caller's thread (`save`).
    queue_writer: Arc<Writer>,
    /// Report builds and day-file work run on blocking threads, at most this many at once
    /// (`REPORT_CPU_SLOTS`, 1..2): never on a worker of the runtime that serves the pages.
    pub(crate) cpu: Arc<tokio::sync::Semaphore>,
    /// Clusters an indices or hosts collection reads at once (`UI_REPORT_CLUSTERS_AT_ONCE`).
    pub(crate) collecting: Arc<tokio::sync::Semaphore>,
    /// Clusters whose hosts collection runs now (the timer's or a job's).
    pub(crate) hosts_running: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// The timer's attempts per cluster today: (local day, attempts, last at ms). Kept in
    /// `<data>/job-runs/hosts-tries.json` too, so a restart does not reset the three a day.
    pub(crate) hosts_attempts: parking_lot::Mutex<std::collections::HashMap<String, (String, u32, i64)>>,
    /// The busy waits the timer met per cluster today: (local day, waits). The second in a day
    /// moves the cluster to its quietest hour (docs/JOBS.md "Quiet hours"). In memory.
    pub(crate) hosts_deferrals: parking_lot::Mutex<std::collections::HashMap<String, (String, u32)>>,
    /// A cluster moved to its quietest hour: when (server local time) the timer may start it
    /// again. In memory.
    pub(crate) hosts_quiet: parking_lot::Mutex<std::collections::HashMap<String, chrono::NaiveDateTime>>,
    /// Held day files that are final, or cannot be read again without losing what they hold
    /// (cluster, day): not looked into again. In memory.
    pub(crate) hosts_settled: parking_lot::Mutex<std::collections::HashSet<(String, String)>>,
    /// Held day files not final for a cause that can clear (an index closed or red now): not read
    /// once more before this time (epoch ms), so the older days get their turn. In memory.
    pub(crate) hosts_waiting: parking_lot::Mutex<std::collections::HashMap<(String, String), i64>>,
    /// The waits before a failed page is asked again (2 s, 10 s, 30 s); the tests shorten them.
    pub(crate) backoff_ms: parking_lot::Mutex<[u64; 3]>,
    /// The hosts job watchdog in ms instead of `UI_REPORT_HOSTS_MAX_MINUTES` (the tests).
    pub(crate) watchdog_ms: parking_lot::Mutex<Option<u64>>,
}

/// Blocking threads for report work (`REPORT_CPU_SLOTS`, default 1, at most 2).
fn cpu_slots() -> usize {
    crate::settings::get().text("REPORT_CPU_SLOTS").and_then(|v| v.parse().ok()).unwrap_or(1usize).clamp(1, 2)
}

/// Clusters collected at once by the indices and hosts reports (`UI_REPORT_CLUSTERS_AT_ONCE`).
fn clusters_at_once() -> usize {
    crate::settings::get().text("UI_REPORT_CLUSTERS_AT_ONCE").and_then(|v| v.parse().ok())
        .unwrap_or(control::DEFAULT_CLUSTERS_AT_ONCE).clamp(1, 8)
}

/// The queue file's writer: one thread at a time, the latest body only. The queue changes
/// on every promotion, end and stop — from async code, under the queue's lock — so a write
/// is handed over here instead of being made where the change is: no worker of the async
/// runtime waits on the disk, and a burst of changes is one write of the last state. The
/// thread exists only while there is something to write. The job run log (`crate::jobs`)
/// writes its files the same way.
#[derive(Default)]
pub(crate) struct Writer {
    state: parking_lot::Mutex<WriterState>,
    idle: parking_lot::Condvar,
}

#[derive(Default)]
struct WriterState {
    pending: Option<(PathBuf, Vec<u8>)>,
    running: bool,
}

impl Writer {
    pub(crate) fn hand(self: &Arc<Self>, path: PathBuf, body: Vec<u8>) {
        let mut st = self.state.lock();
        st.pending = Some((path, body));
        if st.running {
            return;
        }
        st.running = true;
        drop(st);
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("report-queue-writer".into()).spawn(move || me.drain());
        if spawned.is_err() {
            // No thread to be had: write here rather than not at all.
            self.drain();
        }
    }

    fn drain(&self) {
        loop {
            let next = {
                let mut st = self.state.lock();
                match st.pending.take() {
                    Some(n) => n,
                    None => {
                        st.running = false;
                        self.idle.notify_all();
                        return;
                    }
                }
            };
            if let Err(e) = write_atomic(&next.0, &next.1) {
                tracing::warn!(error = %e, file = %next.0.display(), "a file could not be written");
            }
        }
    }

    /// Wait until everything handed over is on disk.
    pub(crate) fn flush(&self) {
        let mut st = self.state.lock();
        while st.running || st.pending.is_some() {
            self.idle.wait(&mut st);
        }
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.queue_writer.flush();
    }
}

/// A job's file on the server (`Reports::file_on_server`).
#[derive(Debug)]
pub(crate) enum FileOnServer {
    /// There: its path and size.
    Kept(PathBuf, u64),
    /// Not there, in a reports folder that can be read: pruned after `KEEP_FILE_DAYS`.
    Removed,
    /// Cannot tell (no data directory, the folder gone or unreadable): why.
    Unknown(String),
}

impl Reports {
    /// Load the queue; whatever was running when the process ended is marked failed, and a
    /// mailed job among them is recorded as the schedule's last send (not sent) — giving its
    /// period back to the schedule when its mail had not begun.
    pub fn open(data_dir: Option<&Path>, writer: bool) -> Reports {
        let data = data_dir.map(Path::to_path_buf);
        let mut q: Queue = data.as_ref()
            .and_then(|d| std::fs::read(d.join("reports").join(JOBS_FILE)).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let now = crate::fleet::now_ms() as i64;
        // Role core: the queue is the worker's, as it last wrote it; nothing is marked here.
        let failed = if writer { q.restarted(now) } else { vec![] };
        let tries = match (&data, writer) {
            (Some(d), true) => crate::jobs::load_hosts_tries(d),
            _ => Default::default(),
        };
        let r = Reports { data, writer, queue: parking_lot::Mutex::new(Queue::default()), ticking: Default::default(),
                          settings_lock: Default::default(), queue_writer: Default::default(),
                          cpu: Arc::new(tokio::sync::Semaphore::new(cpu_slots())),
                          collecting: Arc::new(tokio::sync::Semaphore::new(clusters_at_once())),
                          hosts_running: Default::default(),
                          // The tries the hosts collection made today, as its process last wrote them
                          // (only the process that runs it reads them back).
                          hosts_attempts: parking_lot::Mutex::new(tries),
                          hosts_deferrals: Default::default(), hosts_quiet: Default::default(), hosts_settled: Default::default(),
                          hosts_waiting: Default::default(),
                          backoff_ms: parking_lot::Mutex::new([2_000, 10_000, 30_000]), watchdog_ms: Default::default() };
        if !failed.is_empty() {
            tracing::warn!(jobs = failed.len(), "volume report: jobs running when the core stopped were marked failed");
            r.save(&q);
            for j in failed.iter().filter(|j| j.kind == Kind::Mailed) {
                let (error, retry) = match j.mail_started_at {
                    Some(_) => ("the server restarted while the mail was being sent: it may have gone out, so it is not sent again".to_string(), Retry::No),
                    None => (jobs::RESTARTED.to_string(), Retry::Restart),
                };
                r.mailed_ended(j, LastSent { at: now, to: 0, ok: false, error: Some(error) }, retry);
            }
        }
        *r.queue.lock() = q;
        r
    }

    /// A mailed job ended: record it as the schedule's last send, and — for a job of the
    /// schedule's own that did not send — give its period back when `retry` says so (the
    /// emergency stop; a restart before the mail, once). Returns whether the period was given
    /// back. `REPORT_SEND_NOW` jobs are recorded but never give a period back: the schedule
    /// did not queue them.
    pub(crate) fn mailed_ended(&self, job: &Job, last: LastSent, retry: Retry) -> bool {
        let key = schedule::period_key(&job.period);
        let done = match &job.schedule_id {
            // A created schedule's job: its own state, never the built-in schedule's.
            Some(sid) => self.with_created_state(sid, |f| {
                f.last_sent = Some(last);
                job.by == SCHEDULE_BY && schedule::give_back(f, &key, retry)
            }),
            None => self.with_schedule_state(|file| {
                let f = file.get_mut(job.report);
                f.last_sent = Some(last);
                job.by == SCHEDULE_BY && schedule::give_back(f, &key, retry)
            }),
        };
        let back = match done {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "volume report: the last send could not be recorded");
                return false;
            }
        };
        if back {
            tracing::info!(period = %job.period.label, retry = ?retry, "volume report: the scheduled report was not sent; the next tick tries again");
        }
        back
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.data.as_deref()
    }

    /// Whether this process writes the queue and the schedules' state (role worker or all).
    pub fn writer(&self) -> bool {
        self.writer
    }

    /// The queue as it stands: the one held here when this process runs it, else `jobs.json`
    /// as the worker last wrote it (read again once if it was mid-rename).
    pub fn snapshot(&self) -> Queue {
        if self.writer {
            return self.queue.lock().clone();
        }
        self.dir().and_then(|d| crate::worker::read_json_retry::<Queue>(&d.join(JOBS_FILE)).ok().flatten()).unwrap_or_default()
    }

    /* ------------------------------- the schedules: settings and state ------------------------------- */

    /// `report-schedule.json` as written (the settings, and before 0.3.54 the state too).
    pub(crate) fn schedule_settings(&self) -> ScheduleFile {
        self.data.as_ref().and_then(|d| crate::worker::read_json_retry::<ScheduleFile>(&d.join(schedule::FILE)).ok().flatten())
            .unwrap_or_default()
    }

    /// `report-schedule-state.json`, when it exists.
    pub(crate) fn schedule_state(&self) -> Option<StateFile> {
        self.data.as_ref().and_then(|d| crate::worker::read_json_retry::<StateFile>(&d.join(schedule::STATE_FILE)).ok().flatten())
    }

    /// The schedules as every decision reads them: settings with the state over them.
    pub(crate) fn schedule_view(&self) -> ScheduleFile {
        schedule::merge(&self.schedule_settings(), self.schedule_state().as_ref())
    }

    /// Change the schedules' state (the last send, the last period, the retries, what was in
    /// force) and write the state file. Only the process that runs the reports does.
    pub(crate) fn with_schedule_state<R>(&self, f: impl FnOnce(&mut ScheduleFile) -> R) -> Result<R, String> {
        if !self.writer {
            return Err("the schedules' state is the report worker's".into());
        }
        let _g = self.settings_lock.lock();
        let held = self.schedule_state();
        let mut view = schedule::merge(&self.schedule_settings(), held.as_ref());
        let out = f(&mut view);
        // Written when it changed — or when there is no state file yet: the migration of the
        // fields report-schedule.json kept before 0.3.54.
        let next = schedule::state_of(&view);
        if held.as_ref() != Some(&next) {
            self.write_json(schedule::STATE_FILE, &next)?;
        }
        Ok(out)
    }

    /// The schedules people created (`JOB_CREATE`), as the core last wrote them.
    pub(crate) fn created_settings(&self) -> created::CreatedFile {
        self.data.as_ref().and_then(|d| crate::worker::read_json_retry::<created::CreatedFile>(&d.join(created::FILE)).ok().flatten())
            .unwrap_or_default().normalised()
    }

    /// The created schedules' state, as the process that runs the reports last wrote it.
    pub(crate) fn created_state(&self) -> created::CreatedState {
        self.data.as_ref().and_then(|d| crate::worker::read_json_retry::<created::CreatedState>(&d.join(created::STATE_FILE)).ok().flatten())
            .unwrap_or_default()
    }

    /// Every created schedule with its state over it.
    pub(crate) fn created_view(&self) -> Vec<(created::Created, schedule::ReportSchedule)> {
        let st = self.created_state();
        self.created_settings().schedules.into_iter().map(|c| {
            let e = created::merged(&c, Some(&st));
            (c, e)
        }).collect()
    }

    /// Change one created schedule's state (its last period, its last send) and write it. Only
    /// the process that runs the reports does; the state of a schedule no longer there goes.
    pub(crate) fn with_created_state<R>(&self, id: &str, f: impl FnOnce(&mut schedule::ReportSchedule) -> R) -> Result<R, String> {
        if !self.writer {
            return Err("the schedules' state is the report worker's".into());
        }
        let _g = self.settings_lock.lock();
        let settings = self.created_settings();
        let c = settings.get(id).ok_or_else(|| format!("no created schedule {id}"))?;
        let mut st = self.created_state();
        let mut e = created::merged(c, Some(&st));
        let out = f(&mut e);
        st.states.insert(c.id.clone(), schedule::ScheduleState::of(&e));
        st.states.retain(|k, _| settings.schedules.iter().any(|x| &x.id == k));
        self.write_json(created::STATE_FILE, &st)?;
        Ok(out)
    }

    /// Write the created schedules (the core's: `JOB_CREATE`, `JOB_DELETE`).
    pub(crate) fn write_created(&self, file: &created::CreatedFile) -> Result<(), String> {
        let _g = self.settings_lock.lock();
        self.write_json(created::FILE, file)
    }

    /// Write the settings (`REPORT_SCHEDULE_SET`), without the state fields once the state file
    /// exists. Role all migrates the old fields into the state first; role core, which never
    /// writes the state, leaves them for the worker to migrate.
    pub(crate) fn write_schedule_settings(&self, file: &ScheduleFile) -> Result<(), String> {
        let mut out = file.clone();
        let state_exists = self.data.as_ref().is_some_and(|d| d.join(schedule::STATE_FILE).exists());
        if !state_exists && self.writer {
            let before = self.schedule_settings();
            self.write_json(schedule::STATE_FILE, &schedule::state_of(&schedule::merge(&before, None)))?;
        }
        if state_exists || self.writer {
            schedule::strip_state(&mut out);
        }
        self.write_json(schedule::FILE, &out)
    }

    pub fn dir(&self) -> Option<PathBuf> {
        self.data.as_ref().map(|d| d.join("reports"))
    }

    /// Write the queue (tmp + rename, 0600), compact, by the writer thread: the caller only
    /// serialises it. A failure is logged, not fatal: the queue in memory is still right,
    /// and the next change writes it again.
    pub(crate) fn save(&self, q: &Queue) {
        if !self.writer {
            return;
        }
        let Some(dir) = self.dir() else { return };
        let body = match serde_json::to_vec(q) {
            Ok(b) => b,
            Err(e) => return tracing::warn!(error = %e, "volume report: the queue could not be serialised"),
        };
        self.queue_writer.hand(dir.join(JOBS_FILE), body);
    }

    /// Wait until the queue's last change is on disk.
    pub fn flush(&self) {
        self.queue_writer.flush();
    }

    /// Change the queue and write it.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut Queue) -> R) -> R {
        let mut q = self.queue.lock();
        let out = f(&mut q);
        self.save(&q);
        out
    }

    /// Where a job's file lives: `<data>/reports/<job id>-<name>`. The id is ours (hex);
    /// the name is built from a sanitised cluster id.
    pub(crate) fn file_path(&self, job_id: &str, name: &str) -> Option<PathBuf> {
        let ok = !job_id.is_empty() && job_id.bytes().all(|b| b.is_ascii_alphanumeric())
            && !name.contains(['/', '\\']) && !name.starts_with('.');
        ok.then(|| self.dir()).flatten().map(|d| d.join(format!("{job_id}-{name}")))
    }

    /// A job's file as it is on the server now. The one check behind REPORT_JOBS' `fileKept` and
    /// REPORT_DOWNLOAD's "removed": one `metadata` call, the file is not read. Removed only when
    /// the file is not there in a reports folder that can be read: no data directory, a folder
    /// gone or unreadable (a lost volume, a permission) is not known, and must not read
    /// "Removed · kept 7 days".
    pub(crate) fn file_on_server(&self, job_id: &str, name: &str) -> FileOnServer {
        let Some(dir) = self.dir() else { return FileOnServer::Unknown("no data directory".into()) };
        let Some(path) = self.file_path(job_id, name) else { return FileOnServer::Unknown("not a report file name".into()) };
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => FileOnServer::Kept(path, m.len()),
            Ok(_) => FileOnServer::Unknown("not a file".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::read_dir(&dir) {
                Ok(_) => FileOnServer::Removed,
                Err(e) => FileOnServer::Unknown(format!("the reports folder cannot be read: {e}")),
            },
            Err(e) => FileOnServer::Unknown(e.to_string()),
        }
    }

    /// A job as the pages see it (`job_view`) and, for a job with a file, whether that file is
    /// still on the server (`fileKept`): a finished job outlives its file, which is pruned after
    /// `KEEP_FILE_DAYS`, and a list that offered Download for it would offer a file not there.
    /// Not known (`FileOnServer::Unknown`): no `fileKept` at all, and the list says nothing either way.
    pub(crate) fn view(&self, j: &Job) -> serde_json::Value {
        let mut v = job_view(j);
        if let (Some(f), Some(o)) = (&j.file, v.as_object_mut()) {
            match self.file_on_server(&j.id, &f.name) {
                FileOnServer::Kept(..) => { o.insert("fileKept".into(), serde_json::json!(true)); }
                FileOnServer::Removed => { o.insert("fileKept".into(), serde_json::json!(false)); }
                FileOnServer::Unknown(_) => {}
            }
        }
        v
    }

    /// Remove report files older than `KEEP_FILE_DAYS` (by modification time). The queue
    /// file and anything that is not a regular file are left alone.
    pub(crate) fn prune_files(&self, now: std::time::SystemTime) -> usize {
        let Some(dir) = self.dir() else { return 0 };
        let max_age = std::time::Duration::from_secs(KEEP_FILE_DAYS * 86_400);
        let mut n = 0;
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name == JOBS_FILE || name.ends_with(".tmp") {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age > max_age);
            if old && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
        n
    }

    pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(&self, file: &str) -> T {
        self.data.as_ref().and_then(|d| std::fs::read(d.join(file)).ok())
            .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub(crate) fn write_json<T: serde::Serialize>(&self, file: &str, v: &T) -> Result<(), String> {
        let d = self.data.as_ref().ok_or("no data directory")?;
        write_atomic(&d.join(file), &serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jobs::{Format, Job, Kind};
    use schedule::ReportSchedule;

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir().join(format!("ep-reports-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn the_queue_is_kept_private_and_a_restart_fails_what_ran() {
        let d = tmp();
        let r = Reports::open(Some(&d), true);
        let p: period::Period = serde_json::from_value(serde_json::json!({ "from": "2026-10-01", "to": "2026-10-01", "label": "x" })).unwrap();
        r.with(|q| {
            q.push(Job::new(Kind::Cluster, vec!["a".into()], "a".into(), p.clone(), Format::Xlsx, false, "ann", 1), "j1".into());
            q.push(Job::new(Kind::Cluster, vec!["b".into()], "b".into(), p.clone(), Format::Xlsx, false, "ann", 1), "j2".into());
            q.promote(2);
            q.concurrency = 3;
        });
        r.flush();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let f = d.join("reports").join(JOBS_FILE);
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let again = Reports::open(Some(&d), true);
        let q = again.queue.lock();
        assert_eq!(q.get("j1").unwrap().status, jobs::Status::Failed);
        assert_eq!(q.get("j1").unwrap().error.as_deref(), Some("the server restarted"));
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn queue_writes_leave_the_caller_and_the_last_state_wins() {
        let d = tmp();
        let r = Reports::open(Some(&d), true);
        let p: period::Period = serde_json::from_value(serde_json::json!({ "from": "2026-10-01", "to": "2026-10-01", "label": "x" })).unwrap();
        // The writer thread is busy with the directory: the caller does not wait for it.
        for i in 0..200 {
            r.with(|q| q.push(Job::new(Kind::Cluster, vec!["a".into()], "a".into(), p.clone(), Format::Xlsx, false, "ann", i), format!("j{i}")));
        }
        r.flush();
        let text = std::fs::read_to_string(d.join("reports").join(JOBS_FILE)).unwrap();
        assert!(!text.contains("\n  "), "compact, not pretty");
        let back: Queue = serde_json::from_str(&text).unwrap();
        assert_eq!(back.jobs.len(), 200, "the last state is the one on disk");
        drop(r);
        std::fs::remove_dir_all(d).ok();
    }

    fn mailed_job(by: &str, mail_started: bool) -> Job {
        let p: period::Period = serde_json::from_value(serde_json::json!({ "from": "2026-10-01", "to": "2026-10-31", "label": "2026-10" })).unwrap();
        let mut j = Job::new(Kind::Mailed, vec!["a".into()], "a".into(), p, Format::Xlsx, true, by, 1);
        j.mail_started_at = mail_started.then_some(5);
        j
    }

    #[test]
    fn a_restart_records_a_mailed_job_and_gives_its_period_back_once() {
        let key = "2026-10-01..2026-10-31";
        for (by, started, back) in [(SCHEDULE_BY, false, true), (SCHEDULE_BY, true, false), ("root", false, false)] {
            let d = tmp();
            let r = Reports::open(Some(&d), true);
            // A file written before 0.3.54: one schedule, its state inside.
            let sched = ReportSchedule { last_period: Some(key.into()), ..ReportSchedule::default() };
            r.write_json(schedule::FILE, &sched).unwrap();
            r.with(|q| {
                q.push(mailed_job(by, started), "m1".into());
                q.promote(2);
            });
            drop(r);
            let again = Reports::open(Some(&d), true);
            // The single schedule written before 0.3.54 was read as the volume report's.
            let f = again.schedule_view().volume;
            assert!(d.join(schedule::STATE_FILE).exists(), "the state went to its own file");
            let last = f.last_sent.clone().expect("recorded");
            assert!(!last.ok, "{last:?}");
            assert_eq!(f.last_period.is_none(), back, "by {by}, mail started {started}: {f:?}");
            if started {
                assert!(last.error.unwrap().contains("may have gone out"));
            } else {
                assert_eq!(last.error.as_deref(), Some(jobs::RESTARTED));
            }
            drop(again);
            if back {
                // Queued again, running at the next restart: not given back a second time.
                let r = Reports::open(Some(&d), true);
                r.with_schedule_state(|sf| sf.volume.last_period = Some(key.into())).unwrap();
                r.with(|q| {
                    q.push(mailed_job(by, false), "m2".into());
                    q.promote(3);
                });
                drop(r);
                let third = Reports::open(Some(&d), true);
                let f = third.schedule_view().volume;
                assert_eq!(f.last_period.as_deref(), Some(key), "once per period: {f:?}");
            }
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[test]
    fn files_are_pruned_after_seven_days_and_names_cannot_escape() {
        let d = tmp();
        let r = Reports::open(Some(&d), true);
        let dir = r.dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let f = r.file_path("abc123", "volume-x.xlsx").unwrap();
        std::fs::write(&f, b"x").unwrap();
        std::fs::write(dir.join(JOBS_FILE), b"{}").unwrap();
        let now = std::time::SystemTime::now();
        assert_eq!(r.prune_files(now), 0, "fresh");
        assert_eq!(r.prune_files(now + std::time::Duration::from_secs(8 * 86_400)), 1, "a week and a day later");
        assert!(!f.exists() && dir.join(JOBS_FILE).exists(), "the queue file is never pruned");
        assert!(r.file_path("../x", "a").is_none());
        assert!(r.file_path("abc", "../../etc/passwd").is_none());
        assert!(r.file_path("abc", ".hidden").is_none());
        assert!(Reports::open(None, true).file_path("abc", "a").is_none(), "no data directory: no files");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_job_lists_whether_its_file_is_still_kept() {
        let d = tmp();
        let r = Reports::open(Some(&d), true);
        std::fs::create_dir_all(r.dir().unwrap()).unwrap();
        let p: period::Period = serde_json::from_value(serde_json::json!({ "from": "2026-11-12", "to": "2026-11-12", "label": "x" })).unwrap();
        let mut done = Job::new(Kind::Cluster, vec!["a".into()], "a".into(), p.clone(), Format::Xlsx, false, "ann", 1);
        done.id = "abc123".into();
        done.status = jobs::Status::Done;
        done.file = Some(jobs::FileRef { name: "volume-a.xlsx".into(), bytes: 1 });
        let f = r.file_path("abc123", "volume-a.xlsx").unwrap();
        std::fs::write(&f, b"x").unwrap();
        assert_eq!(r.view(&done)["fileKept"], serde_json::json!(true), "the file is on disk");
        assert!(matches!(r.file_on_server("abc123", "volume-a.xlsx"), FileOnServer::Kept(_, 1)));
        // Pruned after KEEP_FILE_DAYS: the job stays listed, its file does not.
        assert_eq!(r.prune_files(std::time::SystemTime::now() + std::time::Duration::from_secs((KEEP_FILE_DAYS + 1) * 86_400)), 1);
        let v = r.view(&done);
        assert_eq!(v["fileKept"], serde_json::json!(false), "pruned: {v}");
        assert_eq!(v["file"]["name"], "volume-a.xlsx", "the job still names the file it made");
        assert!(matches!(r.file_on_server("abc123", "volume-a.xlsx"), FileOnServer::Removed), "REPORT_DOWNLOAD's check says the same");
        // A job with no file says nothing about one.
        let queued = Job::new(Kind::Cluster, vec!["a".into()], "a".into(), p, Format::Xlsx, false, "ann", 2);
        assert!(r.view(&queued).get("fileKept").is_none());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn a_file_on_a_lost_or_missing_volume_is_not_called_removed() {
        let p: period::Period = serde_json::from_value(serde_json::json!({ "from": "2026-11-12", "to": "2026-11-12", "label": "x" })).unwrap();
        let mut done = Job::new(Kind::Cluster, vec!["a".into()], "a".into(), p, Format::Xlsx, false, "ann", 1);
        done.id = "abc123".into();
        done.status = jobs::Status::Done;
        done.file = Some(jobs::FileRef { name: "volume-a.xlsx".into(), bytes: 1 });
        // No data directory: nothing is known about the file.
        let none = Reports::open(None, false);
        let v = none.view(&done);
        assert!(v.get("fileKept").is_none(), "no data directory: {v}");
        assert!(matches!(none.file_on_server("abc123", "volume-a.xlsx"), FileOnServer::Unknown(_)));
        // The reports folder itself gone (a lost volume): not known either, not "removed".
        let d = tmp();
        let r = Reports::open(Some(&d), true);
        std::fs::create_dir_all(r.dir().unwrap()).unwrap();
        std::fs::write(r.file_path("abc123", "volume-a.xlsx").unwrap(), b"x").unwrap();
        r.flush();
        std::fs::remove_dir_all(r.dir().unwrap()).unwrap();
        let v = r.view(&done);
        assert!(v.get("fileKept").is_none(), "reports folder gone: {v}");
        assert!(matches!(r.file_on_server("abc123", "volume-a.xlsx"), FileOnServer::Unknown(_)));
        // The folder there and readable, the file not: removed.
        std::fs::create_dir_all(r.dir().unwrap()).unwrap();
        assert_eq!(r.view(&done)["fileKept"], serde_json::json!(false));
        std::fs::remove_dir_all(d).ok();
    }
}
