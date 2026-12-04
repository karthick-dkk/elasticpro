//! Log Delay › Reports (docs/LOGDELAY.md "Reports"): the date-wise and weekly reports of the
//! devices late, and the cluster delay % trend — all read from the built-in store's day files
//! (`logdelay::late`, `logdelay::late_io`), no cluster asked.
//!
//! The schedule (hosted, the report timer's process): the date-wise report of a day at 01:00 IST
//! the day after, the weekly one (Thu 00:00 → Thu 00:00 IST) on the Friday after it at 01:00 IST.
//! Each is kept in `<data>/logdelay-reports/` for `KEEP_DAYS` and mailed to the log delay report's
//! recipients while its mailed schedule is on. A build a person asks for ("+ Generate new
//! report") is kept, never mailed.

use super::late_xlsx::{self, Built};
use super::run::now_ms;
use super::xlsx;
use crate::auth::{Caller, Role};
use crate::bridge::Core;
use crate::jobs::{self, Outcome, Trigger};
use crate::logdelay::late::{self, ClusterDay, Count, DayDigest, DayFacts, Masks};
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
pub const DIR: &str = "logdelay-reports";
const INDEX: &str = "index.json";
/// Days a built report is kept; older ones are removed, file and entry.
pub const KEEP_DAYS: i64 = 90;
/// How long a trend answer may spend reading days it has no digest of yet.
const TREND_BUDGET_MS: u64 = 8_000;
/// Undigested days the timer reads per cluster per tick, so the trend's first look is quick.
const BACKFILL_PER_TICK: usize = 2;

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
}

/// The mail of a scheduled build.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailNote {
    pub at: i64,
    pub ok: bool,
    pub to: usize,
    pub error: Option<String>,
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
    pub devices_late: u64,
    pub rows: u64,
    pub file: String,
    pub bytes: u64,
    #[serde(default)]
    pub mail: Option<MailNote>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    #[serde(default)]
    pub kept: Vec<Kept>,
    /// The last period each schedule handled (`datewise`, `weekly`): the first tick sets it.
    #[serde(default)]
    pub last: BTreeMap<String, String>,
}

static INDEX_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn dir_of(data: &Path) -> PathBuf {
    data.join(DIR)
}

