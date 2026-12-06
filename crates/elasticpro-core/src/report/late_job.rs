//! Log Delay › Reports (docs/LOGDELAY.md "Reports"): the date-wise and weekly reports of the
//! devices late, and the cluster delay % trend — all read from the built-in store's day files
//! (`logdelay::late`, `logdelay::late_io`), no cluster asked.
//!
//! The schedule (hosted, the report timer's process): the date-wise report of a day at 01:00 IST
//! the day after, the weekly one (Thu 00:00 → Thu 00:00 IST) on the Friday after it at 01:00 IST —
//! each only once its period is final (`late_io::final_day`: over, settled, and no measurement run
//! begun inside it still writing). A period is marked handled only once its file is kept; a build
//! that fails is tried again after the retry waits; a period missed while the server was down is
//! built late, up to `CATCH_UP_DAYS` back, and says so. The very first tick sets where the
//! schedule starts and builds nothing, so an upgrade mails nobody.
//!
//! Mail: a scheduled build is mailed to the log delay report's recipients only while that
//! report's mailed schedule is on and has recipients (else its mail state is "off", said why).
//! The mail state is kept apart from the build (`MailState`) and written before each try; a
//! send-once marker (`<dir>/mail/<kind>-<period>.<try>`, created exclusively) makes sure two
//! processes, or a restart, never send one try twice. The index is locked across processes
//! (`index.lock`), and a scheduled build that finds its period kept meanwhile is dropped. A failed mail is tried again on later ticks after the retry
//! waits. A build a person asks for ("+ Generate new report") is kept, never mailed; one of a
//! period not final is kept as "so far, until HH:MM IST — not final" and never marks the period
//! built.

use super::late_xlsx::{self, Built};
use super::run::now_ms;
use super::xlsx;
use crate::auth::{Caller, Role};
use crate::bridge::Core;
use crate::jobs::{self, Outcome, Trigger};
use crate::logdelay::late::{self, ClusterDay, Count, DayDigest, DayFacts, Masks, Switches};
use crate::logdelay::late_io::{self, Budget};
use crate::logdelay::levels::Levels;
use crate::logdelay::store::Store;
use crate::logdelay::{levels_for, thresholds_in_config};
use super::jobs::ReportKind;
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where the kept files and their index live, beside (not inside) the measurement store, so
/// the store's sizes never count them as a cluster.
pub const DIR: &str = crate::logdelay::late_io::REPORTS_DIR;
const INDEX: &str = "index.json";
/// Days a built report is kept; older ones are removed, file and entry.
pub const KEEP_DAYS: i64 = 90;
/// How far back the schedule builds a period it missed (the server was down at its time).
pub const CATCH_UP_DAYS: i64 = 7;
/// A scheduled build this long after its time is "built late" (its mail says so).
const LATE_AFTER_MS: i64 = 60 * 60_000;
/// A mail try still marked "sending" this long after it began was cut off (the process stopped):
/// it may have gone, so it is not sent again.
const MAIL_LEASE_MS: i64 = 15 * 60_000;
/// When the send-once marker could not be written, the mail waits this long before it is tried
/// again (nothing was sent): not every minute with the same words. Each time again in a row the
/// wait doubles, up to `MARKER_RETRY_MAX_MS` (`marker_wait`).
const MARKER_RETRY_MS: i64 = 5 * 60_000;
/// The longest wait between two tries whose marker could not be written: a disk that keeps
/// refusing makes, for each waiting mail, about sixteen failed runs in the first day (at 0, 5, 15,
/// 35, 75 and 155 minutes, then every 2 hours) and twelve a day after, each saying why, not 288.
const MARKER_RETRY_MAX_MS: i64 = 2 * 60 * 60_000;

/// The wait after the `n`th try in a row whose marker could not be written (n ≥ 1): 5, 10, 20,
/// 40, 80 minutes, then 2 hours.
fn marker_wait(n: u32) -> i64 {
    (MARKER_RETRY_MS << n.saturating_sub(1).min(5)).min(MARKER_RETRY_MAX_MS)
}
/// How long a trend answer may spend reading days it has no digest of yet.
const TREND_BUDGET_MS: u64 = 8_000;
/// Undigested days the timer reads per cluster per tick, so the trend's first look is quick.
const BACKFILL_PER_TICK: usize = 2;
/// A scheduled build that found its period kept by another process meanwhile.
const ALREADY_BUILT: &str = "already built by another process";
/// The place a kept report is downloaded from, in mails and messages.
const WHERE_KEPT: &str = "Log Delay › Reports › All reports";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Which {
    Datewise,
    Weekly,
}

impl Which {
    fn of(s: &str) -> Option<Which> {
        match s {
            "datewise" | "date-wise" | "day" => Some(Which::Datewise),
            "weekly" | "week" => Some(Which::Weekly),
            _ => None,
        }
    }
    fn job(self) -> &'static str {
        match self {
            Which::Datewise => jobs::LOGDELAY_REPORT_DATEWISE,
            Which::Weekly => jobs::LOGDELAY_REPORT_WEEKLY,
        }
    }
    fn key(self) -> &'static str {
        match self {
            Which::Datewise => "datewise",
            Which::Weekly => "weekly",
        }
    }
    fn step_days(self) -> i64 {
        match self {
            Which::Datewise => 1,
            Which::Weekly => 7,
        }
    }
    /// The newest period whose build time has come.
    fn latest(self, now: i64) -> NaiveDate {
        match self {
            Which::Datewise => late::latest_datewise(now),
            Which::Weekly => late::latest_weekly(now),
        }
    }
    fn build_at(self, p: NaiveDate) -> i64 {
        match self {
            Which::Datewise => late::datewise_build_at(p),
            Which::Weekly => late::weekly_build_at(p),
        }
    }
    /// The period's last day (its own day; the week's Wednesday).
    fn last_day(self, p: NaiveDate) -> NaiveDate {
        p + Duration::days(self.step_days() - 1)
    }
    fn what(self) -> &'static str {
        match self {
            Which::Datewise => "Date-wise",
            Which::Weekly => "Weekly",
        }
    }
}

/// Tests: the next build for a data directory fails with this text (a disk that refuses, …).
static FAIL_NEXT: parking_lot::Mutex<Vec<(PathBuf, String)>> = parking_lot::Mutex::new(Vec::new());

fn failing_for_tests(data: &Path) -> Option<String> {
    let mut f = FAIL_NEXT.lock();
    f.iter().position(|(p, _)| p == data).map(|i| f.remove(i).1)
}

/// Whether a period's measurements are final (`late_io::final_day` of its last day).
fn period_final(st: &Store, which: Which, p: NaiveDate, now: i64) -> bool {
    late_io::final_day(st, which.last_day(p), now)
}

/// Where a scheduled build's mail stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailStatus {
    /// Kept, the mail not tried yet.
    Pending,
    /// A try began (written before the send).
    Sending,
    Sent,
    /// The last try failed; `next_at` when another is due, `None` when no more are.
    Failed,
    /// Not mailed: the log delay report's mailed schedule is off, or has no recipients.
    Off,
}

/// The mail of a scheduled build.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailState {
    pub status: MailStatus,
    /// Tries begun.
    pub attempts: u32,
    /// When the next try is due.
    pub next_at: Option<i64>,
    /// When the last try began (or when it was sent).
    pub at: Option<i64>,
    pub to: usize,
    pub error: Option<String>,
    /// Tries in a row not made because their send-once marker could not be written (nothing was
    /// sent); 0 once a try is made. Each one doubles the wait (`marker_wait`).
    #[serde(default)]
    pub not_tried: u32,
}

/// One built report.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Kept {
    pub id: String,
    pub kind: Which,
    /// The day (`YYYY-MM-DD`), or the week's Thursday.
    pub period: String,
    pub label: String,
    pub built_at: i64,
    pub by: String,
    pub scheduled: bool,
    pub clusters: Vec<String>,
    pub clusters_measured: u64,
    #[serde(default)]
    pub clusters_partly: u64,
    pub devices_late: u64,
    /// Devices measured in the period (0.3.107; `None` in an entry kept before): 0 is "nothing
    /// measured" (`late::nothing_measured`), never "0 devices late".
    #[serde(default)]
    pub devices_measured: Option<u64>,
    pub rows: u64,
    pub file: String,
    pub bytes: u64,
    #[serde(default)]
    pub mail: Option<MailState>,
    /// Built before the period was final: every figure is "so far", until `until`. Never the
    /// period's built report (no Built pill, no calendar dot, the schedule still builds it).
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub until: Option<i64>,
    /// Built by the schedule more than an hour after its time (a missed run caught up).
    #[serde(default)]
    pub late: bool,
    /// Rebuilt from the file's name (`LOGDELAY_REPORT_REINDEX`): who built it, its clusters and
    /// its figures are not known.
    #[serde(default)]
    pub rebuilt: bool,
    /// The levels the figures are by (`late::levels_text`), for the mail.
    #[serde(default)]
    pub levels: String,
}

/// A schedule's build that failed, waiting to be tried again.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Failing {
    pub period: String,
    pub attempts: u32,
    pub next_at: i64,
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    #[serde(default)]
    pub kept: Vec<Kept>,
    /// The last period each schedule kept a file of (`datewise`, `weekly`): the first tick sets it.
    #[serde(default)]
    pub last: BTreeMap<String, String>,
    /// Each schedule's build that failed, until it is kept.
    #[serde(default)]
    pub failing: BTreeMap<String, Failing>,
}

/// Rule for the index (one process at a time within a process; the send-once marker across
/// processes).
static INDEX_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// The send-once marker of one try of a kept report's mail, keyed by the report and period, not the
/// build: two builds of one period never mail twice. Created (exclusively) before the send begins.
fn marker_of(data: &Path, k: &Kept, attempt: u32) -> PathBuf {
    dir_of(data).join("mail").join(format!("{}-{}.{attempt}", k.kind.key(), k.period))
}

fn dir_of(data: &Path) -> PathBuf {
    data.join(DIR)
}

fn unreadable(p: &Path, e: &str) -> String {
    format!("the reports list {} could not be read ({e}). It was left as it is: nothing is built, kept or mailed until it is fixed. \
             An admin can rebuild the list from the kept files ({WHERE_KEPT} › Rebuild the list); the old file is set aside, not deleted.", p.display())
}

/// The index; a missing one is empty, one that cannot be read is an error — never taken as empty,
/// which would build and mail every period again over a list that is only unreadable.
fn read_index(data: &Path) -> Result<Index, String> {
    let p = dir_of(data).join(INDEX);
    match std::fs::read(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
        Err(e) => Err(unreadable(&p, &e.to_string())),
        Ok(b) => serde_json::from_slice(&b).map_err(|e| unreadable(&p, &e.to_string())),
    }
}

/// The index's lock across processes (core and worker share the data directory): a file only one
/// process can create. One left by a process that stopped is taken over after `LOCK_STALE`.
struct FileLock(PathBuf);

const LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(30);

impl FileLock {
    fn take(d: &Path) -> Result<FileLock, String> {
        let p = d.join("index.lock");
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        for _ in 0..300 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(_) => return Ok(FileLock(p)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let old = std::fs::metadata(&p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > LOCK_STALE);
                    if old {
                        let _ = std::fs::remove_file(&p);
                        continue;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => return Err(format!("the reports list could not be locked: {e}")),
            }
        }
        Err("the reports list is held by another process: tried again next minute".into())
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn with_index<R>(data: &Path, f: impl FnOnce(&mut Index) -> R) -> Result<R, String> {
    let _g = INDEX_LOCK.lock();
    let d = dir_of(data);
    let _f = FileLock::take(&d)?;
    let mut i = read_index(data)?;
    let before = serde_json::to_vec_pretty(&i).map_err(|e| e.to_string())?;
    let r = f(&mut i);
    let bytes = serde_json::to_vec_pretty(&i).map_err(|e| e.to_string())?;
    // Unchanged (the minute's prune with nothing to prune): not written, so the timer does not
    // rewrite the file every minute.
    if bytes != before {
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        crate::volume::store::write_atomic(&d.join(INDEX), &bytes).map_err(|e| e.to_string())?;
    }
    Ok(r)
}

/// The kept files' names: `<id>-elasticpro-log-delay-<kind>-<dd-mm-yyyy>[_<dd-mm-yyyy>][-so-far-HHMM].xlsx`.
fn parse_file_name(file: &str) -> Option<Kept> {
    let (id, rest) = file.split_once('-')?;
    let rest = rest.strip_prefix("elasticpro-log-delay-")?.strip_suffix(".xlsx")?;
    let (kind, rest) = if let Some(r) = rest.strip_prefix("datewise-") { (Which::Datewise, r) } else { (Which::Weekly, rest.strip_prefix("weekly-")?) };
    let (dates, partial) = match rest.split_once("-so-far-") { Some((d, _)) => (d, true), None => (rest, false) };
    let period = late::parse_day(dates.split('_').next()?)?;
    let built_at = i64::from_str_radix(id.get(..id.len().checked_sub(4)?)?, 16).ok()?;
    Some(Kept {
        id: id.to_string(), kind, period: period.format("%Y-%m-%d").to_string(),
        label: match kind { Which::Datewise => late::dmy(period), Which::Weekly => late::week_label(period) },
        built_at, by: "not known (list rebuilt from the file)".into(), scheduled: false,
        // Not known: only a person who sees every cluster may download it.
        clusters: vec![REBUILT_CLUSTERS.into()], clusters_measured: 0, clusters_partly: 0, devices_late: 0, devices_measured: None, rows: 0,
        file: file.to_string(), bytes: 0, mail: None, partial, until: None, late: false, rebuilt: true, levels: String::new(),
    })
}

/// The clusters of an entry rebuilt from its file: matches no cluster, so a person limited to
/// some clusters never gets it.
const REBUILT_CLUSTERS: &str = "(not known: rebuilt from the file)";

/// Rebuild the index from the kept files (an admin's explicit act): the unreadable one is set
/// aside as `index.json.unreadable-<ms>`. The schedules start again from now (no build, no mail
/// of anything already past). Returns how many entries were found.
fn reindex(data: &Path, now: i64) -> Result<usize, String> {
    let _g = INDEX_LOCK.lock();
    let d = dir_of(data);
    let _f = FileLock::take(&d)?;
    let p = d.join(INDEX);
    if p.exists() {
        std::fs::rename(&p, d.join(format!("{INDEX}.unreadable-{now}"))).map_err(|e| format!("the old list could not be set aside: {e}"))?;
    }
    let mut kept: Vec<Kept> = std::fs::read_dir(&d).map(|rd| rd.flatten().filter_map(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        let mut k = parse_file_name(&name)?;
        k.bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
        Some(k)
    }).collect()).unwrap_or_default();
    kept.sort_by_key(|k| k.built_at);
    let n = kept.len();
    let mut i = Index { kept, ..Index::default() };
    for which in [Which::Datewise, Which::Weekly] {
        i.last.insert(which.key().into(), which.latest(now).format("%Y-%m-%d").to_string());
    }
    let bytes = serde_json::to_vec_pretty(&i).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    crate::volume::store::write_atomic(&p, &bytes).map_err(|e| e.to_string())?;
    Ok(n)
}

/// Whether a kept entry's file is still there (the one rule for the Download button: a file
/// gone — pruned, or removed by hand — gets none).
fn file_kept(data: &Path, k: &Kept) -> bool {
    safe_name(&k.file) && dir_of(data).join(&k.file).is_file()
}

fn safe_name(n: &str) -> bool {
    !n.is_empty() && !n.contains(['/', '\\']) && !n.starts_with('.')
}

/// Whether a person may see and download a kept entry: every cluster in it is one they see.
fn may_see(visible: &Option<std::collections::HashSet<String>>, k: &Kept) -> bool {
    visible.as_ref().is_none_or(|v| k.clusters.iter().all(|c| v.contains(c)))
}

/// Remove entries and files older than `KEEP_DAYS` (and the recorded switches and mail
/// markers with them); returns how many entries went.
fn prune(data: &Path, now: i64) -> usize {
    let cut = now - KEEP_DAYS * 86_400_000;
    let Ok(gone) = with_index(data, |i| {
        let (old, keep): (Vec<Kept>, Vec<Kept>) = i.kept.drain(..).partition(|k| k.built_at < cut);
        i.kept = keep;
        old
    }) else { return 0 };
    for k in &gone {
        if safe_name(&k.file) {
            let _ = std::fs::remove_file(dir_of(data).join(&k.file));
        }
    }
    // The send-once markers of periods older than the files kept.
    let keep = std::time::Duration::from_millis((KEEP_DAYS * 86_400_000) as u64);
    if let Ok(rd) = std::fs::read_dir(dir_of(data).join("mail")) {
        for e in rd.flatten().filter(|e| e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > keep)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let oldest = late::ist_date(cut).format("%Y-%m-%d").to_string();
    if let Ok(rd) = std::fs::read_dir(dir_of(data).join("facts")) {
        for e in rd.flatten().filter(|e| e.file_name().to_string_lossy().get(..10).is_some_and(|d| d < oldest.as_str())) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    gone.len()
}

/* ------------------------------------ switches as they were ------------------------------------ */
//
// Why a cluster has no reading on a past day is said from what was recorded that day, never from
// today's settings: the timer records each cluster's switches for the day (`facts/<day>.json`),
// rewritten only when they change.

fn facts_path(data: &Path, day: NaiveDate) -> PathBuf {
    dir_of(data).join("facts").join(format!("{}.json", day.format("%Y-%m-%d")))
}

fn recorded_switches(data: &Path, day: NaiveDate) -> BTreeMap<String, Switches> {
    std::fs::read(facts_path(data, day)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Record today's switches; a cluster whose switches changed during the day keeps the latest.
fn record_switches(data: &Path, day: NaiveDate, now: &BTreeMap<String, Switches>) {
    let mut all = recorded_switches(data, day);
    let before = all.clone();
    all.extend(now.iter().map(|(k, v)| (k.clone(), *v)));
    if all != before {
        let p = facts_path(data, day);
        let _ = p.parent().map(std::fs::create_dir_all);
        if let Ok(b) = serde_json::to_vec(&all) {
            let _ = crate::volume::store::write_atomic(&p, &b);
        }
    }
}

/// One cluster as the reports read it.
#[derive(Clone, Debug)]
pub(crate) struct LdCluster {
    pub id: String,
    pub name: String,
    pub levels: Levels,
    /// Log delay switched off for it (Edit cluster › Collection), now.
    pub off: bool,
    /// In the scheduled measurement's clusters, now.
    pub target: bool,
    /// The event-time fields that are not an ingest time (`event_time_fields` without those
    /// named "ingest…" and the arrival field): an event time read from any other field — the
    /// time the log was stored — is not shown as event_created.
    pub event_fields: Vec<String>,
}

/// What is known of a cluster's day besides its measurements: the tries, and the switches as
/// recorded that day (today: as they are now).
fn facts(st: &Store, c: &LdCluster, armed: bool, day: NaiveDate, now: i64, recorded: &BTreeMap<String, Switches>) -> DayFacts {
    let (from, to) = late::day_bounds(day);
    let tries = st.read_tries(&c.id, from, to);
    let failed: Vec<&(i64, bool, Option<String>)> = tries.iter().filter(|t| !t.1).collect();
    let today = day == late::ist_date(now);
    let switches = if today { Some(Switches { off: c.off, target: c.target, armed }) } else { recorded.get(&c.id).copied() };
    DayFacts {
        tries: tries.len() as u64, failed: failed.len() as u64, last_error: failed.last().and_then(|t| t.2.clone()),
        switches, today, past_kept: day.format("%Y-%m-%d").to_string() < crate::logdelay::store::oldest_kept_day(now),
    }
}

/// Each cluster's event fields as the day's inputs borrow them.
fn fields_of(list: &[LdCluster]) -> Vec<Vec<&str>> {
    list.iter().map(|c| c.event_fields.iter().map(String::as_str).collect()).collect()
}

fn data_of(st: &Store) -> PathBuf {
    st.root().parent().unwrap_or(st.root()).to_path_buf()
}

/// A day's report for these clusters (blocking: reads files).
pub(crate) fn assemble_day(st: &Store, list: &[LdCluster], armed: bool, day: NaiveDate, now: i64) -> late::DayReport {
    let mut budget = Budget::unlimited();
    let digests: Vec<DayDigest> = list.iter()
        .map(|c| late_io::load(st, &c.id, day, c.levels, now, false, &mut budget).map(|d| d.digest).unwrap_or_default())
        .collect();
    let recorded = recorded_switches(&data_of(st), day);
    let fields = fields_of(list);
    let inputs: Vec<ClusterDay<'_>> = list.iter().zip(&digests).zip(&fields)
        .map(|((c, d), f)| ClusterDay { id: &c.id, name: &c.name, levels: c.levels, digest: d, facts: facts(st, c, armed, day, now, &recorded), event_fields: f })
        .collect();
    late::day_report(day, &inputs)
}

/// A week's report (Thursday `thu`) for these clusters (blocking): the days begun only.
pub(crate) fn assemble_week(st: &Store, list: &[LdCluster], armed: bool, thu: NaiveDate, now: i64) -> late::WeekReport {
    let mut budget = Budget::unlimited();
    let today = late::ist_date(now);
    let dates: Vec<NaiveDate> = late::week_days(thu).into_iter().filter(|d| *d <= today).collect();
    // [day][cluster]
    let mut digests: Vec<Vec<DayDigest>> = vec![];
    let mut masks: Vec<Vec<Masks>> = vec![Vec::new(); list.len()];
    for d in &dates {
        let mut row = vec![];
        for (i, c) in list.iter().enumerate() {
            let day = late_io::load(st, &c.id, *d, c.levels, now, true, &mut budget).unwrap_or_default();
            masks[i].push(day.masks.unwrap_or_default());
            row.push(day.digest);
        }
        digests.push(row);
    }
    let measured_week: u64 = masks.iter().map(|m| late::union_count(m.iter()).measured).sum();
    let data = data_of(st);
    let fields = fields_of(list);
    let days: Vec<Vec<ClusterDay<'_>>> = dates.iter().zip(&digests).map(|(d, row)| {
        let recorded = recorded_switches(&data, *d);
        list.iter().zip(row).zip(&fields).map(|((c, dg), f)| ClusterDay { id: &c.id, name: &c.name, levels: c.levels, digest: dg,
                                                        facts: facts(st, c, armed, *d, now, &recorded), event_fields: f }).collect()
    }).collect();
    late::week_report(thu, &days, measured_week)
}

/* ------------------------------------------ the trend ------------------------------------------ */

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    H2,
    H6,
    H12,
    Day,
    Week,
}

impl Step {
    fn of(s: &str) -> Option<Step> {
        match s {
            "2h" => Some(Step::H2),
            "6h" => Some(Step::H6),
            "12h" => Some(Step::H12),
            "day" | "1d" => Some(Step::Day),
            "week" | "7d" => Some(Step::Week),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Step::H2 => "2h",
            Step::H6 => "6h",
            Step::H12 => "12h",
            Step::Day => "day",
            Step::Week => "week",
        }
    }
    fn hours(self) -> u32 {
        match self {
            Step::H2 => 2,
            Step::H6 => 6,
            Step::H12 => 12,
            _ => 24,
        }
    }
}

fn opt_json(c: Option<Count>) -> Value {
    c.map(|c| c.json()).unwrap_or(Value::Null)
}

/// One cluster's row of the trend table (and of its details): the windows up to `now`.
fn trend_row(st: &Store, c: &LdCluster, now: i64, budget: &mut Budget) -> (Value, Option<f64>) {
    let today = late::ist_date(now);
    let yesterday = today - Duration::days(1);
    let td = late_io::load(st, &c.id, today, c.levels, now, true, budget);
    // Today's coverage, by the one definition (`late::coverage`): a cluster whose tries fail is
    // "partly measured", never shown as a clean figure. Not read yet (pending): unknown, null.
    let (cov, runs_today) = match td.as_ref() {
        Some(d) => {
            let (from, to) = late::day_bounds(today);
            let tries = st.read_tries(&c.id, from, to);
            let failed = tries.iter().filter(|t| !t.1).count() as u64;
            (Some(late::coverage(d.digest.lines, tries.len() as u64, failed)), Some(late::runs_text(d.digest.runs, tries.len() as u64, failed)))
        }
        None => (None, None),
    };
    let t = td.and_then(|d| d.masks);
    let y = late_io::load(st, &c.id, yesterday, c.levels, now, true, budget).and_then(|d| d.masks);
    let window = |n: u32| -> Option<Count> {
        let parts = late::last_hours(now, n);
        let mut refs: Vec<(&Masks, u32)> = vec![];
        for (d, hours) in parts {
            let m = if d == today { t.as_ref()? } else { y.as_ref()? };
            refs.push((m, hours));
        }
        Some(late::count_parts(&refs))
    };
    let all = u32::MAX >> 8;
    let today_c = t.as_ref().map(|m| late::count_hours(m, all));
    let yday_c = y.as_ref().map(|m| late::count_hours(m, all));
    let week = late_io::week_count(st, &c.id, late::week_of(today), c.levels, now, budget);
    let last_week = late_io::week_count(st, &c.id, late::week_of(today) - Duration::days(7), c.levels, now, budget);
    let kept = late_io::kept_steps(st, &c.id);
    let days: Vec<Option<f64>> = (0..8).rev()
        .map(|b| late_io::steps(st, &c.id, today - Duration::days(b), c.levels, now, &kept, budget).and_then(|s| s.day.pct()))
        .collect();
    // The graph's default clusters are the highest on the last day with data (early in the day,
    // before today's first run, that is yesterday — never an empty graph for want of today).
    let rank = today_c.and_then(|c| c.pct()).or_else(|| days.iter().rev().find_map(|p| *p));
    // Today's devices: null both when not read yet (coverage null: pending) and when there is no
    // reading today (coverage "not_measured": not measured) — never 0.
    let devices = today_c.filter(|_| cov != Some(late::Coverage::NotMeasured)).map(|c| c.measured);
    (json!({
        "id": c.id, "name": c.name, "devices": devices, "coverage": cov, "runs": runs_today,
        "h2": opt_json(window(2)), "h6": opt_json(window(6)), "h12": opt_json(window(12)),
        "today": opt_json(today_c), "yesterday": opt_json(yday_c), "week": opt_json(week), "lastWeek": opt_json(last_week),
        "trend": late::trend_word(&days), "days": days.iter().map(|p| p.map(|p| (p * 10.0).round() / 10.0)).collect::<Vec<_>>(),
    }), rank)
}

/// The graph's points from `from` (a day) to now at `step`, each `{from, to, label}`.
fn points(step: Step, from: NaiveDate, now: i64) -> Vec<(i64, i64, NaiveDate, usize)> {
    let today = late::ist_date(now);
    let mut out = vec![];
    if step == Step::Week {
        let mut thu = late::week_of(from);
        while thu <= today {
            let (a, b) = late::week_bounds(thu);
            out.push((a, b, thu, 0));
            thu += Duration::days(7);
        }
        return out;
    }
    let len = step.hours();
    let mut d = from;
    while d <= today {
        for i in 0..(24 / len) {
            let a = late::ist_at(d, i * len);
            if a > now {
                break;
            }
            // IST keeps no summer time: a window is its hours long.
            let b = a + i64::from(len) * 3_600_000;
            out.push((a, b, d, i as usize));
        }
        d += Duration::days(1);
    }
    out
}

fn point_label(step: Step, a: i64, d: NaiveDate) -> String {
    match step {
        Step::Day => late::short_day(d),
        Step::Week => late::week_label(d),
        _ => late::ist_text(a).get(..16).unwrap_or("").to_string(),
    }
}

/// The trend answer (blocking): the table of every cluster, the graph of the chosen ones (the
/// four highest on the last day with data when none are), and one cluster's details when asked.
pub(crate) fn trend(st: &Store, list: &[LdCluster], now: i64, step: Step, days: i64, chosen: &[String], detail: Option<&str>) -> Value {
    let mut budget = Budget::for_ms(TREND_BUDGET_MS);
    let mut table: Vec<(Value, Option<f64>)> = list.iter().map(|c| trend_row(st, c, now, &mut budget)).collect();
    table.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0["name"].as_str().cmp(&b.0["name"].as_str())));
    let mut graph: Vec<&LdCluster> = chosen.iter().filter_map(|id| list.iter().find(|c| &c.id == id)).take(8).collect();
    if graph.is_empty() {
        graph = table.iter().filter(|r| r.1.is_some()).take(4).filter_map(|r| list.iter().find(|c| r.0["id"] == json!(c.id))).collect();
    }
    let today = late::ist_date(now);
    let from = today - Duration::days(days - 1);
    let pts = points(step, from, now);
    let mut series_clusters = vec![];
    for c in &graph {
        let kept = late_io::kept_steps(st, &c.id);
        let mut values = vec![];
        let mut cache: BTreeMap<NaiveDate, Option<late::StepCounts>> = BTreeMap::new();
        for (_, _, d, i) in &pts {
            let v: Option<Count> = match step {
                Step::Week => late_io::week_count(st, &c.id, *d, c.levels, now, &mut budget),
                _ => {
                    let s = cache.entry(*d).or_insert_with(|| late_io::steps(st, &c.id, *d, c.levels, now, &kept, &mut budget)).clone();
                    s.and_then(|s| match step {
                        Step::H2 => s.h2.get(*i).copied(),
                        Step::H6 => s.h6.get(*i).copied(),
                        Step::H12 => s.h12.get(*i).copied(),
                        _ => Some(s.day),
                    })
                }
            };
            values.push(opt_json(v));
        }
        series_clusters.push(json!({ "id": c.id, "name": c.name, "values": values }));
    }
    let points_json: Vec<Value> = pts.iter().map(|(a, b, d, _)| json!({ "from": a, "to": b, "label": point_label(step, *a, *d) })).collect();
    let detail_v = detail.and_then(|id| list.iter().find(|c| c.id == id)).map(|c| {
        let row = table.iter().find(|r| r.0["id"] == json!(c.id)).map(|r| r.0.clone()).unwrap_or(Value::Null);
        // Today's late devices are known only when today's devices are (the row's `devices`, one
        // definition): not read yet (the budget spent) or no reading today is null — never 0.
        let known = !row["devices"].is_null();
        let d = if known { late_io::load(st, &c.id, today, c.levels, now, false, &mut budget).map(|d| d.digest) } else { None };
        let fields: Vec<&str> = c.event_fields.iter().map(String::as_str).collect();
        let mut top: Vec<late::Row> = d.as_ref().map(|d| d.late.iter().map(|a| late::Row::of(today, &c.id, &c.name, a, &c.levels, &fields)).collect()).unwrap_or_default();
        top.sort_by(|a, b| b.delay_min.partial_cmp(&a.delay_min).unwrap_or(std::cmp::Ordering::Equal));
        // Devices, as the tiles count them (`late::tiles_of`): a device late in two log types is one.
        let n = d.is_some().then(|| late::tiles_of(&top).devices_late);
        let rows = d.is_some().then_some(top.len());
        top.truncate(50);
        json!({ "id": c.id, "name": c.name, "row": row, "topToday": top, "lateToday": n, "lateRowsToday": rows })
    });
    let levels: Vec<(&str, Levels)> = list.iter().map(|c| (c.name.as_str(), c.levels)).collect();
    json!({
        "ok": true, "at": now, "atText": late::ist_text(now), "step": step.as_str(), "days": days, "levelsText": late::levels_text(&levels),
        "table": table.into_iter().map(|r| r.0).collect::<Vec<_>>(),
        "series": { "step": step.as_str(), "points": points_json, "clusters": series_clusters },
        "detail": detail_v, "pending": budget.pending,
    })
}