fn read_index(data: &Path) -> Index {
    std::fs::read(dir_of(data).join(INDEX)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn with_index<R>(data: &Path, f: impl FnOnce(&mut Index) -> R) -> Result<R, String> {
    let _g = INDEX_LOCK.lock();
    let d = dir_of(data);
    let mut i = read_index(data);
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

/// Whether a kept entry's file is still there (the one rule for the Download button: a file
/// gone — pruned, or removed by hand — gets none).
fn file_kept(data: &Path, k: &Kept) -> bool {
    safe_name(&k.file) && dir_of(data).join(&k.file).is_file()
}

fn safe_name(n: &str) -> bool {
    !n.is_empty() && !n.contains(['/', '\\']) && !n.starts_with('.')
}

/// Remove entries and files older than `KEEP_DAYS`; returns how many entries went.
fn prune(data: &Path, now: i64) -> usize {
    let cut = now - KEEP_DAYS * 86_400_000;
    let gone = with_index(data, |i| {
        let (old, keep): (Vec<Kept>, Vec<Kept>) = i.kept.drain(..).partition(|k| k.built_at < cut);
        i.kept = keep;
        old
    }).unwrap_or_default();
    for k in &gone {
        if safe_name(&k.file) {
            let _ = std::fs::remove_file(dir_of(data).join(&k.file));
        }
    }
    gone.len()
}

/// One cluster as the reports read it.
#[derive(Clone, Debug)]
pub(crate) struct LdCluster {
    pub id: String,
    pub name: String,
    pub levels: Levels,
    /// Log delay switched off for it (Edit cluster › Collection).
    pub off: bool,
    /// In the scheduled measurement's clusters.
    pub target: bool,
}

fn facts(st: &Store, c: &LdCluster, armed: bool, from: i64, to: i64) -> DayFacts {
    let tries = st.read_tries(&c.id, from, to);
    let failed: Vec<&(i64, bool, Option<String>)> = tries.iter().filter(|t| !t.1).collect();
    DayFacts {
        tries: tries.len() as u64, failed: failed.len() as u64, last_error: failed.last().and_then(|t| t.2.clone()),
        switched_off: c.off, target: c.target, armed,
    }
}

/// A day's report for these clusters (blocking: reads files).
pub(crate) fn assemble_day(st: &Store, list: &[LdCluster], armed: bool, day: NaiveDate, now: i64) -> late::DayReport {
    let mut budget = Budget::unlimited();
    let digests: Vec<DayDigest> = list.iter()
        .map(|c| late_io::load(st, &c.id, day, c.levels, now, false, &mut budget).map(|d| d.digest).unwrap_or_default())
        .collect();
    let (from, to) = late::day_bounds(day);
    let inputs: Vec<ClusterDay<'_>> = list.iter().zip(&digests)
        .map(|(c, d)| ClusterDay { id: &c.id, name: &c.name, levels: c.levels, digest: d, facts: facts(st, c, armed, from, to) })
        .collect();
    late::day_report(day, &inputs)
}

/// A week's report (Thursday `thu`) for these clusters (blocking).
pub(crate) fn assemble_week(st: &Store, list: &[LdCluster], armed: bool, thu: NaiveDate, now: i64) -> late::WeekReport {
    let mut budget = Budget::unlimited();
    let dates = late::week_days(thu);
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
    let days: Vec<Vec<ClusterDay<'_>>> = dates.iter().zip(&digests).map(|(d, row)| {
        let (from, to) = late::day_bounds(*d);
        list.iter().zip(row).map(|(c, dg)| ClusterDay { id: &c.id, name: &c.name, levels: c.levels, digest: dg, facts: facts(st, c, armed, from, to) }).collect()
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
    let t = late_io::load(st, &c.id, today, c.levels, now, true, budget).and_then(|d| d.masks);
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
    let today_pct = today_c.and_then(|c| c.pct());
    (json!({
        "id": c.id, "name": c.name, "devices": today_c.map(|c| c.measured),
        "h2": opt_json(window(2)), "h6": opt_json(window(6)), "h12": opt_json(window(12)),
        "today": opt_json(today_c), "yesterday": opt_json(yday_c), "week": opt_json(week), "lastWeek": opt_json(last_week),
        "trend": late::trend_word(&days), "days": days.iter().map(|p| p.map(|p| (p * 10.0).round() / 10.0)).collect::<Vec<_>>(),
    }), today_pct)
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
/// four highest today when none are), and one cluster's details when asked.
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
        let d = late_io::load(st, &c.id, today, c.levels, now, false, &mut budget).map(|d| d.digest).unwrap_or_default();
        let mut top: Vec<late::Row> = d.late.iter().map(|a| late::Row::of(today, &c.id, &c.name, a, &c.levels)).collect();
        top.sort_by(|a, b| b.delay_min.partial_cmp(&a.delay_min).unwrap_or(std::cmp::Ordering::Equal));
        let n = top.len();
        top.truncate(50);
        json!({ "id": c.id, "name": c.name, "row": row, "topToday": top, "lateToday": n })
    });
    json!({
        "ok": true, "at": now, "atText": late::ist_text(now), "step": step.as_str(), "days": days,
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

fn name_for(which: Which, period: NaiveDate) -> String {
    match which {
        Which::Datewise => format!("elasticpro-log-delay-datewise-{}.xlsx", late::dmy(period)),
        Which::Weekly => format!("elasticpro-log-delay-weekly-{}_{}.xlsx", late::dmy(period), late::dmy(period + Duration::days(7))),
    }
}

impl Core {
    /// The clusters the caller sees (`only` narrows them), with their levels and switches.
    pub(crate) async fn ldr_clusters(&self, caller: Option<&Caller>, only: Option<&[String]>) -> (Vec<LdCluster>, bool) {
        let s = self.logdelay_settings();
        let in_file = self.read_config_file().await.map(|raw| thresholds_in_config(&raw)).unwrap_or_default();
        let cfg = self.delay_sink_config();
        let targets = self.delay_sink_targets(&cfg);
        let list = self.logdelay_visible(caller, only).into_iter().map(|(id, name)| LdCluster {
            levels: levels_for(&s, &id, in_file.get(&id)).0,
            off: !self.collection_for(&id).on(crate::collection::Switch::LogDelay),
            target: targets.contains(&id), name, id,
        }).collect();
        (list, cfg.enabled)
    }

    /// Build one report's file (blocking work in a blocking thread). `scheduled`: by the timer.
    #[allow(clippy::too_many_arguments)]
    async fn ldr_build(&self, which: Which, period: NaiveDate, list: Vec<LdCluster>, armed: bool, by: &str, scheduled: bool,
                       chosen: Option<Vec<String>>) -> Result<(Vec<u8>, Value), String> {
        let data = self.data_dir().ok_or("no data directory")?.to_path_buf();
        let now = now_ms();
        let by = by.to_string();
        tokio::task::spawn_blocking(move || {
            let st = Store::new(&data);
            let b = Built { at_text: late::ist_text(now), by: &by, scheduled, chosen };
            match which {
                Which::Datewise => {
                    let r = assemble_day(&st, &list, armed, period, now);
                    let bytes = late_xlsx::datewise(&r, &b)?;
                    Ok((bytes, json!({ "label": r.date, "devicesLate": r.tiles.devices_late, "rows": r.rows.len(), "clustersMeasured": r.tiles.clusters_measured,
                                       "notMeasured": r.not_measured.len(), "delay": r.tiles.delay, "critical": r.tiles.critical,
                                       "text": late_xlsx::not_measured_text(&r.not_measured) })))
                }
                Which::Weekly => {
                    let r = assemble_week(&st, &list, armed, period, now);
                    let bytes = late_xlsx::weekly(&r, &b)?;
                    Ok((bytes, json!({ "label": r.label, "devicesLate": r.tiles.devices_late, "rows": r.by_day.len(), "clustersMeasured": r.tiles.clusters_measured,
                                       "notMeasured": r.not_measured.len(), "delay": r.tiles.delay, "critical": r.tiles.critical,
                                       "text": late_xlsx::not_measured_text(&r.not_measured) })))
                }
            }
        }).await.map_err(|e| format!("the build stopped: {e}"))?
    }

    /// Build, keep and (scheduled) mail one report. Returns the kept entry.
    async fn ldr_make(&self, which: Which, period: NaiveDate, by: &str, scheduled: bool) -> Result<Kept, String> {
        let data = self.data_dir().ok_or("no data directory")?.to_path_buf();
        let (sched, _) = self.report_schedule_effective(ReportKind::LogDelay);
        let (all, armed) = self.ldr_clusters(None, None).await;
        // The schedule's file goes to the log delay report's recipients: its clusters alone.
        let list: Vec<LdCluster> = if scheduled {
            let ids = self.report_schedule_clusters(&sched);
            all.into_iter().filter(|c| ids.contains(&c.id)).collect()
        } else {
            all
        };
        let ids: Vec<String> = list.iter().map(|c| c.id.clone()).collect();
        let (bytes, fig) = self.ldr_build(which, period, list, armed, by, scheduled, None).await?;
        let now = now_ms();
        let id = format!("{:x}{:04x}", now, rand::random::<u16>());
        let file = format!("{id}-{}", name_for(which, period));
        std::fs::create_dir_all(dir_of(&data)).map_err(|e| e.to_string())?;
        crate::volume::store::write_atomic(&dir_of(&data).join(&file), &bytes).map_err(|e| format!("the file could not be kept: {e}"))?;
        let mut kept = Kept {
            id, kind: which, period: period.format("%Y-%m-%d").to_string(), label: fig["label"].as_str().unwrap_or("").to_string(),
            built_at: now, by: by.to_string(), scheduled, clusters: ids,
            clusters_measured: fig["clustersMeasured"].as_u64().unwrap_or(0), devices_late: fig["devicesLate"].as_u64().unwrap_or(0),
            rows: fig["rows"].as_u64().unwrap_or(0), file: file.clone(), bytes: bytes.len() as u64, mail: None,
        };
        if scheduled {
            kept.mail = Some(self.ldr_mail(which, &kept, &fig, &sched, bytes).await);
        }
        let k = kept.clone();
        with_index(&data, move |i| i.kept.push(k))?;
        Ok(kept)
    }

    async fn ldr_mail(&self, which: Which, k: &Kept, fig: &Value, sched: &super::schedule::ReportSchedule, bytes: Vec<u8>) -> MailNote {
        let at = now_ms();
        if !sched.enabled {
            return MailNote { at, ok: false, to: 0, error: Some("not mailed: the log delay report's mailed schedule is off (Reports › Exports)".into()) };
        }
        if sched.recipients() == 0 {
            return MailNote { at, ok: false, to: 0, error: Some("not mailed: the log delay report has no recipients (Reports › Exports)".into()) };
        }
        let what = match which { Which::Datewise => "Date-wise", Which::Weekly => "Weekly" };
        let subject = format!("ElasticPro log delay · {what} · {} · {} devices late", k.label, k.devices_late);
        let text = format!(
            "{what} log delay report, {} (IST days).\n\nDevices late (30 min or more): {}\nDelay: {} · Critical: {}\nClusters measured: {} of {}\n\n{}\n\
             The workbook is attached; it is also kept in ElasticPro, Log Delay › Reports › All reports, for {KEEP_DAYS} days.\n",
            k.label, k.devices_late, fig["delay"], fig["critical"], k.clusters_measured, k.clusters.len(), fig["text"].as_str().unwrap_or(""));
        let name = name_for(which, NaiveDate::parse_from_str(&k.period, "%Y-%m-%d").unwrap_or_default());
        let sent = self.report_mail_parts(ReportKind::LogDelay, super::SCHEDULE_BY, &subject, &text, None,
                                          vec![(name, xlsx::MIME.to_string(), bytes)]).await;
        match sent {
            Ok(n) => MailNote { at, ok: true, to: n, error: None },
            Err(e) => MailNote { at, ok: false, to: sched.recipients(), error: Some(e) },
        }
    }

    /// The timer's minute: the date-wise and weekly builds when due, the prune, a little
    /// digest backfill. Hosted, the report timer's process (worker or all) only.
    pub(super) async fn ldr_tick(self: &Arc<Self>) {
        let Some(data) = self.data_dir().map(Path::to_path_buf) else { return };
        if !self.reports.writer() || !self.edition().schedules() {
            return;
        }
        let now = now_ms();
        for which in [Which::Datewise, Which::Weekly] {
            let latest = match which { Which::Datewise => late::latest_datewise(now), Which::Weekly => late::latest_weekly(now) };
            let last = read_index(&data).last.get(which.key()).and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
            let Some(period) = late::due(last, latest) else {
                if last.is_none() {
                    // The first tick: where the schedule starts — no build, no surprise mail on upgrade.
                    let _ = with_index(&data, |i| { i.last.insert(which.key().into(), latest.format("%Y-%m-%d").to_string()); });
                }
                continue;
            };
            if self.jobs.held(which.job()).is_some() {
                continue;
            }
            let Ok(run) = self.jobs.begin(which.job(), Trigger::Timer, vec![], now as u64) else { continue };
            // Marked handled first: a build that fails is not retried every minute (it is in the
            // run log; "+ Generate new report" builds it again).
            let _ = with_index(&data, |i| { i.last.insert(which.key().into(), period.format("%Y-%m-%d").to_string()); });
            match self.ldr_make(which, period, super::SCHEDULE_BY, true).await {
                Ok(k) => {
                    let note = k.mail.as_ref().map(|m| match (&m.error, m.ok) {
                        (_, true) => format!("{} · mailed to {}", k.label, m.to),
                        (Some(e), false) => format!("{} · {e}", k.label),
                        (None, false) => k.label.clone(),
                    });
                    run.end(Outcome::completed(Some(k.rows)).with_note(note));
                }
                Err(e) => run.end(Outcome::failed(e, None)),
            }
        }
        prune(&data, now);
        // The trend reads digests; read a few days not digested yet, while nobody waits.
        let (list, _) = self.ldr_clusters(None, None).await;
        let _ = tokio::task::spawn_blocking(move || {
            let st = Store::new(&data);
            let mut budget = Budget::for_ms(5_000);
            for c in &list {
                for d in late_io::undigested(&st, &c.id, now, c.levels, BACKFILL_PER_TICK) {
                    let _ = late_io::load(&st, &c.id, d, c.levels, now, false, &mut budget);
                }
            }
        }).await;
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

    /// `LOGDELAY_REPORT_*` and `LOGDELAY_TREND` (auth.rs: reads a user's on the clusters they
    /// see; GENERATE an operator's).
    pub(crate) async fn ldr_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(data) = self.data_dir().map(Path::to_path_buf) else { return bad("no_store", "no data directory") };
        let now = now_ms();
        let only = Self::logdelay_ids(msg);
        match t {
            "LOGDELAY_REPORT_DAY" | "LOGDELAY_REPORT_WEEK" => {
                let weekly = t == "LOGDELAY_REPORT_WEEK";
                let day = match Self::ldr_day(msg, if weekly { "week" } else { "day" }, now) { Ok(d) => d, Err(e) => return bad("bad_request", e) };
                let period = if weekly { late::week_of(day) } else { day };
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
                let idx = read_index(&data);
                let mine: Vec<&Kept> = idx.kept.iter().filter(|k| k.kind == which && file_kept(&data, k)).collect();
                let built = mine.iter().rev().find(|k| k.period == period.format("%Y-%m-%d").to_string());
                v["ok"] = json!(true);
                v["built"] = built.map(|k| json!({ "id": k.id, "at": k.built_at, "atText": late::ist_text(k.built_at), "by": k.by, "scheduled": k.scheduled }))
                    .unwrap_or(Value::Null);
                v["builtPeriods"] = json!(mine.iter().map(|k| k.period.clone()).collect::<std::collections::BTreeSet<_>>());
                v["today"] = json!(late::ist_date(now).format("%Y-%m-%d").to_string());
                v["settled"] = json!(if weekly { late::week_days(period).iter().all(|d| late_io::settled(*d, now)) } else { late_io::settled(period, now) });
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
                    let b = Built { at_text: late::ist_text(now), by: &by, scheduled: false, chosen: only.clone() };
                    return match late_xlsx::trend(&v, &b) {
                        Ok(bytes) => json!({ "ok": true, "name": format!("elasticpro-log-delay-trend-{}-{}d-{}.xlsx", v["step"].as_str().unwrap_or(""), v["days"], late::dmy(late::ist_date(now))),
                                             "mime": xlsx::MIME, "bytes": bytes.len(), "base64": b64(&bytes) }),
                        Err(e) => bad("internal", e),
                    };
                }
                let Some(which) = Which::of(report) else { return bad("bad_request", "report is datewise, weekly or trend") };
                let day = match Self::ldr_day(msg, if which == Which::Weekly { "week" } else { "day" }, now) { Ok(d) => d, Err(e) => return bad("bad_request", e) };
                let period = if which == Which::Weekly { late::week_of(day) } else { day };
                let (list, armed) = self.ldr_clusters(caller, only.as_deref()).await;
                if only.is_some() && list.is_empty() {
                    return bad("not_found", "none of the clusters chosen is one you see");
                }
                match self.ldr_build(which, period, list, armed, &by, false, only.clone()).await {
                    Ok((bytes, _)) => json!({ "ok": true, "name": name_for(which, period), "mime": xlsx::MIME, "bytes": bytes.len(), "base64": b64(&bytes) }),
                    Err(e) => bad("internal", e),
                }
            }
            "LOGDELAY_REPORT_LIST" => {
                let visible = self.visible_ids(caller);
                let idx = read_index(&data);
                let (sched, _) = self.report_schedule_effective(ReportKind::LogDelay);
                let mail = if !sched.enabled { "off: the log delay report's mailed schedule is off".to_string() }
                           else if sched.recipients() == 0 { "off: the log delay report has no recipients".to_string() }
                           else { format!("to the log delay report's {} recipients", sched.recipients()) };
                let hosted = self.edition().schedules();
                let schedule = |which: Which| {
                    let paused = self.jobs.held(which.job()).is_some();
                    json!({ "job": which.job(), "hosted": hosted, "paused": paused,
                            "nextAt": hosted.then(|| Self::ldr_next_at(which.job())), "last": idx.last.get(which.key()), "mail": mail })
                };
                let mut list: Vec<Value> = idx.kept.iter().rev().map(|k| {
                    let may = visible.as_ref().is_none_or(|v| k.clusters.iter().all(|c| v.contains(c)));
                    let mut v = serde_json::to_value(k).unwrap_or(Value::Null);
                    v["fileKept"] = json!(file_kept(&data, k));
                    v["mayDownload"] = json!(may);
                    v["builtAtText"] = json!(late::ist_text(k.built_at));
                    v
                }).collect();
                // A person limited to some clusters sees the reports that are all theirs.
                list.retain(|v| v["mayDownload"] == json!(true));
                json!({ "ok": true, "keepDays": KEEP_DAYS, "schedules": { "datewise": schedule(Which::Datewise), "weekly": schedule(Which::Weekly) }, "reports": list })
            }
            "LOGDELAY_REPORT_FILE" => {
                let Some(id) = msg.get("id").and_then(Value::as_str) else { return bad("bad_request", "id is required") };
                let idx = read_index(&data);
                let Some(k) = idx.kept.iter().find(|k| k.id == id) else { return bad("not_found", format!("no report {id:?}")) };
                let visible = self.visible_ids(caller);
                if !visible.as_ref().is_none_or(|v| k.clusters.iter().all(|c| v.contains(c))) {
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
                match self.ldr_make(which, period, &by, false).await {
                    Ok(k) => {
                        run.end(Outcome::completed(Some(k.rows)).with_note(Some(format!("{} · built by {by}", k.label))));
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
               scheduled: false, clusters: vec!["a".into()], clusters_measured: 1, devices_late: 2, rows: 2, file: file.into(), bytes: 3, mail: None }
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
        let i = read_index(&d);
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
    fn a_never_ticked_schedule_starts_without_a_build() {
        let d = tmp();
        assert!(read_index(&d).last.is_empty());
        let latest = late::latest_datewise(late::ist_at(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(), 2));
        assert_eq!(late::due(None, latest), None);
        assert_eq!(late::due(Some(latest - Duration::days(3)), latest), Some(latest), "three missed: the newest, once");
    }
}