/* ------------------------------------------ the core ------------------------------------------ */

fn bad(kind: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "kind": kind, "message": message.into() })
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `14:05`, IST.
fn hhmm(ms: i64) -> String {
    late::ist_text(ms).get(11..16).unwrap_or("").to_string()
}

/// The file's name; one built before its period was final says so in the name (`-so-far-1405`).
fn name_for(which: Which, period: NaiveDate, until: Option<i64>) -> String {
    let so_far = until.map(|u| format!("-so-far-{}", hhmm(u).replace(':', ""))).unwrap_or_default();
    match which {
        Which::Datewise => format!("elasticpro-log-delay-datewise-{}{so_far}.xlsx", late::dmy(period)),
        Which::Weekly => format!("elasticpro-log-delay-weekly-{}_{}{so_far}.xlsx", late::dmy(period), late::dmy(period + Duration::days(7))),
    }
}

/// The clusters a report covers, in words (the About sheet): only those in it, and why those.
fn scope_text(why: &str, list: &[LdCluster]) -> String {
    let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
    if names.is_empty() {
        return format!("{why}: none.");
    }
    format!("{why}: {} — {}.", names.len(), names.join(", "))
}

/// One build's figures, for the kept entry, the job's note and the mail.
struct Figures {
    label: String,
    devices_late: u64,
    devices_measured: u64,
    rows: u64,
    clusters_measured: u64,
    clusters_partly: u64,
    levels: String,
}

impl Figures {
    fn of(label: &str, t: &late::Tiles, rows: usize, levels: &str) -> Figures {
        Figures { label: label.to_string(), devices_late: t.devices_late, devices_measured: t.devices_measured, rows: rows as u64,
                  clusters_measured: t.clusters_measured, clusters_partly: t.clusters_partly, levels: levels.to_string() }
    }
    /// Nothing measured (`late::nothing_measured`): "devices late" is not known, never 0.
    fn none_measured(&self) -> bool {
        late::nothing_measured(self.clusters_measured, self.clusters_partly, Some(self.devices_measured))
    }
}

/// A kept entry's "nothing measured", by the one definition (`late::nothing_measured`).
fn kept_none_measured(k: &Kept) -> bool {
    late::nothing_measured(k.clusters_measured, k.clusters_partly, k.devices_measured)
}

/// "nothing measured", or "N devices late": the job's note and the mail's subject.
fn late_headline(none: bool, devices_late: u64) -> String {
    if none { "nothing measured".to_string() } else { format!("{devices_late} devices late") }
}

/// Whether a kept report's mail is due a try at `now`: pending (once its wait, if it has one, is
/// over — a try given back when its marker could not be written), or failed with its wait over.
/// One definition: the claim and the timer's list of mails due both read it.
fn mail_due(m: &MailState, now: i64) -> bool {
    match m.status {
        MailStatus::Pending => m.next_at.is_none_or(|n| n <= now),
        MailStatus::Failed => m.next_at.is_some_and(|n| n <= now),
        _ => false,
    }
}

/// A pending mail that was not tried, with why (`ldr_send`: the marker could not be written).
fn mail_held(m: &MailState) -> bool {
    m.status == MailStatus::Pending && m.error.is_some()
}

/// A try whose send-once marker could not be written, as the run says it (`ldr_send`), once the
/// list was asked to take the try back (`back`). Taken back: the list's state, with its wait. Not
/// (0.3.110): no time is said, because none is known — the list still says "sending" and has not
/// kept the try's count, so the try is given back only when the check after `MAIL_LEASE_MS`
/// finds no marker for it (`ldr_mail_due`), and waits from then; when that check cannot tell, it
/// is "may have gone" and never sent again. "Tried again at" five minutes on was false.
fn not_given_back(back: Result<Option<MailState>, String>, why: String, attempt: u32, not_tried: u32) -> MailState {
    let held = |error: String| MailState { status: MailStatus::Pending, attempts: attempt.saturating_sub(1), next_at: None, at: None, to: 0,
                                           error: Some(error), not_tried };
    match back {
        Ok(Some(m)) => m,
        // What the sweep then does turns on whether it can tell there is no marker: either is said.
        Err(e) => held(format!("{why}; the reports list could not take the try back either ({e}), so it stays \"sending\" there \
                                until the check that runs once a try has been sending for {} minutes: if that check finds no \
                                send-once marker, the try never began and is given back, to be tried again after its wait; if it \
                                cannot tell, the mail is not sent again (it may have gone)", MAIL_LEASE_MS / 60_000)),
        // The list no longer had this try as "sending": it was left as the list has it.
        Ok(None) => held(format!("{why}; the reports list had changed meanwhile, so the try was left as the list has it")),
    }
}

/// What the schedule's job says when a mail is off, failed or sent.
fn mail_words(m: &MailState) -> String {
    match m.status {
        MailStatus::Sent => format!("mailed to {}", m.to),
        MailStatus::Off => format!("not mailed: {}", m.error.as_deref().unwrap_or("")),
        MailStatus::Pending if m.error.is_some() => {
            let times = if m.not_tried > 1 { format!(" ({} times in a row)", m.not_tried) } else { String::new() };
            match m.next_at {
                Some(n) => format!("mail not tried{times}: {} — tried again at {} IST", m.error.as_deref().unwrap_or(""), hhmm(n)),
                None => format!("mail not tried{times}: {}", m.error.as_deref().unwrap_or("")),
            }
        }
        MailStatus::Pending | MailStatus::Sending => "mail pending".into(),
        MailStatus::Failed => match m.next_at {
            Some(n) => format!("the mail failed (try {}): {} — tried again at {} IST", m.attempts, m.error.as_deref().unwrap_or(""), hhmm(n)),
            None => format!("the mail failed (try {}, the last): {}", m.attempts, m.error.as_deref().unwrap_or("")),
        },
    }
}

impl Core {
    /// The clusters the caller sees (`only` narrows them), with their levels and switches.
    pub(crate) async fn ldr_clusters(&self, caller: Option<&Caller>, only: Option<&[String]>) -> (Vec<LdCluster>, bool) {
        let s = self.logdelay_settings();
        let in_file = self.read_config_file().await.map(|raw| thresholds_in_config(&raw)).unwrap_or_default();
        let cfg = self.delay_sink_config();
        let targets = self.delay_sink_targets(&cfg);
        let event_fields: Vec<String> = cfg.event_time_fields.iter()
            .filter(|f| !f.to_lowercase().contains("ingest") && f.as_str() != cfg.arrival_field).cloned().collect();
        let list = self.logdelay_visible(caller, only).into_iter().map(|(id, name)| LdCluster {
            levels: levels_for(&s, &id, in_file.get(&id)).0,
            off: !self.collection_for(&id).on(crate::collection::Switch::LogDelay),
            target: targets.contains(&id), event_fields: event_fields.clone(), name, id,
        }).collect();
        (list, cfg.enabled)
    }

    /// Build one report's file (blocking work in a blocking thread). `scheduled`: by the timer.
    /// `until`: the period is not final — every figure is so far, until then.
    #[allow(clippy::too_many_arguments)]
    async fn ldr_build(&self, which: Which, period: NaiveDate, list: Vec<LdCluster>, armed: bool, by: &str, scheduled: bool,
                       scope: String, until: Option<i64>, late_build: bool, now: i64) -> Result<(Vec<u8>, Figures), String> {
        let data = self.data_dir().ok_or("no data directory")?.to_path_buf();
        let by = by.to_string();
        tokio::task::spawn_blocking(move || {
            let st = Store::new(&data);
            let b = Built { at_text: late::ist_text(now), by: &by, scheduled, late: late_build, scope, partial: until.map(hhmm) };
            match which {
                Which::Datewise => {
                    let r = assemble_day(&st, &list, armed, period, now);
                    let bytes = late_xlsx::datewise(&r, &b)?;
                    Ok((bytes, Figures::of(&r.date, &r.tiles, r.rows.len(), &r.levels_text)))
                }
                Which::Weekly => {
                    let r = assemble_week(&st, &list, armed, period, now);
                    let bytes = late_xlsx::weekly(&r, &b)?;
                    Ok((bytes, Figures::of(&r.label, &r.tiles, r.by_day.len(), &r.levels_text)))
                }
            }
        }).await.map_err(|e| format!("the build stopped: {e}"))?
    }

    /// Build and keep one report; the schedule's also marks its period handled — in the same
    /// write as the entry, once the file is kept — and leaves its mail pending (or off, said why).
    async fn ldr_make(&self, which: Which, period: NaiveDate, by: &str, scheduled: bool, now: i64) -> Result<(Kept, Figures), String> {
        let data = self.data_dir().ok_or("no data directory")?.to_path_buf();
        // Never over a list that cannot be read: the build would be kept where nothing finds it.
        read_index(&data)?;
        if let Some(e) = failing_for_tests(&data) {
            return Err(e);
        }
        let (sched, _) = self.report_schedule_effective(ReportKind::LogDelay);
        let (all, armed) = self.ldr_clusters(None, None).await;
        // The schedule's file goes to the log delay report's recipients: its clusters alone.
        let (list, why): (Vec<LdCluster>, &str) = if scheduled {
            let ids = self.report_schedule_clusters(&sched);
            (all.into_iter().filter(|c| ids.contains(&c.id)).collect(), "The log delay report's clusters (Reports › Exports & schedules)")
        } else {
            (all, "Every cluster")
        };
        let ids: Vec<String> = list.iter().map(|c| c.id.clone()).collect();
        let scope = scope_text(why, &list);
        let st = Store::new(&data);
        let until = (!period_final(&st, which, period, now)).then_some(now);
        if scheduled && until.is_some() {
            return Err("the period is not final yet (a measurement run begun in it is still writing): built when it is".into());
        }
        let late_build = scheduled && now > which.build_at(period) + LATE_AFTER_MS;
        let (bytes, fig) = self.ldr_build(which, period, list, armed, by, scheduled, scope, until, late_build, now).await?;
        let id = format!("{:x}{:04x}", now, rand::random::<u16>());
        let file = format!("{id}-{}", name_for(which, period, until));
        std::fs::create_dir_all(dir_of(&data)).map_err(|e| e.to_string())?;
        crate::volume::store::write_atomic(&dir_of(&data).join(&file), &bytes).map_err(|e| format!("the file could not be kept: {e}"))?;
        let mail = scheduled.then(|| {
            let off = if !sched.enabled { Some("the log delay report's mailed schedule is off (Reports › Exports & schedules)") }
                      else if sched.recipients() == 0 { Some("the log delay report has no recipients (Reports › Exports & schedules)") } else { None };
            MailState { status: if off.is_some() { MailStatus::Off } else { MailStatus::Pending }, attempts: 0, next_at: None, at: None,
                        to: sched.recipients(), error: off.map(String::from), not_tried: 0 }
        });
        let kept = Kept {
            id, kind: which, period: period.format("%Y-%m-%d").to_string(), label: fig.label.clone(),
            built_at: now, by: by.to_string(), scheduled, clusters: ids,
            clusters_measured: fig.clusters_measured, clusters_partly: fig.clusters_partly, devices_late: fig.devices_late,
            devices_measured: Some(fig.devices_measured), rows: fig.rows, file: file.clone(), bytes: bytes.len() as u64, mail, partial: until.is_some(), until, late: late_build, rebuilt: false,
            levels: fig.levels.clone(),
        };
        let k = kept.clone();
        let res = with_index(&data, move |i| {
            // Another process (or this one, twice) kept this period meanwhile: this build loses.
            let done = i.last.get(which.key()).and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()).is_some_and(|l| l >= period);
            if scheduled && done {
                return false;
            }
            i.kept.push(k);
            if scheduled {
                i.last.insert(which.key().into(), period.format("%Y-%m-%d").to_string());
                i.failing.remove(which.key());
            }
            true
        });
        match res {
            Ok(true) => Ok((kept, fig)),
            // Not in the list: the file goes too, so nothing is kept that nothing names.
            Ok(false) => {
                let _ = std::fs::remove_file(dir_of(&data).join(&file));
                Err(ALREADY_BUILT.into())
            }
            Err(e) => {
                let _ = std::fs::remove_file(dir_of(&data).join(&file));
                Err(e)
            }
        }
    }

    /// One try of a kept report's mail, at most once: the try is written to the list before the
    /// send, and claimed with a marker file only one process can create. `None`: nothing to send
    /// (sent, off, not due, or another process has this try).
    async fn ldr_send(&self, id: &str, now: i64) -> Option<(Kept, MailState)> {
        let data = self.data_dir()?.to_path_buf();
        let waits = crate::delay_sink::cluster_retry_waits_ms().to_vec();
        // The mailed schedule as it is now: switched off (or its recipients taken away) since the
        // build, a pending or failed mail is not sent — it is off, said why.
        let (sched, _) = self.report_schedule_effective(ReportKind::LogDelay);
        let off = if !sched.enabled { Some("the log delay report's mailed schedule was switched off since (Reports › Exports & schedules)") }
                  else if sched.recipients() == 0 { Some("the log delay report has no recipients now (Reports › Exports & schedules)") } else { None };
        // Claim the try: due, and marked sending in the list first.
        let claim = with_index(&data, |i| {
            let k = i.kept.iter_mut().find(|k| k.id == id)?;
            let m = k.mail.as_mut()?;
            if !mail_due(m, now) {
                return None;
            }
            if let Some(why) = off {
                m.status = MailStatus::Off;
                m.next_at = None;
                m.error = Some(why.to_string());
                return Some((k.clone(), None));
            }
            m.status = MailStatus::Sending;
            m.attempts += 1;
            m.at = Some(now);
            m.next_at = None;
            let attempts = m.attempts;
            Some((k.clone(), Some(attempts)))
        }).ok().flatten()?;
        let (k, attempt) = claim;
        let Some(attempt) = attempt else {
            let m = k.mail.clone()?;
            return Some((k, m));
        };
        let _ = std::fs::create_dir_all(dir_of(&data).join("mail"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(marker_of(&data, &k, attempt)) {
            Ok(_) => {}
            // Another process has this try.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return None,
            // The marker could not be written (a disk that refuses): nothing was sent — the try is
            // given back, pending, never left "sending" to be called "may have gone" later. It
            // waits `marker_wait` (longer each time in a row), and the caller is handed that state
            // with why, to say it. When the list cannot take it back either, the try stays
            // "sending" there; the 15-minute sweep (`ldr_mail_due`) finds no marker for it and gives
            // it back then, as not sent — never "may have gone".
            Err(e) => {
                let not_tried = k.mail.as_ref().map_or(0, |m| m.not_tried) + 1;
                let next = now + marker_wait(not_tried);
                let why = format!("the send-once marker could not be written ({e}): nothing was sent");
                tracing::warn!(report = %k.id, error = %why, not_tried, "log delay reports: mail not tried");
                let back = with_index(&data, |i| {
                    let m = i.kept.iter_mut().find(|x| x.id == id).and_then(|x| x.mail.as_mut())
                        .filter(|m| m.status == MailStatus::Sending && m.attempts == attempt)?;
                    m.status = MailStatus::Pending;
                    m.attempts -= 1;
                    m.at = None;
                    m.next_at = Some(next);
                    m.error = Some(why.clone());
                    m.not_tried = not_tried;
                    Some(m.clone())
                });
                return Some((k, not_given_back(back, why, attempt, not_tried)));
            }
        }
        let which = k.kind;
        let period = NaiveDate::parse_from_str(&k.period, "%Y-%m-%d").unwrap_or_default();
        let result = match std::fs::read(dir_of(&data).join(&k.file)) {
            Err(e) => Err(super::mail::MailFailure { why: format!("the kept file could not be read: {e}"), may_have_gone: false }),
            Ok(bytes) => {
                let (subject, text) = self.ldr_mail_text(&k);
                self.report_mail_parts_why(ReportKind::LogDelay, super::SCHEDULE_BY, &subject, &text, None,
                                           vec![(name_for(which, period, k.until), xlsx::MIME.to_string(), bytes)],
                                           Some(&format!("{WHERE_KEPT} (kept {KEEP_DAYS} days)"))).await
            }
        };
        let after = with_index(&data, |i| {
            let m = i.kept.iter_mut().find(|x| x.id == id).and_then(|x| x.mail.as_mut())?;
            // A try was made: the run of tries not made is over.
            m.not_tried = 0;
            match &result {
                Ok(n) => {
                    m.status = MailStatus::Sent;
                    m.to = *n;
                    m.error = None;
                }
                Err(e) => {
                    m.status = MailStatus::Failed;
                    m.error = Some(e.why.clone());
                    // The message had begun to go and the server never said whether it took it
                    // (out of time, the connection ended): it may have gone, so it is not sent again (as a try
                    // cut off by a stop, `ldr_mail_due`) — nobody gets it twice.
                    // Else the waits after the first try, the second, …; after the last, no more.
                    m.next_at = if e.may_have_gone { None } else { waits.get(m.attempts as usize - 1).map(|w| now + w) };
                }
            }
            Some(m.clone())
        }).ok().flatten()?;
        Some((k, after))
    }

    /// The scheduled mail's subject and text. Nothing measured: said so, never "0 devices late".
    fn ldr_mail_text(&self, k: &Kept) -> (String, String) {
        let what = k.kind.what();
        let none = kept_none_measured(k);
        let headline = late_headline(none, k.devices_late);
        let subject = format!("ElasticPro log delay · {what} · {} · {headline}", k.label);
        let late = if k.late {
            format!("\nBuilt late, at {} IST (its time was {} IST): the server was not running then.\n", hhmm(k.built_at),
                    late::ist_text(k.kind.build_at(NaiveDate::parse_from_str(&k.period, "%Y-%m-%d").unwrap_or_default())).get(..16).unwrap_or(""))
        } else {
            String::new()
        };
        let figures = if none && k.clusters_measured + k.clusters_partly == 0 {
            format!("No cluster was measured in this period ({} in the report): how many devices were late is not known — the workbook's \
                     Not measured list says why for each.", k.clusters.len())
        } else if none {
            format!("Nothing was measured in this period: the clusters read ({} of {}) measured no device, so how many devices were late \
                     is not known — not 0.", k.clusters_measured + k.clusters_partly, k.clusters.len())
        } else {
            format!("Devices late: {} (one row per device and log type: {} rows).\nClusters measured: {} of {}, partly measured: {} \
                     (the workbook lists the rest and why).", k.devices_late, k.rows, k.clusters_measured, k.clusters.len(), k.clusters_partly)
        };
        let text = format!(
            "{what} log delay report, {} (IST days).{late}\n{figures}\n\nLevels: {}.\nThe workbook is attached; it is also kept in ElasticPro, {WHERE_KEPT}, \
             for {KEEP_DAYS} days.\n",
            k.label, if k.levels.is_empty() { "each cluster's own (the workbook's About sheet says them)" } else { k.levels.as_str() });
        (subject, text)
    }

    /// Tests: make the next report build of this core's data directory fail with `why`.
    #[doc(hidden)]
    pub fn ldr_fail_next_build_for_tests(&self, why: &str) {
        if let Some(d) = self.data_dir() {
            FAIL_NEXT.lock().push((d.to_path_buf(), why.into()));
        }
    }

    /// The timer's minute (hosted, the report timer's process).
    pub(super) async fn ldr_tick(self: &Arc<Self>) {
        self.ldr_tick_at(now_ms()).await
    }

    /// The timer's minute at `now`: today's switches recorded; each schedule's next period built
    /// when final; mails due tried; the prune; a little digest backfill. Nothing at all while the
    /// list cannot be read.
    #[doc(hidden)]
    pub async fn ldr_tick_at(self: &Arc<Self>, now: i64) {
        let Some(data) = self.data_dir().map(Path::to_path_buf) else { return };
        if !self.reports.writer() || !self.edition().schedules() {
            return;
        }
        if let Err(e) = read_index(&data) {
            static SAID: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
            let mut said = SAID.lock();
            if said.as_deref() != Some(e.as_str()) {
                tracing::error!(error = %e, "log delay reports: the schedule is stopped");
                *said = Some(e);
            }
            return;
        }
        let (all, armed) = self.ldr_clusters(None, None).await;
        let today: BTreeMap<String, Switches> = all.iter().map(|c| (c.id.clone(), Switches { off: c.off, target: c.target, armed })).collect();
        record_switches(&data, late::ist_date(now), &today);
        for which in [Which::Datewise, Which::Weekly] {
            self.ldr_schedule(&data, which, now).await;
        }
        self.ldr_mail_due(&data, now).await;
        prune(&data, now);
        // The trend reads digests; read a few days not digested yet, while nobody waits.
        let _ = tokio::task::spawn_blocking(move || {
            let st = Store::new(&data);
            let mut budget = Budget::for_ms(5_000);
            for c in &all {
                for d in late_io::undigested(&st, &c.id, now, c.levels, BACKFILL_PER_TICK) {
                    let _ = late_io::load(&st, &c.id, d, c.levels, now, false, &mut budget);
                }
            }
        }).await;
    }

    /// One schedule's tick: the oldest period still to build, when final and not waiting out a
    /// failed try.
    async fn ldr_schedule(self: &Arc<Self>, data: &Path, which: Which, now: i64) {
        let Ok(idx) = read_index(data) else { return };
        let latest = which.latest(now);
        let last = idx.last.get(which.key()).and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
        let Some((due, too_old)) = late::to_build(last, latest, which.step_days(), |p| which.build_at(p), now, CATCH_UP_DAYS * 86_400_000) else {
            // The first tick: where the schedule starts — no build, no surprise mail on upgrade.
            let _ = with_index(data, |i| { i.last.insert(which.key().into(), latest.format("%Y-%m-%d").to_string()); });
            return;
        };
        let Some(&period) = due.first() else { return };
        let key = period.format("%Y-%m-%d").to_string();
        let failing = idx.failing.get(which.key()).filter(|f| f.period == key).cloned();
        if failing.as_ref().is_some_and(|f| now < f.next_at) {
            return;
        }
        // Not final yet (a run begun in it still writing): the next tick looks again.
        if !period_final(&Store::new(data), which, period, now) || self.jobs.held(which.job()).is_some() {
            return;
        }
        let Ok(run) = self.jobs.begin(which.job(), Trigger::Timer, vec![], now as u64) else { return };
        let older = (too_old > 0).then(|| format!("{too_old} older period(s) missed more than {CATCH_UP_DAYS} days ago are not built by the schedule: build them with + Generate new report"));
        match self.ldr_make(which, period, super::SCHEDULE_BY, true, now).await {
            Ok((k, fig)) => {
                let measured = late_headline(fig.none_measured(), fig.devices_late);
                let late_words = if k.late { " · built late" } else { "" };
                let mut note = format!("{} · {measured}{late_words}", k.label);
                // The mail now; a failure is the run's (the file is kept, the mail tried again later).
                let mail = match k.mail.as_ref().map(|m| m.status) {
                    Some(MailStatus::Pending) => self.ldr_send(&k.id, now).await.map(|(_, m)| m),
                    _ => k.mail.clone(),
                };
                if let Some(m) = &mail {
                    note.push_str(&format!(" · {}", mail_words(m)));
                }
                if let Some(o) = older {
                    note.push_str(&format!(" · {o}"));
                }
                // A mail not tried (its marker could not be written) is not a run that went well.
                let failed = mail.as_ref().is_some_and(|m| m.status == MailStatus::Failed || mail_held(m));
                run.end(if failed {
                    Outcome::failed(format!("the report was built and kept; {}", mail.as_ref().map(mail_words).unwrap_or_default()), Some(k.rows)).with_note(Some(note))
                } else {
                    Outcome::completed(Some(k.rows)).with_note(Some(note))
                });
            }
            Err(e) if e == ALREADY_BUILT => run.end(Outcome::skipped(format!("{key}: {ALREADY_BUILT}"))),
            Err(e) => {
                let waits = crate::delay_sink::cluster_retry_waits_ms();
                let attempts = failing.map(|f| f.attempts).unwrap_or(0) + 1;
                // After the last wait, the last wait again: a period is never given up on while it
                // is within the catch-up days.
                let wait = waits.get(attempts as usize - 1).or(waits.last()).copied().unwrap_or(30 * 60_000);
                let f = Failing { period: key, attempts, next_at: now + wait, error: e.clone() };
                let _ = with_index(data, |i| { i.failing.insert(which.key().into(), f); });
                run.end(Outcome::failed(format!("{e} — try {attempts}; tried again at {} IST", hhmm(now + wait)), None).with_note(older));
            }
        }
    }

    /// Mails due again (failed, their wait over) or still pending (the process stopped before the
    /// try), and tries cut off mid-send (not sent again: they may have gone).
    async fn ldr_mail_due(self: &Arc<Self>, data: &Path, now: i64) {
        let Ok(idx) = read_index(data) else { return };
        // A try still "sending" past its lease. Its send-once marker is written before the send
        // begins: with a marker (or when whether there is one cannot be told) the send may have
        // begun, so it may have gone; with none, it never began — nothing was sent, and it is given
        // back as not tried (the marker could not be written and the list could not take the try
        // back then, or the process stopped between the two). Never "may have gone" for that.
        let cut_off: Vec<(String, bool)> = idx.kept.iter()
            .filter(|k| k.mail.as_ref().is_some_and(|m| m.status == MailStatus::Sending && m.at.is_some_and(|a| a + MAIL_LEASE_MS < now)))
            .map(|k| (k.id.clone(), k.mail.as_ref().is_some_and(|m| !matches!(marker_of(data, k, m.attempts).try_exists(), Ok(false)))))
            .collect();
        if !cut_off.is_empty() {
            let _ = with_index(data, |i| {
                for k in i.kept.iter_mut() {
                    let Some(&(_, begun)) = cut_off.iter().find(|(id, _)| *id == k.id) else { continue };
                    let Some(m) = k.mail.as_mut().filter(|m| m.status == MailStatus::Sending) else { continue };
                    if begun {
                        m.status = MailStatus::Failed;
                        m.next_at = None;
                        m.error = Some("the server stopped while this mail was being sent: it may have gone, so it is not sent again \
                                        (nobody gets it twice); the file is kept to download".into());
                    } else {
                        m.not_tried += 1;
                        m.status = MailStatus::Pending;
                        m.error = Some(format!("try {} never began: its send-once marker was not written, so nothing was sent", m.attempts));
                        m.attempts = m.attempts.saturating_sub(1);
                        m.at = None;
                        m.next_at = Some(now + marker_wait(m.not_tried));
                    }
                }
            });
        }
        let due: Vec<(String, Which)> = idx.kept.iter().filter(|k| k.mail.as_ref().is_some_and(|m| mail_due(m, now)))
            .map(|k| (k.id.clone(), k.kind)).collect();
        for (id, which) in due {
            if self.jobs.held(which.job()).is_some() {
                continue;
            }
            let Ok(run) = self.jobs.begin(which.job(), Trigger::Timer, vec![], now as u64) else { continue };
            match self.ldr_send(&id, now).await {
                Some((k, m)) => {
                    let note = Some(format!("{} · the mail again · {}", k.label, mail_words(&m)));
                    run.end(match m.status {
                        MailStatus::Sent => Outcome::completed(None).with_note(note),
                        MailStatus::Off => Outcome::skipped(mail_words(&m)).with_note(note),
                        _ => Outcome::failed(mail_words(&m), None).with_note(note),
                    });
                }
                None => run.end(Outcome::skipped("the mail was not due, or another process has it")),
            }
        }
    }

    /// When the schedule builds next (`JOBS_LIST`).
    pub(crate) fn ldr_next_at(which: &str) -> i64 {
        let now = now_ms();
        if which == jobs::LOGDELAY_REPORT_WEEKLY { late::next_weekly_at(now) } else { late::next_datewise_at(now) }
    }

    fn ldr_day(msg: &Value, key: &str, now: i64) -> Result<NaiveDate, String> {
        match msg.get(key).and_then(Value::as_str) {
            None => Ok(late::ist_date(now) - Duration::days(1)),
            Some(s) => late::parse_day(s).ok_or_else(|| format!("{key} {s:?} is not a day (YYYY-MM-DD or DD-MM-YYYY)")),
        }
    }

    /// The clusters an export covers, in words: those chosen, those the person sees ("N of M"),
    /// or every cluster — and only those in it.
    async fn ldr_scope(&self, caller: Option<&Caller>, chosen: bool, list: &[LdCluster]) -> String {
        if chosen {
            return scope_text("Clusters chosen", list);
        }
        if caller.is_some_and(Caller::limited) {
            let total = self.ldr_clusters(None, None).await.0.len();
            return scope_text(&format!("Clusters you can see ({} of {total})", list.len()), list);
        }
        scope_text("Every cluster", list)
    }

    /// `LOGDELAY_REPORT_*` and `LOGDELAY_TREND` (auth.rs: reads a user's on the clusters they
    /// see; GENERATE an operator's; REINDEX an admin's).
    pub(crate) async fn ldr_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(data) = self.data_dir().map(Path::to_path_buf) else { return bad("no_store", "no data directory") };
        let now = now_ms();
        let only = Self::logdelay_ids(msg);
        match t {
            "LOGDELAY_REPORT_DAY" | "LOGDELAY_REPORT_WEEK" => {
                let weekly = t == "LOGDELAY_REPORT_WEEK";
                let day = match Self::ldr_day(msg, if weekly { "week" } else { "day" }, now) { Ok(d) => d, Err(e) => return bad("bad_request", e) };
                let period = if weekly { late::week_of(day) } else { day };
                if late::day_bounds(period).0 > now {
                    return bad("bad_request", "that day has not begun");
                }
                let (list, armed) = self.ldr_clusters(caller, only.as_deref()).await;
                let st = Store::new(&data);
                let mut v = match tokio::task::spawn_blocking(move || {
                    if weekly {
                        let mut r = assemble_week(&st, &list, armed, period, now);
                        let n = r.by_day.len();
                        r.by_day.truncate(late::MAX_ROWS);
                        let m = r.by_device.len();
                        r.by_device.truncate(late::MAX_ROWS);
                        let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
                        v["rowsTotal"] = json!(n);
                        v["devicesTotal"] = json!(m);
                        v
                    } else {
                        let mut r = assemble_day(&st, &list, armed, period, now);
                        let n = r.rows.len();
                        r.rows.truncate(late::MAX_ROWS);
                        let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
                        v["rowsTotal"] = json!(n);
                        v
                    }
                }).await {
                    Ok(v) => v,
                    Err(e) => return bad("internal", format!("the report could not be read: {e}")),
                };
                let which = if weekly { Which::Weekly } else { Which::Datewise };
                let visible = self.visible_ids(caller);
                // The Built pill and the calendar's dots: a final build whose file is kept, of
                // clusters the person sees — never one built "so far".
                let (idx, index_error) = match read_index(&data) { Ok(i) => (i, None), Err(e) => (Index::default(), Some(e)) };
                let mine: Vec<&Kept> = idx.kept.iter().filter(|k| k.kind == which && !k.partial && file_kept(&data, k) && may_see(&visible, k)).collect();
                let built = mine.iter().rev().find(|k| k.period == period.format("%Y-%m-%d").to_string());
                let fin = period_final(&Store::new(&data), which, period, now);
                v["ok"] = json!(true);
                v["built"] = built.map(|k| json!({ "id": k.id, "at": k.built_at, "atText": late::ist_text(k.built_at), "by": k.by, "scheduled": k.scheduled }))
                    .unwrap_or(Value::Null);
                v["builtPeriods"] = json!(mine.iter().map(|k| k.period.clone()).collect::<std::collections::BTreeSet<_>>());
                v["today"] = json!(late::ist_date(now).format("%Y-%m-%d").to_string());
                v["settled"] = json!(fin);
                // Not final: every figure is so far — said with the time it is so far until.
                v["until"] = if fin { Value::Null } else { json!(hhmm(now)) };
                v["indexError"] = json!(index_error);
                v
            }
            "LOGDELAY_TREND" => {
                let step = match Step::of(msg.get("step").and_then(Value::as_str).unwrap_or("day")) { Some(s) => s, None => return bad("bad_request", "step is one of 2h, 6h, 12h, day, week") };
                let days = msg.get("days").and_then(Value::as_i64).unwrap_or(8).clamp(1, 90);
                let chosen: Vec<String> = msg.get("series").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
                let detail = msg.get("detail").and_then(Value::as_str).map(String::from);
                let (list, _) = self.ldr_clusters(caller, only.as_deref()).await;
                let st = Store::new(&data);
                match tokio::task::spawn_blocking(move || trend(&st, &list, now, step, days, &chosen, detail.as_deref())).await {
                    Ok(v) => v,
                    Err(e) => bad("internal", format!("the trend could not be read: {e}")),
                }
            }
            "LOGDELAY_REPORT_XLSX" => {
                let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                let report = msg.get("report").and_then(Value::as_str).unwrap_or("datewise");
                if report == "trend" {
                    let v = Box::pin(self.ldr_msg("LOGDELAY_TREND", msg, caller)).await;
                    if v["ok"] != json!(true) {
                        return v;
                    }
                    let (list, _) = self.ldr_clusters(caller, only.as_deref()).await;
                    let scope = self.ldr_scope(caller, only.is_some(), &list).await;
                    let b = Built { at_text: late::ist_text(now), by: &by, scheduled: false, late: false, scope, partial: None };
                    return match late_xlsx::trend(&v, &b) {
                        Ok(bytes) => json!({ "ok": true, "name": format!("elasticpro-log-delay-trend-{}-{}d-{}.xlsx", v["step"].as_str().unwrap_or(""), v["days"], late::dmy(late::ist_date(now))),
                                             "mime": xlsx::MIME, "bytes": bytes.len(), "base64": b64(&bytes) }),
                        Err(e) => bad("internal", e),
                    };
                }
                let Some(which) = Which::of(report) else { return bad("bad_request", "report is datewise, weekly or trend") };
                let day = match Self::ldr_day(msg, if which == Which::Weekly { "week" } else { "day" }, now) { Ok(d) => d, Err(e) => return bad("bad_request", e) };
                let period = if which == Which::Weekly { late::week_of(day) } else { day };
                if late::day_bounds(period).0 > now {
                    return bad("bad_request", "that day has not begun");
                }
                let (list, armed) = self.ldr_clusters(caller, only.as_deref()).await;
                if only.is_some() && list.is_empty() {
                    return bad("not_found", "none of the clusters chosen is one you see");
                }
                let scope = self.ldr_scope(caller, only.is_some(), &list).await;
                let until = (!period_final(&Store::new(&data), which, period, now)).then_some(now);
                match self.ldr_build(which, period, list, armed, &by, false, scope, until, false, now).await {
                    Ok((bytes, _)) => json!({ "ok": true, "name": name_for(which, period, until), "mime": xlsx::MIME, "bytes": bytes.len(), "base64": b64(&bytes),
                                              "partial": until.is_some() }),
                    Err(e) => bad("internal", e),
                }
            }
            "LOGDELAY_REPORT_LIST" => {
                let visible = self.visible_ids(caller);
                let idx = match read_index(&data) { Ok(i) => i, Err(e) => return bad("index_unreadable", e) };
                let (sched, _) = self.report_schedule_effective(ReportKind::LogDelay);
                let mail = if !sched.enabled { "off: the log delay report's mailed schedule is off".to_string() }
                           else if sched.recipients() == 0 { "off: the log delay report has no recipients".to_string() }
                           else { format!("to the log delay report's {} recipients", sched.recipients()) };
                let hosted = self.edition().schedules();
                let schedule = |which: Which| {
                    let paused = self.jobs.held(which.job()).is_some();
                    let failing = idx.failing.get(which.key()).map(|f| json!({ "period": f.period, "attempts": f.attempts, "nextAt": f.next_at,
                                                                                "nextAtText": late::ist_text(f.next_at), "error": f.error }));
                    json!({ "job": which.job(), "hosted": hosted, "paused": paused,
                            "nextAt": hosted.then(|| Self::ldr_next_at(which.job())), "last": idx.last.get(which.key()), "mail": mail, "failing": failing })
                };
                // A person limited to some clusters sees the reports that are all theirs.
                // The clusters in the cluster list now: a report covering one that is not (gone from
                // the config, or a Zabbix list that could not be read) says so, so its rows are not read
                // against a Date-wise page that cannot show that cluster. Listed, not polled (0.3.110):
                // a cluster switched off, or whose password could not be read, is in the list.
                let known = self.listed_ids().await;
                let list: Vec<Value> = idx.kept.iter().rev().filter(|k| may_see(&visible, k)).map(|k| {
                    let mut v = serde_json::to_value(k).unwrap_or(Value::Null);
                    v["notListed"] = json!(k.clusters.iter().filter(|c| !known.contains(*c)).collect::<Vec<_>>());
                    v["fileKept"] = json!(file_kept(&data, k));
                    v["mayDownload"] = json!(true);
                    v["builtAtText"] = json!(late::ist_text(k.built_at));
                    v["untilText"] = json!(k.until.map(hhmm));
                    // Nothing measured in the period (the one definition, `kept_none_measured`): its
                    // rows are not 0, they are "not measured". Rebuilt from a file's name: not known.
                    v["nothingMeasured"] = if k.rebuilt { Value::Null } else { json!(kept_none_measured(k)) };
                    if k.rebuilt {
                        // Not known from a file's name: never shown as 0.
                        for f in ["clusters", "clustersMeasured", "clustersPartly", "devicesLate", "devicesMeasured", "rows"] {
                            v[f] = Value::Null;
                        }
                    }
                    v
                }).collect();
                json!({ "ok": true, "keepDays": KEEP_DAYS, "schedules": { "datewise": schedule(Which::Datewise), "weekly": schedule(Which::Weekly) }, "reports": list })
            }
            "LOGDELAY_REPORT_FILE" => {
                let Some(id) = msg.get("id").and_then(Value::as_str) else { return bad("bad_request", "id is required") };
                let idx = match read_index(&data) { Ok(i) => i, Err(e) => return bad("index_unreadable", e) };
                let Some(k) = idx.kept.iter().find(|k| k.id == id) else { return bad("not_found", format!("no report {id:?}")) };
                if !may_see(&self.visible_ids(caller), k) {
                    return bad("forbidden", "this report covers clusters you do not see");
                }
                if !file_kept(&data, k) {
                    return bad("file_gone", format!("the file is no longer kept (reports are kept {KEEP_DAYS} days): build the report again with + Generate new report"));
                }
                match std::fs::read(dir_of(&data).join(&k.file)) {
                    Ok(bytes) => {
                        let name = k.file.split_once('-').map(|(_, n)| n.to_string()).unwrap_or_else(|| k.file.clone());
                        json!({ "ok": true, "name": name, "mime": xlsx::MIME, "bytes": bytes.len(), "base64": b64(&bytes) })
                    }
                    Err(e) => bad("io_error", e.to_string()),
                }
            }
            "LOGDELAY_REPORT_REINDEX" => {
                if caller.is_some_and(|c| c.role < Role::Admin || c.limited()) {
                    return bad("forbidden", "rebuilding the reports list is an admin's who sees every cluster");
                }
                if self.role == crate::worker::Role::Core {
                    return self.forward_to_worker(t, msg, caller).await;
                }
                if read_index(&data).is_ok() && msg.get("force").and_then(Value::as_bool) != Some(true) {
                    return bad("bad_request", "the reports list can be read: nothing to rebuild");
                }
                match reindex(&data, now) {
                    Ok(n) => {
                        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                        tracing::info!(target: "audit", user = %by, found = n, "log delay reports list rebuilt from the kept files");
                        json!({ "ok": true, "found": n })
                    }
                    Err(e) => bad("io_error", e),
                }
            }
            "LOGDELAY_REPORT_GENERATE" => {
                if caller.is_some_and(|c| c.role < Role::Operator) {
                    return bad("forbidden", "building a report is an operator's");
                }
                if caller.is_some_and(Caller::limited) {
                    return bad("forbidden", "a built report covers every cluster: a person limited to some clusters exports theirs with .xlsx instead");
                }
                if self.role == crate::worker::Role::Core {
                    return self.forward_to_worker(t, msg, caller).await;
                }
                let Some(which) = Which::of(msg.get("report").and_then(Value::as_str).unwrap_or("datewise")) else { return bad("bad_request", "report is datewise or weekly") };
                let day = match Self::ldr_day(msg, if which == Which::Weekly { "week" } else { "day" }, now) { Ok(d) => d, Err(e) => return bad("bad_request", e) };
                let period = if which == Which::Weekly { late::week_of(day) } else { day };
                if late::day_bounds(period).0 > now {
                    return bad("bad_request", "that day has not begun");
                }
                let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                let run = match self.jobs.begin(which.job(), Trigger::Manual(by.clone()), vec![], now as u64) {
                    Ok(r) => r,
                    Err(busy) => return busy.answer("this report's build"),
                };
                match self.ldr_make(which, period, &by, false, now).await {
                    Ok((k, _)) => {
                        let so_far = k.until.map(|u| format!(" · so far, until {} IST — not final", hhmm(u))).unwrap_or_default();
                        run.end(Outcome::completed(Some(k.rows)).with_note(Some(format!("{}{so_far} · built by {by}", k.label))));
                        tracing::info!(target: "audit", user = %by, report = which.key(), period = %k.period, "log delay report built");
                        json!({ "ok": true, "report": k })
                    }
                    Err(e) => {
                        run.end(Outcome::failed(e.clone(), None));
                        bad("internal", e)
                    }
                }
            }
            _ => bad("bad_message", format!("Unknown message type {t:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir().join(format!("ep-ldr-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn kept(id: &str, at: i64, file: &str) -> Kept {
        Kept { id: id.into(), kind: Which::Datewise, period: "2026-12-03".into(), label: "03-12-2026".into(), built_at: at, by: "ann".into(),
               scheduled: false, clusters: vec!["a".into()], clusters_measured: 1, clusters_partly: 0, devices_late: 2, devices_measured: Some(9), rows: 2,
               file: file.into(), bytes: 3, mail: None, partial: false, until: None, late: false, rebuilt: false, levels: String::new() }
    }

    /// 0.3.109: a marker that cannot be written makes the wait double, to two hours at most — about
    /// sixteen failed runs in the first day and twelve a day after, per waiting mail, not 288 — and
    /// the words say how many times in a row.
    #[test]
    fn a_marker_that_keeps_failing_waits_longer_each_time() {
        let mins: Vec<i64> = (1..=8).map(|n| marker_wait(n) / 60_000).collect();
        assert_eq!(mins, vec![5, 10, 20, 40, 80, 120, 120, 120]);
        assert_eq!(marker_wait(0), MARKER_RETRY_MS);
        assert_eq!(marker_wait(u32::MAX), MARKER_RETRY_MAX_MS);
        let m = MailState { status: MailStatus::Pending, attempts: 0, next_at: None, at: None, to: 1, error: Some("x".into()), not_tried: 3 };
        assert_eq!(mail_words(&m), "mail not tried (3 times in a row): x");
        assert!(mail_held(&m));
    }

    /// 0.3.110: the marker could not be written and the list could not take the try back either:
    /// the run says no time, because the try stays "sending" until the 15-minute check gives it
    /// back. Taken back, the list's own state (its wait) is what is said.
    #[test]
    fn a_try_the_list_could_not_take_back_says_no_invented_time() {
        let why = "the send-once marker could not be written (denied): nothing was sent".to_string();
        let m = not_given_back(Err("disk full".into()), why.clone(), 3, 2);
        assert_eq!((m.status, m.attempts, m.next_at, m.not_tried), (MailStatus::Pending, 2, None, 2));
        let w = mail_words(&m);
        assert!(!w.contains("tried again at"), "{w}");
        assert!(w.starts_with("mail not tried (2 times in a row): the send-once marker could not be written"), "{w}");
        assert!(w.contains("could not take the try back either (disk full)") && w.contains("15 minutes"), "{w}");
        // Both ends of the check are said, since the run cannot know which it will be.
        assert!(w.contains("if that check finds no send-once marker, the try never began and is given back") && w.contains("if it cannot tell, the mail is not sent again"), "{w}");
        assert!(mail_held(&m), "still a run that failed");
        let gone = not_given_back(Ok(None), why.clone(), 1, 1);
        assert_eq!((gone.next_at, gone.attempts), (None, 0));
        assert!(!mail_words(&gone).contains("tried again at"));
        let back = MailState { status: MailStatus::Pending, attempts: 2, next_at: Some(1_000), at: None, to: 1, error: Some(why.clone()), not_tried: 2 };
        assert_eq!(not_given_back(Ok(Some(back)), why, 3, 2).next_at, Some(1_000), "taken back: the list's wait");
    }

    /// 0.3.108: a cluster with no reading today has no count of late devices today: null (the
    /// page says "not measured"), never 0, and no top list that reads "none late".
    #[test]
    fn details_of_a_cluster_not_measured_today_say_null_not_zero() {
        let d = tmp();
        let st = Store::new(&d);
        let list = vec![LdCluster { id: "a".into(), name: "A".into(), levels: Levels::default(), off: false, target: true, event_fields: vec![] }];
        let v = trend(&st, &list, now_ms(), Step::Day, 8, &[], Some("a"));
        let det = &v["detail"];
        assert!(det["row"]["devices"].is_null(), "{v}");
        assert_eq!((det["lateToday"].clone(), det["lateRowsToday"].clone(), det["topToday"].clone()), (Value::Null, Value::Null, json!([])), "{v}");
    }

    /// 0.3.107: an index kept by 0.3.106 (no devicesMeasured) still reads — an unreadable one
    /// stops every build and mail — and its entries are judged by their clusters only; one whose
    /// readings measured no device is nothing measured, never "0 devices late".
    #[test]
    fn an_older_index_still_reads_and_nothing_measured_is_one_definition() {
        let d = tmp();
        std::fs::create_dir_all(dir_of(&d)).unwrap();
        let old = r#"{"kept":[{"id":"1","kind":"datewise","period":"2026-12-03","label":"03-12-2026","builtAt":5,"by":"(schedule)","scheduled":true,
            "clusters":["a"],"clustersMeasured":1,"clustersPartly":0,"devicesLate":0,"rows":0,"file":"1-x.xlsx","bytes":3,
            "mail":{"status":"failed","attempts":1,"nextAt":null,"at":5,"to":1,"error":"x"}}],"last":{"datewise":"2026-12-03"},"failing":{}}"#;
        std::fs::write(dir_of(&d).join(INDEX), old).unwrap();
        let i = read_index(&d).expect("a 0.3.106 index reads");
        assert_eq!(i.kept[0].devices_measured, None);
        assert!(!kept_none_measured(&i.kept[0]), "measured clusters, devices not recorded: the figure stands");
        let mut k = kept("2", 5, "2-y.xlsx");
        k.devices_measured = Some(0);
        assert!(kept_none_measured(&k));
        assert_eq!(late_headline(true, 0), "nothing measured");
        k.clusters_measured = 0;
        assert!(kept_none_measured(&k));
    }

    #[test]
    fn a_pruned_or_missing_file_is_not_kept_and_old_entries_go() {
        let d = tmp();
        std::fs::create_dir_all(dir_of(&d)).unwrap();
        std::fs::write(dir_of(&d).join("1-x.xlsx"), b"abc").unwrap();
        std::fs::write(dir_of(&d).join("2-y.xlsx"), b"abc").unwrap();
        let now = 200 * 86_400_000;
        with_index(&d, |i| {
            i.kept.push(kept("1", now - 100 * 86_400_000, "1-x.xlsx"));
            i.kept.push(kept("2", now - 86_400_000, "2-y.xlsx"));
            i.kept.push(kept("3", now, "3-gone.xlsx"));
        }).unwrap();
        assert_eq!(prune(&d, now), 1, "the one older than 90 days");
        assert!(!dir_of(&d).join("1-x.xlsx").exists(), "its file too");
        let i = read_index(&d).unwrap();
        assert_eq!(i.kept.iter().map(|k| (k.id.as_str(), file_kept(&d, k))).collect::<Vec<_>>(), vec![("2", true), ("3", false)]);
        assert!(!file_kept(&d, &kept("4", now, "../2-y.xlsx")), "a name with a path is never a kept file");
    }

    #[test]
    fn the_graph_points_stop_at_now_and_weeks_are_thursdays() {
        let now = late::ist_at(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(), 5) + 60_000; // Thu 3 Dec 05:01 IST
        let from = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        let p = points(Step::H6, from, now);
        assert_eq!(p.len(), 4 + 1, "four on the 2nd, the 00:00–06:00 one of the 3rd");
        assert_eq!(points(Step::Day, from, now).len(), 2);
        let w = points(Step::Week, NaiveDate::from_ymd_opt(2026, 11, 20).unwrap(), now);
        assert!(w.iter().all(|(_, _, d, _)| d.format("%a").to_string() == "Thu"));
        assert_eq!(w.last().unwrap().2, NaiveDate::from_ymd_opt(2026, 12, 3).unwrap());
        assert_eq!(point_label(Step::Day, p[0].0, from), late::short_day(from));
    }

    #[test]
    fn a_never_ticked_schedule_starts_without_a_build_and_a_missed_day_is_built_within_seven() {
        let d = tmp();
        assert!(read_index(&d).unwrap().last.is_empty());
        let now = late::ist_at(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(), 2);
        let latest = late::latest_datewise(now);
        let at = late::datewise_build_at;
        assert_eq!(late::to_build(None, latest, 1, at, now, 7 * 86_400_000), None, "the first tick builds nothing");
        assert_eq!(late::to_build(Some(latest), latest, 1, at, now, 7 * 86_400_000), Some((vec![], 0)));
        let (due, old) = late::to_build(Some(latest - Duration::days(3)), latest, 1, at, now, 7 * 86_400_000).unwrap();
        assert_eq!((due, old), (vec![latest - Duration::days(2), latest - Duration::days(1), latest], 0), "three missed: each, oldest first");
        let (due, old) = late::to_build(Some(latest - Duration::days(10)), latest, 1, at, now, 7 * 86_400_000).unwrap();
        assert_eq!((due.len(), old), (7, 3), "only the last seven days are caught up; the rest are said, built by hand");
    }

    /// An index that cannot be read is never taken as empty: nothing is written over it, and only
    /// the explicit rebuild sets it aside and lists the kept files again.
    #[test]
    fn an_unreadable_list_stops_every_write_and_is_rebuilt_only_when_asked() {
        let d = tmp();
        std::fs::create_dir_all(dir_of(&d)).unwrap();
        let p = dir_of(&d).join(INDEX);
        std::fs::write(&p, b"{ not json").unwrap();
        let e = read_index(&d).unwrap_err();
        assert!(e.contains("could not be read") && e.contains("left as it is"), "{e}");
        assert!(with_index(&d, |i| i.last.insert("datewise".into(), "x".into())).is_err());
        assert_eq!(prune(&d, 200 * 86_400_000), 0);
        assert_eq!(std::fs::read(&p).unwrap(), b"{ not json", "the file is left as it is");
        let now = late::ist_at(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(), 9);
        let id = format!("{:x}{:04x}", now - 3_600_000, 7);
        std::fs::write(dir_of(&d).join(format!("{id}-elasticpro-log-delay-datewise-03-12-2026.xlsx")), b"PK").unwrap();
        std::fs::write(dir_of(&d).join(format!("{id}-elasticpro-log-delay-weekly-26-11-2026_03-12-2026-so-far-1405.xlsx")), b"PK").unwrap();
        assert_eq!(reindex(&d, now).unwrap(), 2);
        let i = read_index(&d).unwrap();
        assert_eq!(i.kept.len(), 2);
        let day = i.kept.iter().find(|k| k.kind == Which::Datewise).unwrap();
        assert_eq!((day.period.as_str(), day.built_at, day.rebuilt, day.partial), ("2026-12-03", now - 3_600_000, true, false));
        assert!(i.kept.iter().any(|k| k.kind == Which::Weekly && k.partial && k.period == "2026-11-26"));
        assert!(!may_see(&Some(["a".to_string()].into_iter().collect()), day), "clusters not known: not for a person limited to some");
        assert_eq!(i.last.get("datewise").map(String::as_str), Some("2026-12-03"), "the schedule starts again from now: nothing old is mailed");
        assert!(std::fs::read_dir(dir_of(&d)).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("index.json.unreadable-")), "set aside, not deleted");
    }

    #[test]
    fn a_file_built_before_its_day_is_over_says_so_in_its_name() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let at = late::ist_at(day, 14) + 5 * 60_000;
        assert_eq!(name_for(Which::Datewise, day, Some(at)), "elasticpro-log-delay-datewise-04-12-2026-so-far-1405.xlsx");
        assert_eq!(name_for(Which::Datewise, day, None), "elasticpro-log-delay-datewise-04-12-2026.xlsx");
        assert!(parse_file_name(&format!("abc0000-{}", name_for(Which::Datewise, day, Some(at)))).unwrap().partial);
    }
}
