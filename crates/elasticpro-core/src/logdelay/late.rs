//! Log Delay › Reports: the late-device reports (date-wise, weekly) and the trend
//! (docs/LOGDELAY.md "Reports"). Pure: no I/O, no clock — every function takes `now`.
//!
//! ```text
//!   m/YYYY-MM-DD.ndjson (one line per device per run)
//!     └── DigestBuilder (one IST day of one cluster) ──▶ DayDigest: late rows + hourly masks
//!           ├── day_report   ──▶ Date-wise (page, .xlsx, mail)
//!           ├── week_report  ──▶ Weekly
//!           └── StepCounts   ──▶ Trend (delay % per 2 h / 6 h / 12 h / day / week)
//! ```
//!
//! The one definition of each quantity is here; the page, the .xlsx and the mail read it:
//!
//! * **a late reading** (`late_minutes`): one log type of one device in one measurement whose
//!   state was delay or critical — its minutes the measurement's own (`delay_minutes`, the log
//!   time zone the cluster is stamped in taken out, as Live shows them) — or that was in another
//!   time zone with a raw gap at or over the cluster's delay line (the owner's rule: only
//!   other-zone devices are listed raw, flagged `other_tz`; a negative raw gap is not late);
//! * **delay_min**: the average of the day's late readings of that device and log type; the
//!   other-zone readings of it are a row of their own, in raw minutes (arrival − event, a UTC
//!   device reads ~330), never averaged with corrected ones;
//! * **event_created**: the event time of the day's newest late reading, read from the cluster's
//!   event-time field — "—" when it came from a later candidate (the ingest time is never shown
//!   as the event's);
//! * **measured / partly measured / not measured** (`coverage`): a cluster with no reading that
//!   day is not measured; one whose failed tries reach `PARTLY_FAILED_PCT` % of its tries is
//!   partly measured (its rows are listed, it is never counted as fully measured);
//! * **a device's level**: the higher of its rows' levels (`level_of` on each delay_min);
//! * **delay %** (`delay_pct`): devices late ÷ devices measured in the window; `None` when
//!   nothing was measured — never 0 %.
//!
//! Days and weeks are IST (Asia/Kolkata) whatever the process's zone: a day is 00:00–24:00 IST,
//! a week Thursday 00:00 → Thursday 00:00 IST.

use super::levels::Levels;
use super::levels::NO_LOG_TYPE;
use chrono::{Datelike, Duration, NaiveDate, TimeZone, Timelike};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The reports' zone: IST, by the owner's rule, not the process's.
pub const IST: Tz = chrono_tz::Asia::Kolkata;
/// The scheduled builds' hour, IST: date-wise every day, weekly every Friday.
pub const BUILD_HOUR: u32 = 1;
/// A day's measurements are final this long after it ends: a run begun before midnight writes
/// its lines (stamped with its start) for at most `delay_sink::CLUSTER_READ_MAX` (20 min).
pub const SETTLE_MS: i64 = 40 * 60_000;
/// The extra fields every measurement reads for these reports (owner's Kibana columns), on top
/// of the cluster's own extras. Read from the device's newest document; absent = "—".
pub const REPORT_FIELDS: &[&str] = &["company", "branch", "device_ip", "device", "device_status"];
/// The digest's format: a digest of another version is built again.
pub const DIGEST_VERSION: u32 = 2;
/// Rows one page answer carries at most; the .xlsx carries every row.
pub const MAX_ROWS: usize = 20_000;

/* ------------------------------------------ IST calendar ------------------------------------------ */

pub fn ist_date(ms: i64) -> NaiveDate {
    IST.timestamp_millis_opt(ms).single().map(|d| d.date_naive()).unwrap_or_default()
}

/// Epoch ms of `hour`:00 IST on `d` (IST has no DST: always one instant).
pub fn ist_at(d: NaiveDate, hour: u32) -> i64 {
    let t = d.and_hms_opt(hour.min(23), 0, 0).unwrap_or_default();
    IST.from_local_datetime(&t).earliest().map(|x| x.timestamp_millis()).unwrap_or_else(|| t.and_utc().timestamp_millis() - 19_800_000)
}

/// One IST day: `[00:00, next 00:00)`.
pub fn day_bounds(d: NaiveDate) -> (i64, i64) {
    (ist_at(d, 0), ist_at(d + Duration::days(1), 0))
}

/// The IST hour (0–23) of an instant.
pub fn ist_hour(ms: i64) -> u32 {
    IST.timestamp_millis_opt(ms).single().map(|d| d.hour()).unwrap_or(0)
}

/// `03-12-2026`: the reports' date (the owner's format).
pub fn dmy(d: NaiveDate) -> String {
    d.format("%d-%m-%Y").to_string()
}

/// `2026-12-03 14:07:31`, IST.
pub fn ist_text(ms: i64) -> String {
    IST.timestamp_millis_opt(ms).single().map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

/// `Thu 3 Dec`.
pub fn short_day(d: NaiveDate) -> String {
    format!("{} {} {}", d.format("%a"), d.day(), super::time::month_short(d.month()))
}

/// A day as people type it: `2026-12-03` or `03-12-2026`.
pub fn parse_day(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    NaiveDate::parse_from_str(s, "%Y-%m-%d").or_else(|_| NaiveDate::parse_from_str(s, "%d-%m-%Y")).ok()
}

/// The Thursday a week starts on, for any day in it (Thu 00:00 → Thu 00:00 IST).
pub fn week_of(d: NaiveDate) -> NaiveDate {
    let back = (d.weekday().num_days_from_monday() + 7 - 3) % 7;
    d - Duration::days(back as i64)
}

/// The week's seven days, Thursday to Wednesday.
pub fn week_days(thu: NaiveDate) -> Vec<NaiveDate> {
    (0..7).map(|i| thu + Duration::days(i)).collect()
}

/// `[Thu 00:00, next Thu 00:00)` IST.
pub fn week_bounds(thu: NaiveDate) -> (i64, i64) {
    (ist_at(thu, 0), ist_at(thu + Duration::days(7), 0))
}

/// `26 Nov – 2 Dec`.
pub fn week_label(thu: NaiveDate) -> String {
    let end = thu + Duration::days(6);
    format!("{} {} – {} {}", thu.day(), super::time::month_short(thu.month()), end.day(), super::time::month_short(end.month()))
}

/// When a day's date-wise report is built by the schedule: 01:00 IST the day after.
pub fn datewise_build_at(d: NaiveDate) -> i64 {
    ist_at(d + Duration::days(1), BUILD_HOUR)
}

/// When a week's report is built: the Friday after it ends, 01:00 IST (the week ends on the
/// Thursday 00:00, the build is a day and an hour later).
pub fn weekly_build_at(thu: NaiveDate) -> i64 {
    ist_at(thu + Duration::days(8), BUILD_HOUR)
}

/// The newest day whose date-wise build time has come at `now`.
pub fn latest_datewise(now: i64) -> NaiveDate {
    let today = ist_date(now);
    if now >= ist_at(today, BUILD_HOUR) { today - Duration::days(1) } else { today - Duration::days(2) }
}

/// The newest week (its Thursday) whose build time has come at `now`.
pub fn latest_weekly(now: i64) -> NaiveDate {
    let today = ist_date(now);
    let since_fri = (today.weekday().num_days_from_monday() + 7 - 4) % 7;
    let mut fri = today - Duration::days(since_fri as i64);
    if now < ist_at(fri, BUILD_HOUR) {
        fri -= Duration::days(7);
    }
    fri - Duration::days(8)
}

/// The next scheduled date-wise build after `now`.
pub fn next_datewise_at(now: i64) -> i64 {
    datewise_build_at(latest_datewise(now) + Duration::days(1))
}

/// The next scheduled weekly build after `now`.
pub fn next_weekly_at(now: i64) -> i64 {
    weekly_build_at(latest_weekly(now) + Duration::days(7))
}

/// The periods the schedule has still to build at `now`, oldest first: every period after `last`
/// (the last one kept) up to `latest` whose build time is within `back_ms` — and how many older
/// ones are past that and left to be built by hand. `None` on the very first tick (`last`
/// unknown): that sets where the schedule starts, without a build.
pub fn to_build(last: Option<NaiveDate>, latest: NaiveDate, step_days: i64, build_at: impl Fn(NaiveDate) -> i64, now: i64, back_ms: i64) -> Option<(Vec<NaiveDate>, usize)> {
    let last = last?;
    let (mut due, mut too_old) = (vec![], 0);
    let mut p = last + Duration::days(step_days);
    while p <= latest {
        if build_at(p) >= now - back_ms { due.push(p) } else { too_old += 1 }
        p += Duration::days(step_days);
    }
    Some((due, too_old))
}

/* ------------------------------------------ definitions ------------------------------------------ */

/// A reading's minutes when it is late for these reports, and whether they are raw (another
/// time zone), else `None` (see the module doc): delay and critical readings by their corrected
/// minutes, other-zone ones by their raw gap at or over the delay line.
pub fn late_minutes(state: &str, corrected: Option<f64>, raw: Option<f64>, levels: &Levels) -> Option<(f64, bool)> {
    match state {
        "delay" | "critical" => corrected.filter(|m| m.is_finite()).map(|m| (m, false)),
        "other_tz" => raw.filter(|r| r.is_finite() && *r >= levels.delay_from).map(|r| (r, true)),
        _ => None,
    }
}

/// Failed tries, as a share of a day's tries, from which a cluster with readings is only partly
/// measured (`coverage`).
pub const PARTLY_FAILED_PCT: u64 = 20;

/// Whether a cluster's day (or week) counts as measured: the one definition the tiles, the
/// trend, the workbooks and the mail use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Coverage {
    Measured,
    Partly,
    #[serde(rename = "not_measured")]
    NotMeasured,
}

/// `lines`: the day's measurement lines; `tries`/`failed`: the scheduled tries recorded.
pub fn coverage(lines: u64, tries: u64, failed: u64) -> Coverage {
    if lines == 0 {
        Coverage::NotMeasured
    } else if tries > 0 && failed * 100 >= PARTLY_FAILED_PCT * tries {
        Coverage::Partly
    } else {
        Coverage::Measured
    }
}

/// "measured in 3 of 24 runs" — the tries that worked of those recorded, or the runs read when
/// no try was recorded.
pub fn runs_text(runs: u32, tries: u64, failed: u64) -> String {
    if tries == 0 {
        return format!("{runs} run{} read (tries not recorded)", if runs == 1 { "" } else { "s" });
    }
    format!("measured in {} of {tries} runs", tries - failed)
}

/// Whether a reading measured the device: it had a readable event time and arrival, and sent
/// something (silent and can't-measure readings measured nothing).
pub fn measurable(state: &str) -> bool {
    !matches!(state, "silent" | "unmeasured" | "")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Delay,
    Critical,
}

/// A delay_min's level against the cluster's lines: over the critical line is critical, the rest
/// of a late row is delay.
pub fn level_of(minutes: f64, levels: &Levels) -> Level {
    if minutes > levels.critical_over { Level::Critical } else { Level::Delay }
}

/// Whether nothing was measured in a report's period (or one of its days): no cluster gave a
/// reading, or none of its readings measured a device. Then how many devices were late is not
/// known — never 0. The one definition the tiles, the day-by-day rows, the workbooks, the job's
/// note, the mail and the page read (`Tiles::nothing_measured`, `WeekDay::nothing_measured`).
/// `devices_measured` `None`: not recorded (a kept entry of 0.3.106), judged by the clusters only.
pub fn nothing_measured(clusters_measured: u64, clusters_partly: u64, devices_measured: Option<u64>) -> bool {
    clusters_measured + clusters_partly == 0 || devices_measured == Some(0)
}

/// Devices late ÷ devices measured, as a percentage; `None` when none was measured.
pub fn delay_pct(late: u64, measured: u64) -> Option<f64> {
    (measured > 0).then(|| late as f64 * 100.0 / measured as f64)
}

/// The trend of a run of daily delay %s, oldest first: the newer half's average against the
/// older half's, half a point either way. `None` without two known days in each half.
pub fn trend_word(days: &[Option<f64>]) -> Option<&'static str> {
    let half = days.len() / 2;
    let avg = |s: &[Option<f64>]| {
        let k: Vec<f64> = s.iter().flatten().copied().collect();
        (k.len() >= 2).then(|| k.iter().sum::<f64>() / k.len() as f64)
    };
    let (old, new) = (avg(&days[..half])?, avg(&days[half..])?);
    Some(if new - old >= 0.5 { "rising" } else if old - new >= 0.5 { "falling" } else { "steady" })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/* ------------------------------------------ the day digest ------------------------------------------ */

/// One device and log type's late readings on one day.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LateAgg {
    pub device: String,
    /// `None`: the readings were not by log type (the device's newest document).
    #[serde(default)]
    pub log_type: Option<String>,
    /// Late readings, and every measurable reading of this device and type that day.
    pub late: u32,
    pub readings: u32,
    pub sum: f64,
    pub max: f64,
    /// The newest late reading: when it was measured, its event time, the extras it carried.
    pub newest_at: i64,
    #[serde(default)]
    pub event: Option<i64>,
    #[serde(default)]
    pub extras: BTreeMap<String, String>,
    /// Its late readings were in another time zone (raw minutes, `other_tz`): a row of its own.
    #[serde(default)]
    pub other_tz: bool,
    /// The field the newest late reading's event time was read from (`None`: not known).
    #[serde(default)]
    pub event_field: Option<String>,
    /// Its newest late reading was stored before the report fields were read (0.3.106).
    #[serde(default)]
    pub before_fields: bool,
}

impl LateAgg {
    pub fn avg(&self) -> f64 {
        if self.late == 0 { 0.0 } else { self.sum / self.late as f64 }
    }
}

/// One cluster's IST day, digested from its measurement lines.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DayDigest {
    pub v: u32,
    pub day: String,
    /// Built after the day's measurements were final (`SETTLE_MS`): kept on disk.
    pub settled: bool,
    /// Measurement lines in the day, and the runs they came from.
    pub lines: u64,
    pub runs: u32,
    /// Lines written before the report fields were read (0.3.106).
    #[serde(default)]
    pub lines_before_fields: u64,
    pub late: Vec<LateAgg>,
    /// Devices measured that day.
    pub measured: u64,
    /// The delay line it was built under: another-zone readings are late from it (`late_minutes`).
    #[serde(default)]
    pub delay_from: f64,
    /// The day files it was built from and the bytes read of each: a kept digest whose files grew
    /// since is checked, and built again when the new part holds a line of the day (late_io).
    #[serde(default)]
    pub src: BTreeMap<String, u64>,
}

/// Each device's IST hours that day: measured, and late. Kept apart from the digest (it is the
/// large part, and only the trend and the weekly counts read it).
pub type Masks = BTreeMap<String, [u32; 2]>;

/// One reading of a line: its log type, state, corrected and raw minutes, event time and the
/// field it was read from.
type Reading<'a> = (Option<String>, &'a str, Option<f64>, Option<f64>, Option<i64>, Option<String>);

/// Builds a day's digest from its measurement lines, one at a time.
pub struct DigestBuilder {
    day: NaiveDate,
    from: i64,
    to: i64,
    levels: Levels,
    aggs: HashMap<(String, Option<String>, bool), LateAgg>,
    masks: HashMap<String, [u32; 2]>,
    runs: BTreeSet<i64>,
    lines: u64,
    before_fields: u64,
}

fn extras_of(v: &Value) -> BTreeMap<String, String> {
    v.get("extras").and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), match v {
        Value::String(s) => s.clone(),
        Value::Null => return None,
        other => other.to_string(),
    }))).collect()).unwrap_or_default()
}

impl DigestBuilder {
    pub fn new(day: NaiveDate, levels: Levels) -> DigestBuilder {
        let (from, to) = day_bounds(day);
        DigestBuilder { day, from, to, levels, aggs: HashMap::new(), masks: HashMap::new(), runs: BTreeSet::new(), lines: 0, before_fields: 0 }
    }

    pub fn bounds(&self) -> (i64, i64) {
        (self.from, self.to)
    }

    /// One measurement line (`docs::measurement_doc`). Lines outside the day are passed over.
    pub fn feed(&mut self, line: &Value) {
        let Some(at) = line.get("measured_at").and_then(Value::as_i64) else { return };
        if at < self.from || at >= self.to {
            return;
        }
        let Some(device) = line.get("device").and_then(Value::as_str) else { return };
        self.lines += 1;
        self.runs.insert(at);
        let has_fields = line.get("report_fields").and_then(Value::as_bool) == Some(true);
        if !has_fields {
            self.before_fields += 1;
        }
        let row_type = line.get("log_type").and_then(Value::as_str);
        let row_event = line.get("event_time").and_then(Value::as_i64);
        let row_field = line.get("event_field").and_then(Value::as_str).map(String::from);
        let f64_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64);
        // Its readings: one per log type when read by log types, else the row itself.
        let mut readings: Vec<Reading<'_>> = vec![];
        match line.get("types").and_then(Value::as_array).filter(|t| !t.is_empty()) {
            Some(types) => {
                for t in types {
                    let no_type = t.get("no_type").and_then(Value::as_bool) == Some(true);
                    let name = t.get("log_type").and_then(Value::as_str).map(String::from);
                    let name = if no_type { Some(NO_LOG_TYPE.to_string()) } else { name };
                    // A type's own event time since 0.3.106; before, the row's when it is the type the row's figures are from.
                    let rows_own = name.is_some() && name.as_deref() == row_type;
                    let (event, field) = match t.get("event_time").and_then(Value::as_i64) {
                        Some(e) => (Some(e), t.get("event_field").and_then(Value::as_str).map(String::from)),
                        None if rows_own => (row_event, row_field.clone()),
                        None => (None, None),
                    };
                    readings.push((name, t.get("state").and_then(Value::as_str).unwrap_or(""), f64_of(t, "delay_minutes"), f64_of(t, "raw_gap_minutes"), event, field));
                }
            }
            None => readings.push((row_type.map(String::from), line.get("state").and_then(Value::as_str).unwrap_or(""),
                                   f64_of(line, "delay_minutes"), f64_of(line, "raw_gap_minutes"), row_event, row_field.clone())),
        }
        let bit = 1u32 << ist_hour(at);
        let mut measured = false;
        let mut late_any = false;
        let mut extras: Option<BTreeMap<String, String>> = None;
        for (name, state, corrected, raw, event, field) in readings {
            if !measurable(state) {
                continue;
            }
            // A delay or critical reading with no minutes of its own is not known: neither late
            // nor on time (never its raw gap: that one may hold the cluster's zone).
            if matches!(state, "delay" | "critical") && !corrected.is_some_and(f64::is_finite) {
                continue;
            }
            measured = true;
            let other = state == "other_tz";
            // Another zone's readings are a row of their own: raw minutes never averaged with corrected ones.
            let a = self.aggs.entry((device.to_string(), name.clone(), other)).or_insert_with(|| LateAgg { device: device.to_string(), log_type: name, other_tz: other, ..LateAgg::default() });
            a.readings += 1;
            let Some((m, _)) = late_minutes(state, corrected, raw, &self.levels) else { continue };
            late_any = true;
            a.late += 1;
            a.sum += m;
            a.max = if a.late == 1 { m } else { a.max.max(m) };
            if at >= a.newest_at {
                a.newest_at = at;
                a.event = event;
                a.event_field = field;
                a.extras = extras.get_or_insert_with(|| extras_of(line)).clone();
                a.before_fields = !has_fields;
            }
        }
        if measured {
            let m = self.masks.entry(device.to_string()).or_insert([0, 0]);
            m[0] |= bit;
            if late_any {
                m[1] |= bit;
            }
        }
    }

    pub fn levels(&self) -> Levels {
        self.levels
    }

    /// The digest, and the masks, of what was fed so far. `settled`: the day's measurements are final.
    pub fn finish(&self, settled: bool) -> (DayDigest, Masks) {
        let mut late: Vec<LateAgg> = self.aggs.values().filter(|a| a.late > 0).cloned().collect();
        late.sort_by(|a, b| a.device.cmp(&b.device).then_with(|| a.log_type.cmp(&b.log_type)).then_with(|| a.other_tz.cmp(&b.other_tz)));
        let measured = self.masks.values().filter(|m| m[0] != 0).count() as u64;
        let d = DayDigest {
            v: DIGEST_VERSION, day: self.day.format("%Y-%m-%d").to_string(), settled, lines: self.lines, runs: self.runs.len() as u32,
            lines_before_fields: self.before_fields, late, measured, delay_from: self.levels.delay_from, src: BTreeMap::new(),
        };
        (d, self.masks.iter().map(|(k, v)| (k.clone(), *v)).collect())
    }
}

/* ------------------------------------------ the trend's counts ------------------------------------------ */

/// Devices late and measured, for a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub late: u64,
    pub measured: u64,
}

impl Count {
    pub fn pct(&self) -> Option<f64> {
        delay_pct(self.late, self.measured)
    }
    pub fn json(&self) -> Value {
        json!({ "late": self.late, "measured": self.measured, "pct": self.pct().map(|p| (p * 10.0).round() / 10.0) })
    }
}

/// Devices with any measured (and any late) hour among `hours` (a bit mask of IST hours).
pub fn count_hours(masks: &Masks, hours: u32) -> Count {
    let mut c = Count::default();
    for m in masks.values() {
        if m[0] & hours != 0 {
            c.measured += 1;
            if m[1] & hours != 0 {
                c.late += 1;
            }
        }
    }
    c
}

/// The bit mask of `len` hours from `start` (wrapping is the caller's: windows stay in a day).
pub fn hours_mask(start: u32, len: u32) -> u32 {
    (start..(start + len).min(24)).fold(0u32, |m, h| m | (1 << h))
}

/// A settled day's counts for every step the trend draws within a day, kept so the trend does
/// not read the masks again: 12 two-hour, 4 six-hour, 2 twelve-hour windows and the day.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StepCounts {
    pub h2: Vec<Count>,
    pub h6: Vec<Count>,
    pub h12: Vec<Count>,
    pub day: Count,
}

pub fn step_counts(masks: &Masks) -> StepCounts {
    let per = |len: u32| (0..24 / len).map(|i| count_hours(masks, hours_mask(i * len, len))).collect::<Vec<_>>();
    StepCounts { h2: per(2), h6: per(6), h12: per(12), day: count_hours(masks, u32::MAX >> 8) }
}

/// The union of several days' masks, by device: a device measured (late) on any of them.
pub fn union_count<'a>(days: impl Iterator<Item = &'a Masks>) -> Count {
    let mut all: HashMap<&str, (bool, bool)> = HashMap::new();
    for m in days {
        for (d, v) in m {
            let e = all.entry(d.as_str()).or_insert((false, false));
            e.0 |= v[0] != 0;
            e.1 |= v[1] != 0;
        }
    }
    Count { measured: all.values().filter(|v| v.0).count() as u64, late: all.values().filter(|v| v.0 && v.1).count() as u64 }
}

/// Devices measured (and late) in any of several days' hours, each day with its own hours: a
/// device counted once however many of them it is in.
pub fn count_parts(parts: &[(&Masks, u32)]) -> Count {
    let mut all: HashMap<&str, bool> = HashMap::new();
    for (m, hours) in parts {
        for (d, v) in m.iter() {
            if v[0] & hours != 0 {
                let late = all.entry(d.as_str()).or_insert(false);
                *late |= v[1] & hours != 0;
            }
        }
    }
    Count { measured: all.len() as u64, late: all.values().filter(|l| **l).count() as u64 }
}

/// The last `n` clock hours up to `now`, the current one included, IST: each day touched with
/// its hours (today's first). "Last 2 h" at 23:10 is 22:00–23:10.
pub fn last_hours(now: i64, n: u32) -> Vec<(NaiveDate, u32)> {
    let today = ist_date(now);
    let h = ist_hour(now);
    let n = n.clamp(1, 24);
    if h + 1 >= n {
        return vec![(today, hours_mask(h + 1 - n, n))];
    }
    let rest = n - (h + 1);
    vec![(today, hours_mask(0, h + 1)), (today - Duration::days(1), hours_mask(24 - rest, rest))]
}

/* ------------------------------------------ the reports ------------------------------------------ */

/// Why a cluster has no reading on a day, as the report says it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotMeasured {
    pub cluster: String,
    pub name: String,
    /// `all day`, `all 7 days`, `Sat 28 – Sun 29`.
    pub when: String,
    pub days: Vec<String>,
    /// The scheduled tries that day (or week), and how many failed. `None`: none recorded.
    pub tries: Option<u64>,
    pub failed: Option<u64>,
    pub reason: String,
    pub code: Option<String>,
    pub todo: Option<crate::jobs::detail::Todo>,
}

/// A cluster's switches for log delay as they were on a day (recorded by the report timer at
/// the time; `late_job.rs` `record_switches`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switches {
    /// Switched off for log delay (Edit cluster › Collection).
    pub off: bool,
    /// In the scheduled measurement's clusters.
    pub target: bool,
    /// The scheduled measurement armed.
    pub armed: bool,
}

/// What is known of a cluster's day besides its measurements.
#[derive(Clone, Debug, Default)]
pub struct DayFacts {
    /// Tries recorded that day: all, failed, and the last failure's text.
    pub tries: u64,
    pub failed: u64,
    pub last_error: Option<String>,
    /// The switches as recorded that day (today: as they are now). `None`: nothing was recorded,
    /// and then no reason is given from them.
    pub switches: Option<Switches>,
    /// The day is today: the runs may not have reached it yet.
    pub today: bool,
    /// The day is older than the measurements kept (90 days).
    pub past_kept: bool,
}

/// One cluster's input to a day's report.
pub struct ClusterDay<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub levels: Levels,
    pub digest: &'a DayDigest,
    pub facts: DayFacts,
    /// The cluster's event-time fields that are not an ingest time (`event_time_fields` without
    /// the ingest and arrival ones): event_created is shown only when the reading's event time
    /// came from one of them.
    pub event_fields: &'a [&'a str],
}

/// The reason a cluster has no reading, from what was recorded — never a guess at a cause, and
/// never today's settings given as a past day's.
pub fn not_measured_reason(f: &DayFacts) -> (String, Option<String>, Option<crate::jobs::detail::Todo>) {
    use crate::jobs::detail::{redact, what_to_do, ErrorCode};
    if f.past_kept {
        return ("past the 90 days the measurements are kept: what was measured that day was removed, so it is not known".into(), None, None);
    }
    if f.failed > 0 {
        let why = f.last_error.as_deref().map(redact).unwrap_or_default();
        let code = ErrorCode::of(&why);
        let todo = what_to_do(crate::jobs::LOGDELAY_MEASURE, code);
        return (if why.is_empty() { "the tries failed; the run gave no reason".into() } else { why }, Some(code.as_str().to_string()), todo);
    }
    let todo = |label: &str, text: &str, page: &str| Some(crate::jobs::detail::Todo { label: label.into(), text: text.into(), page: page.into() });
    let when = if f.today { "" } else { " (as recorded that day)" };
    if let Some(sw) = f.switches {
        if sw.off {
            return (format!("log delay is switched off for this cluster{when}"), None, todo("Collection", "switch log delay on (Edit cluster › Collection)", "settings"));
        }
        if !sw.target {
            return (format!("not in the scheduled measurement's clusters{when}"), None, todo("Scheduled log delay", "add it to the clusters measured (Config-Management › Data › Scheduled log delay)", "settings"));
        }
        if !sw.armed {
            return (format!("the scheduled measurement is not armed{when}"), None, todo("Scheduled log delay", "arm it (Config-Management › Data › Scheduled log delay)", "settings"));
        }
    }
    if f.tries > 0 {
        return ("read, but no device sent logs in the window".into(), None, None);
    }
    if f.today {
        return ("not measured yet today: no run has reached it since 00:00 IST".into(), None, None);
    }
    match f.switches {
        Some(_) => ("no try was recorded that day: the server or its measurement was not running".into(), None, None),
        None => ("reason not recorded: no try and no setting of that day was kept (ElasticPro keeps them from 0.3.106)".into(), None, None),
    }
}

/// Which levels decide what, said once (the About sheets, the mail, the page's footnote): a
/// reading's late or not is the state it was given when measured — by the levels in force then,
/// never classed again — except another zone's raw minutes, which are held against the delay line
/// now; a row's Delay or Critical is its delay_min against the critical line now.
pub const LEVELS_WHEN: &str = "Late or not: each reading as it was classed when measured, by the levels in force then \
(another zone's raw minutes: against the delay line now). Delay or Critical of a row: its delay_min against the levels now";

/// The delay and critical lines the report's figures are by, in words (`LEVELS_WHEN` first): one
/// pair when every cluster has the same, else each cluster's.
pub fn levels_text(clusters: &[(&str, Levels)]) -> String {
    let n = |v: f64| if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v}") };
    let pair = |l: &Levels| format!("Delay from {} min, Critical over {} min", n(l.delay_from), n(l.critical_over));
    let mut seen: Vec<(f64, f64)> = clusters.iter().map(|(_, l)| (l.delay_from, l.critical_over)).collect();
    seen.dedup();
    seen.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    seen.dedup();
    let now = match (seen.len(), clusters.first()) {
        (0, _) | (_, None) => "each cluster's own levels (Settings › Log delay)".into(),
        (1, Some((_, l))) => format!("{} (every cluster in the report)", pair(l)),
        _ => format!("each cluster's own levels: {}", clusters.iter().map(|(name, l)| format!("{name} {}–{} min", n(l.delay_from), n(l.critical_over))).collect::<Vec<_>>().join("; ")),
    };
    format!("{LEVELS_WHEN}: {now}")
}

/// One row of the owner's format.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub day: String,
    pub date: String,
    pub cluster: String,
    pub cluster_name: String,
    pub company: Option<String>,
    pub branch: Option<String>,
    pub log_type: Option<String>,
    pub zone: Option<String>,
    pub device_ip: Option<String>,
    pub src_hostname: String,
    pub device: Option<String>,
    pub device_status: Option<String>,
    pub delay_min: f64,
    pub level: Level,
    pub other_tz: bool,
    pub event_created: Option<String>,
    pub readings_late: u32,
    pub readings: u32,
    /// Its fields were not read yet when it was measured (before 0.3.106): "—" is not collected.
    pub before_fields: bool,
}

impl Row {
    /// `event_fields`: the cluster's event-time fields that are not an ingest time; an event time
    /// read from any other field (an ingest-time fallback), or from a field not recorded, is not
    /// shown as event_created.
    pub fn of(day: NaiveDate, cluster: &str, name: &str, a: &LateAgg, levels: &Levels, event_fields: &[&str]) -> Row {
        let x = |k: &str| super::extra_ci(&a.extras, k).filter(|v| !v.trim().is_empty()).cloned();
        let avg = round3(a.avg());
        Row {
            day: day.format("%Y-%m-%d").to_string(), date: dmy(day), cluster: cluster.into(), cluster_name: name.into(),
            company: x("company"), branch: x("branch"), log_type: a.log_type.clone(), zone: x("Zone"), device_ip: x("device_ip"),
            src_hostname: a.device.clone(), device: x("device"), device_status: x("device_status"),
            delay_min: avg, level: level_of(avg, levels), other_tz: a.other_tz,
            event_created: a.event.filter(|_| a.event_field.as_deref().is_some_and(|f| event_fields.contains(&f))).map(ist_text),
            readings_late: a.late, readings: a.readings, before_fields: a.before_fields,
        }
    }

    /// The text a Find box matches.
    pub fn haystack(&self) -> String {
        [Some(&self.cluster_name), self.company.as_ref(), self.branch.as_ref(), self.log_type.as_ref(), self.zone.as_ref(), self.device_ip.as_ref(),
         Some(&self.src_hostname), self.device.as_ref(), self.device_status.as_ref()].into_iter().flatten().map(|s| s.to_lowercase()).collect::<Vec<_>>().join(" ")
    }
}

/// Longest delay first; then cluster and device, so the order is the same every time.
pub fn sort_rows(rows: &mut [Row]) {
    rows.sort_by(|a, b| b.delay_min.total_cmp(&a.delay_min).then_with(|| a.cluster_name.cmp(&b.cluster_name))
        .then_with(|| a.src_hostname.cmp(&b.src_hostname)).then_with(|| a.log_type.cmp(&b.log_type)));
}

/// Late devices and their levels (a device's level is its highest row's).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tiles {
    pub devices_late: u64,
    pub devices_measured: u64,
    pub delay: u64,
    pub critical: u64,
    /// Critical devices whose critical row is in another time zone (raw minutes).
    pub critical_other_tz: u64,
    /// Clusters fully measured (`coverage`), partly measured, and in the report.
    pub clusters_measured: u64,
    pub clusters_partly: u64,
    pub clusters: u64,
    /// `nothing_measured`: devices late (and Delay, Critical) are not known — never 0.
    pub nothing_measured: bool,
}

pub fn tiles_of(rows: &[Row]) -> Tiles {
    let mut level: HashMap<(&str, &str), (Level, bool)> = HashMap::new();
    for r in rows {
        let e = level.entry((r.cluster.as_str(), r.src_hostname.as_str())).or_insert((r.level, false));
        if r.level > e.0 {
            *e = (r.level, false);
        }
        if r.level == Level::Critical && e.0 == Level::Critical && r.other_tz {
            e.1 = true;
        }
    }
    let critical = level.values().filter(|l| l.0 == Level::Critical).count() as u64;
    Tiles {
        devices_late: level.len() as u64, critical, delay: level.len() as u64 - critical,
        critical_other_tz: level.values().filter(|l| l.0 == Level::Critical && l.1).count() as u64,
        ..Tiles::default()
    }
}

/// One day's report over some clusters.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayReport {
    pub day: String,
    pub date: String,
    pub tiles: Tiles,
    pub rows: Vec<Row>,
    pub not_measured: Vec<NotMeasured>,
    /// The clusters with readings whose failed tries reach `PARTLY_FAILED_PCT` %: their rows are
    /// listed, but they are not counted as fully measured.
    pub partly: Vec<NotMeasured>,
    /// Per cluster: late rows, coverage and runs, for the export dialog's list and the workbook.
    pub per_cluster: Vec<Value>,
    /// Readings stored before the report fields were read.
    pub lines_before_fields: u64,
    /// The levels the figures are by (`levels_text`).
    pub levels_text: String,
}

/// A partly measured cluster's entry: its runs, and why the rest failed.
fn partly_entry(id: &str, name: &str, when: String, days: Vec<String>, f: &DayFacts) -> NotMeasured {
    let (reason, code, todo) = not_measured_reason(f);
    NotMeasured { cluster: id.into(), name: name.into(), when, days, tries: Some(f.tries), failed: Some(f.failed), reason, code, todo }
}

pub fn day_report(day: NaiveDate, clusters: &[ClusterDay<'_>]) -> DayReport {
    let mut rows = vec![];
    let mut not_measured = vec![];
    let mut partly = vec![];
    let mut per_cluster = vec![];
    let (mut measured_devices, mut measured_clusters, mut partly_clusters, mut before) = (0u64, 0u64, 0u64, 0u64);
    let key = day.format("%Y-%m-%d").to_string();
    for c in clusters {
        let cov = coverage(c.digest.lines, c.facts.tries, c.facts.failed);
        let runs = runs_text(c.digest.runs, c.facts.tries, c.facts.failed);
        if cov == Coverage::NotMeasured {
            let (reason, code, todo) = not_measured_reason(&c.facts);
            not_measured.push(NotMeasured {
                cluster: c.id.into(), name: c.name.into(), when: "all day".into(), days: vec![key.clone()],
                tries: (c.facts.tries > 0).then_some(c.facts.tries), failed: (c.facts.tries > 0).then_some(c.facts.failed), reason, code, todo,
            });
            per_cluster.push(json!({ "cluster": c.id, "name": c.name, "measured": false, "coverage": cov, "runs": runs, "lateRows": 0, "devicesLate": 0 }));
            continue;
        }
        if cov == Coverage::Partly {
            partly_clusters += 1;
            partly.push(partly_entry(c.id, c.name, runs.clone(), vec![key.clone()], &c.facts));
        } else {
            measured_clusters += 1;
        }
        measured_devices += c.digest.measured;
        before += c.digest.lines_before_fields;
        let mine: Vec<Row> = c.digest.late.iter().map(|a| Row::of(day, c.id, c.name, a, &c.levels, c.event_fields)).collect();
        let devs: BTreeSet<&str> = mine.iter().map(|r| r.src_hostname.as_str()).collect();
        per_cluster.push(json!({ "cluster": c.id, "name": c.name, "measured": true, "coverage": cov, "runs": runs, "lateRows": mine.len(), "devicesLate": devs.len() }));
        rows.extend(mine);
    }
    sort_rows(&mut rows);
    let mut tiles = tiles_of(&rows);
    tiles.devices_measured = measured_devices;
    tiles.clusters_measured = measured_clusters;
    tiles.clusters_partly = partly_clusters;
    tiles.clusters = clusters.len() as u64;
    tiles.nothing_measured = nothing_measured(measured_clusters, partly_clusters, Some(measured_devices));
    let levels: Vec<(&str, Levels)> = clusters.iter().map(|c| (c.name, c.levels)).collect();
    DayReport { day: key, date: dmy(day), tiles, rows, not_measured, partly, per_cluster, lines_before_fields: before, levels_text: levels_text(&levels) }
}

/// One device and log type over a week (sheet "By device").
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekDevice {
    #[serde(flatten)]
    pub last: Row,
    pub days_late: u32,
    /// The average of the week's late readings (not of the days' averages).
    pub week_avg: f64,
    pub highest: f64,
    pub highest_on: String,
    pub highest_date: String,
}

/// One day of the week (sheet "Day by day", the line graph).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekDay {
    pub day: String,
    pub date: String,
    pub label: String,
    pub devices_late: u64,
    pub delay: u64,
    pub critical: u64,
    pub clusters_measured: u64,
    pub clusters_partly: u64,
    pub not_measured: Vec<String>,
    pub partly: Vec<String>,
    /// Devices measured that day, and whether nothing was (`nothing_measured`): then the day's
    /// counts are not known, never 0.
    pub devices_measured: u64,
    pub nothing_measured: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeekReport {
    pub week: String,
    pub label: String,
    pub from: String,
    pub to: String,
    pub tiles: Tiles,
    pub days: Vec<WeekDay>,
    pub by_day: Vec<Row>,
    pub by_device: Vec<WeekDevice>,
    pub not_measured: Vec<NotMeasured>,
    pub partly: Vec<NotMeasured>,
    pub per_cluster: Vec<Value>,
    pub lines_before_fields: u64,
    pub levels_text: String,
}

/// `Sat 28 – Sun 29`, `all 7 days`, `Thu 26, Sat 28`.
fn days_words(days: &[NaiveDate], of: usize) -> String {
    if days.len() == of {
        return format!("all {of} days");
    }
    let run = days.windows(2).all(|w| w[1] - w[0] == Duration::days(1));
    let one = |d: &NaiveDate| format!("{} {}", d.format("%a"), d.day());
    match (days.first(), days.last()) {
        (Some(a), Some(b)) if run && a != b => format!("{} – {}", one(a), one(b)),
        _ => days.iter().map(one).collect::<Vec<_>>().join(", "),
    }
}

/// A week's By device key: cluster id, device, log type, and whether the minutes are another
/// zone's raw ones (never averaged with corrected ones).
type DeviceKey = (String, String, Option<String>, bool);

/// A week's report: `days[i]` is each cluster's input for the week's i-th day, in the same
/// cluster order — only the days that have begun (a week still running has fewer than seven);
/// `measured_week` the devices measured in the week, distinct (`union_count`).
pub fn week_report(thu: NaiveDate, days: &[Vec<ClusterDay<'_>>], measured_week: u64) -> WeekReport {
    let dates = week_days(thu);
    let mut by_day = vec![];
    let mut week_days_out = vec![];
    let mut before = 0;
    for (i, list) in days.iter().enumerate() {
        let d = dates.get(i).copied().unwrap_or(thu);
        let r = day_report(d, list);
        before += r.lines_before_fields;
        week_days_out.push(WeekDay {
            day: r.day.clone(), date: r.date.clone(), label: short_day(d), devices_late: r.tiles.devices_late, delay: r.tiles.delay, critical: r.tiles.critical,
            clusters_measured: r.tiles.clusters_measured, clusters_partly: r.tiles.clusters_partly,
            not_measured: r.not_measured.iter().map(|n| n.name.clone()).collect(), partly: r.partly.iter().map(|n| n.name.clone()).collect(),
            devices_measured: r.tiles.devices_measured, nothing_measured: r.tiles.nothing_measured,
        });
        by_day.extend(r.rows);
    }
    // By device: every device and log type late at least once in the week.
    let mut dev: BTreeMap<DeviceKey, (Vec<&Row>, f64, u32)> = BTreeMap::new();
    for list in days {
        for c in list {
            for a in &c.digest.late {
                let e = dev.entry((c.id.to_string(), a.device.clone(), a.log_type.clone(), a.other_tz)).or_insert((vec![], 0.0, 0));
                e.1 += a.sum;
                e.2 += a.late;
            }
        }
    }
    for r in &by_day {
        if let Some(e) = dev.get_mut(&(r.cluster.clone(), r.src_hostname.clone(), r.log_type.clone(), r.other_tz)) {
            e.0.push(r);
        }
    }
    let mut by_device: Vec<WeekDevice> = dev.into_values().filter(|(rows, _, _)| !rows.is_empty()).map(|(rows, sum, n)| {
        let last = rows.iter().max_by(|a, b| a.day.cmp(&b.day)).map(|r| (*r).clone()).unwrap_or_else(|| rows[0].clone());
        let top = rows.iter().max_by(|a, b| a.delay_min.total_cmp(&b.delay_min).then_with(|| b.day.cmp(&a.day))).copied().unwrap_or(rows[0]);
        let on = parse_day(&top.day).map(short_day).unwrap_or_default();
        let days_late = rows.iter().map(|r| r.day.as_str()).collect::<BTreeSet<_>>().len() as u32;
        let (highest, highest_date) = (top.delay_min, top.date.clone());
        let mut last = last;
        last.level = top.level;
        WeekDevice { last, days_late, week_avg: round3(if n == 0 { 0.0 } else { sum / n as f64 }), highest, highest_on: on, highest_date }
    }).collect();
    by_device.sort_by(|a, b| b.days_late.cmp(&a.days_late).then_with(|| b.week_avg.total_cmp(&a.week_avg))
        .then_with(|| a.last.cluster_name.cmp(&b.last.cluster_name)).then_with(|| a.last.src_hostname.cmp(&b.last.src_hostname)));
    by_day.sort_by(|a, b| a.day.cmp(&b.day).then_with(|| b.delay_min.total_cmp(&a.delay_min)).then_with(|| a.cluster_name.cmp(&b.cluster_name))
        .then_with(|| a.src_hostname.cmp(&b.src_hostname)));
    // Tiles over the week: a device's level is its highest row's in the week.
    let mut tiles = tiles_of(&by_day);
    tiles.devices_measured = measured_week;
    // Clusters (`coverage`): measured every day begun = measured; no reading any day = not
    // measured; anything between = partly (the days with none are listed, so are the days whose
    // tries failed too often).
    let n = days.first().map(Vec::len).unwrap_or(0);
    let mut not_measured = vec![];
    let mut partly = vec![];
    let mut per_cluster = vec![];
    let (mut clusters_measured, mut clusters_partly) = (0, 0);
    let words = |ds: &[NaiveDate]| ds.iter().map(|d| d.format("%Y-%m-%d").to_string()).collect::<Vec<_>>();
    for k in 0..n {
        let Some(first) = days.first().and_then(|l| l.get(k)) else { continue };
        let covs: Vec<Coverage> = days.iter().map(|l| l.get(k).map_or(Coverage::NotMeasured, |c| coverage(c.digest.lines, c.facts.tries, c.facts.failed))).collect();
        let on = |want: Coverage| covs.iter().enumerate().filter(|(_, c)| **c == want).map(|(i, _)| dates[i.min(6)]).collect::<Vec<NaiveDate>>();
        let (missing, part_days) = (on(Coverage::NotMeasured), on(Coverage::Partly));
        let cov = if missing.len() == days.len() { Coverage::NotMeasured } else if missing.is_empty() && part_days.is_empty() { Coverage::Measured } else { Coverage::Partly };
        let late_rows = by_day.iter().filter(|r| r.cluster == first.id).count();
        let devs: BTreeSet<&str> = by_day.iter().filter(|r| r.cluster == first.id).map(|r| r.src_hostname.as_str()).collect();
        let sum = |pick: &dyn Fn(Coverage) -> bool| {
            let mut f = DayFacts::default();
            for (l, c) in days.iter().zip(&covs) {
                if let Some(x) = l.get(k).filter(|_| pick(*c)) {
                    f.tries += x.facts.tries;
                    f.failed += x.facts.failed;
                    if x.facts.last_error.is_some() {
                        f.last_error = x.facts.last_error.clone();
                    }
                    (f.switches, f.today, f.past_kept) = (x.facts.switches, x.facts.today, x.facts.past_kept);
                }
            }
            f
        };
        let all = sum(&|_| true);
        let runs: u32 = days.iter().filter_map(|l| l.get(k)).map(|c| c.digest.runs).sum();
        per_cluster.push(json!({ "cluster": first.id, "name": first.name, "measured": cov != Coverage::NotMeasured, "coverage": cov,
                                 "runs": runs_text(runs, all.tries, all.failed), "lateRows": late_rows, "devicesLate": devs.len() }));
        match cov {
            Coverage::Measured => clusters_measured += 1,
            Coverage::Partly => clusters_partly += 1,
            Coverage::NotMeasured => {}
        }
        if !part_days.is_empty() {
            let f = sum(&|c| c == Coverage::Partly);
            partly.push(partly_entry(first.id, first.name, format!("{} · {} failed of {} tries", days_words(&part_days, days.len()), f.failed, f.tries), words(&part_days), &f));
        }
        if missing.is_empty() {
            continue;
        }
        let facts = sum(&|c| c == Coverage::NotMeasured);
        let (reason, code, todo) = not_measured_reason(&facts);
        not_measured.push(NotMeasured {
            cluster: first.id.into(), name: first.name.into(), when: days_words(&missing, days.len()), days: words(&missing),
            tries: (facts.tries > 0).then_some(facts.tries), failed: (facts.tries > 0).then_some(facts.failed), reason, code, todo,
        });
    }
    tiles.clusters_measured = clusters_measured;
    tiles.clusters_partly = clusters_partly;
    tiles.clusters = n as u64;
    tiles.nothing_measured = nothing_measured(clusters_measured, clusters_partly, Some(measured_week));
    let levels: Vec<(&str, Levels)> = days.first().map(|l| l.iter().map(|c| (c.name, c.levels)).collect()).unwrap_or_default();
    WeekReport {
        week: thu.format("%Y-%m-%d").to_string(), label: week_label(thu), from: thu.format("%Y-%m-%d").to_string(),
        to: (thu + Duration::days(7)).format("%Y-%m-%d").to_string(), tiles, days: week_days_out, by_day, by_device, not_measured, partly, per_cluster,
        lines_before_fields: before, levels_text: levels_text(&levels),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(s: &str) -> i64 {
        crate::delay_sink::parse_rfc3339_ms(s).unwrap()
    }
    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }

    #[test]
    fn days_are_ist_whatever_the_process_zone() {
        // 2026-12-02T18:30Z is 00:00 IST on 3 Dec.
        assert_eq!(day_bounds(d("2026-12-03")), (ms("2026-12-02T18:30:00Z"), ms("2026-12-03T18:30:00Z")));
        assert_eq!(ist_date(ms("2026-12-02T18:29:59Z")), d("2026-12-02"));
        assert_eq!(ist_date(ms("2026-12-02T18:30:00Z")), d("2026-12-03"));
        assert_eq!(ist_hour(ms("2026-12-03T08:37:31Z")), 14);
        assert_eq!(ist_text(ms("2026-12-03T08:37:31Z")), "2026-12-03 14:07:31");
        assert_eq!(dmy(d("2026-12-03")), "03-12-2026");
        assert_eq!(parse_day("03-12-2026"), Some(d("2026-12-03")));
    }

    #[test]
    fn a_week_is_thursday_to_thursday_and_built_friday_one_am() {
        // 26 Nov 2026 is a Thursday.
        for day in ["2026-11-26", "2026-11-29", "2026-12-02"] {
            assert_eq!(week_of(d(day)), d("2026-11-26"), "{day}");
        }
        assert_eq!(week_of(d("2026-12-03")), d("2026-12-03"), "a Thursday starts its own week");
        assert_eq!(week_bounds(d("2026-11-26")), (ms("2026-11-25T18:30:00Z"), ms("2026-12-02T18:30:00Z")));
        assert_eq!(week_days(d("2026-11-26")).last().copied(), Some(d("2026-12-02")));
        // Built Fri 4 Dec 01:00 IST = 3 Dec 19:30Z.
        assert_eq!(weekly_build_at(d("2026-11-26")), ms("2026-12-03T19:30:00Z"));
        assert_eq!(latest_weekly(ms("2026-12-03T19:29:59Z")), d("2026-11-19"), "a minute before Friday 01:00 the newest built week is the one before");
        assert_eq!(latest_weekly(ms("2026-12-03T19:30:00Z")), d("2026-11-26"));
        assert_eq!(latest_weekly(ms("2026-12-09T10:00:00Z")), d("2026-11-26"), "all week until the next Friday");
        assert_eq!(next_weekly_at(ms("2026-12-03T19:30:00Z")), ms("2026-12-10T19:30:00Z"));
        assert_eq!(week_label(d("2026-11-26")), "26 Nov – 2 Dec");
    }

    #[test]
    fn the_date_wise_report_is_due_at_one_am_ist_for_the_day_before() {
        assert_eq!(datewise_build_at(d("2026-12-03")), ms("2026-12-03T19:30:00Z"));
        assert_eq!(latest_datewise(ms("2026-12-03T19:29:00Z")), d("2026-12-02"));
        assert_eq!(latest_datewise(ms("2026-12-03T19:30:00Z")), d("2026-12-03"));
        assert_eq!(next_datewise_at(ms("2026-12-03T19:30:00Z")), ms("2026-12-04T19:30:00Z"));
    }

    #[test]
    fn missed_days_are_each_built_within_the_catch_up_and_the_first_tick_only_sets_the_start() {
        let now = ms("2026-12-04T19:30:00Z"); // Sat 5 Dec 01:00 IST
        let week = 7 * 86_400_000;
        assert_eq!(to_build(None, d("2026-12-04"), 1, datewise_build_at, now, week), None, "first tick: the start, no build");
        assert_eq!(to_build(Some(d("2026-12-04")), d("2026-12-04"), 1, datewise_build_at, now, week), Some((vec![], 0)), "built: not again");
        // Down from the 1st to the 5th: each day missed, oldest first.
        assert_eq!(to_build(Some(d("2026-12-01")), d("2026-12-04"), 1, datewise_build_at, now, week),
                   Some((vec![d("2026-12-02"), d("2026-12-03"), d("2026-12-04")], 0)));
        // Weeks step by seven days.
        assert_eq!(to_build(Some(d("2026-11-19")), d("2026-11-26"), 7, weekly_build_at, now, week), Some((vec![d("2026-11-26")], 0)));
    }

    fn line(at: &str, dev: &str, state: &str, raw: f64, ty: Option<&str>, extras: Value) -> Value {
        json!({ "measured_at": ms(at), "device": dev, "state": state, "raw_gap_minutes": raw, "delay_minutes": raw, "event_time": ms(at) - (raw * 60_000.0) as i64,
                "event_field": "event_created", "log_type": ty, "extras": extras, "report_fields": true, "types": null })
    }

    #[test]
    fn delay_min_is_the_average_of_late_readings_only_raw_and_other_zones_listed() {
        let lv = Levels::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        let x = json!({ "company": "Cluster-1", "Zone": "5.30 IST", "device_status": "Active" });
        // fw: 40 and 50 late, 5 on time: the average of the late two is 45, not 31.7.
        b.feed(&line("2026-12-03T00:00:00Z", "fw", "delay", 40.0, Some("firewall"), x.clone()));
        b.feed(&line("2026-12-03T01:00:00Z", "fw", "no_delay", 5.0, Some("firewall"), x.clone()));
        b.feed(&line("2026-12-03T02:00:00Z", "fw", "critical", 70.0, Some("firewall"), x.clone()));
        // A device in another zone: listed, raw (330.059), not zone-corrected.
        b.feed(&line("2026-12-03T03:00:00Z", "pci-app", "other_tz", 330.059, Some("syslog"), json!({ "company": "Cluster-2", "Zone": "UTC" })));
        // Another zone at a negative raw gap is not late; nor a silent one.
        b.feed(&line("2026-12-03T03:00:00Z", "ind", "other_tz", -327.2, Some("syslog"), json!({})));
        b.feed(&line("2026-12-03T03:00:00Z", "quiet", "silent", 300.0, Some("syslog"), json!({})));
        // Outside the IST day: not read.
        b.feed(&line("2026-12-03T18:30:00Z", "fw", "critical", 500.0, Some("firewall"), x.clone()));
        let (dg, masks) = b.finish(true);
        assert_eq!((dg.lines, dg.measured), (6, 3), "six lines in the day; silent measured nothing; the next day's line is not this day's");
        let fw = dg.late.iter().find(|a| a.device == "fw").unwrap();
        assert_eq!((fw.late, fw.readings), (2, 3));
        assert!((fw.avg() - 55.0).abs() < 1e-9, "average of 40 and 70, the on-time 5 left out: {}", fw.avg());
        let pci = dg.late.iter().find(|a| a.device == "pci-app").unwrap();
        assert!(pci.other_tz && (pci.avg() - 330.059).abs() < 1e-9);
        assert!(!dg.late.iter().any(|a| a.device == "ind" || a.device == "quiet"), "only late rows");
        assert_eq!(masks.get("fw").map(|m| m[1].count_ones()), Some(2));
        // The report: longest first, event_created of the newest late reading, IST.
        let c = [ClusterDay { id: "c1", name: "Cluster-1", levels: lv, digest: &dg, facts: DayFacts::default(), event_fields: &["event_created"] }];
        let r = day_report(d("2026-12-03"), &c);
        assert_eq!(r.rows.iter().map(|r| r.src_hostname.as_str()).collect::<Vec<_>>(), ["pci-app", "fw"]);
        assert_eq!(r.rows[0].delay_min, 330.059);
        assert_eq!(r.rows[1].event_created.as_deref(), Some("2026-12-03 06:20:00"), "the 02:00Z reading, 70 min late: event 00:50Z = 06:20 IST");
        assert_eq!(r.rows[1].level, Level::Delay, "55 is under the critical line");
        assert_eq!((r.tiles.devices_late, r.tiles.delay, r.tiles.critical, r.tiles.critical_other_tz), (2, 1, 1, 1));
        assert_eq!(r.rows[0].company.as_deref(), Some("Cluster-2"));
        assert_eq!(r.rows[1].device_ip, None, "absent: — on the page, never a guess");
    }

    #[test]
    fn delay_percent_is_late_over_measured_and_no_data_is_not_zero() {
        assert_eq!(delay_pct(3, 0), None);
        assert_eq!(delay_pct(0, 10), Some(0.0));
        assert_eq!(delay_pct(1, 4), Some(25.0));
        let mut m = Masks::new();
        m.insert("a".into(), [0b11, 0b01]);
        m.insert("b".into(), [0b10, 0]);
        m.insert("c".into(), [0b100, 0b100]);
        assert_eq!(count_hours(&m, hours_mask(0, 2)), Count { late: 1, measured: 2 });
        let s = step_counts(&m);
        assert_eq!((s.h2.len(), s.h6.len(), s.h12.len()), (12, 4, 2));
        assert_eq!(s.day, Count { late: 2, measured: 3 });
        assert_eq!(s.h2[11].pct(), None, "22:00–24:00: nothing measured, no data");
        let mut n = Masks::new();
        n.insert("a".into(), [1, 0]);
        n.insert("z".into(), [1, 1]);
        assert_eq!(union_count([&m, &n].into_iter()), Count { late: 3, measured: 4 }, "a device late on any day is late in the week, once");
        assert_eq!(count_parts(&[(&m, hours_mask(2, 1)), (&n, 1)]), Count { late: 2, measured: 3 }, "c late at 02:00 from one day; a on time and z late at 00:00 from the other");
        let at = ms("2026-12-03T17:40:00Z"); // 23:10 IST
        assert_eq!(last_hours(at, 2), vec![(d("2026-12-03"), hours_mask(22, 2))]);
        let early = ms("2026-12-02T19:00:00Z"); // 00:30 IST on 3 Dec
        assert_eq!(last_hours(early, 2), vec![(d("2026-12-03"), 1), (d("2026-12-02"), 1 << 23)]);
        assert_eq!(trend_word(&[Some(1.0), Some(1.0), None, Some(1.2), Some(2.0), Some(2.5), Some(3.0), Some(2.0)]), Some("rising"));
        assert_eq!(trend_word(&[None, None, None, Some(1.0), Some(1.0), Some(1.0), Some(1.0), Some(1.0)]), None, "one known day in the older half");
    }

    #[test]
    fn a_cluster_with_no_reading_is_listed_at_the_end_never_as_zero_late() {
        let lv = Levels::default();
        let empty = DayDigest::default();
        let (dg, _) = {
            let mut b = DigestBuilder::new(d("2026-12-03"), lv);
            b.feed(&line("2026-12-03T05:00:00Z", "fw", "delay", 40.0, None, json!({})));
            b.finish(true)
        };
        let facts = DayFacts { tries: 24, failed: 24, last_error: Some("connection refused via jump host jh-dc2".into()), switches: Some(Switches { target: true, armed: true, off: false }), ..DayFacts::default() };
        let c = [ClusterDay { id: "c1", name: "Cluster-1", levels: lv, digest: &dg, facts: DayFacts::default(), event_fields: &["event_created"] },
                 ClusterDay { id: "dr", name: "acme-dr-es", levels: lv, digest: &empty, facts, event_fields: &["event_created"] }];
        let r = day_report(d("2026-12-03"), &c);
        assert_eq!((r.tiles.clusters_measured, r.tiles.clusters), (1, 2));
        assert_eq!(r.not_measured.len(), 1);
        let n = &r.not_measured[0];
        assert_eq!((n.name.as_str(), n.when.as_str(), n.tries, n.failed), ("acme-dr-es", "all day", Some(24), Some(24)));
        assert_eq!(n.code.as_deref(), Some("UNREACHABLE"));
        assert!(n.todo.is_some() && n.reason.contains("jh-dc2"));
        assert!(r.rows.iter().all(|r| r.cluster != "dr"), "no rows for it: unknown, not on time");
        assert_eq!(r.per_cluster[1]["measured"], json!(false));
        // Nothing recorded: said so, not invented.
        let (why, _, _) = not_measured_reason(&DayFacts { switches: Some(Switches { target: true, armed: true, off: false }), ..DayFacts::default() });
        assert!(why.contains("no try was recorded"));
    }

    #[test]
    fn the_week_counts_days_late_week_average_and_highest_day() {
        let lv = Levels::default();
        let thu = d("2026-11-26");
        let mut digests = vec![];
        for (i, raws) in [vec![40.0, 50.0], vec![], vec![100.0]].iter().enumerate() {
            let day = thu + Duration::days(i as i64);
            let mut b = DigestBuilder::new(day, lv);
            let (from, _) = day_bounds(day);
            for (k, r) in raws.iter().enumerate() {
                let at = from + (k as i64 + 1) * 3_600_000;
                b.feed(&json!({ "measured_at": at, "device": "fw", "state": "delay", "raw_gap_minutes": r, "delay_minutes": r, "log_type": "firewall", "extras": {}, "report_fields": true }));
            }
            if raws.is_empty() {
                b.feed(&json!({ "measured_at": from + 3_600_000, "device": "fw", "state": "no_delay", "raw_gap_minutes": 2.0, "log_type": "firewall", "extras": {} }));
            }
            digests.push(b.finish(true).0);
        }
        let empty = DayDigest::default();
        let days: Vec<Vec<ClusterDay>> = (0..7).map(|i| vec![ClusterDay { id: "c1", name: "Cluster-1", levels: lv, digest: digests.get(i).unwrap_or(&empty),
            facts: DayFacts { switches: Some(Switches { target: true, armed: true, off: false }), ..DayFacts::default() }, event_fields: &["event_created"] }]).collect();
        let w = week_report(thu, &days, 1);
        assert_eq!(w.by_day.len(), 2);
        assert_eq!(w.by_device.len(), 1);
        let dv = &w.by_device[0];
        assert_eq!(dv.days_late, 2);
        assert!((dv.week_avg - (40.0 + 50.0 + 100.0) / 3.0).abs() < 1e-3, "the week's late readings, not the days' averages: {}", dv.week_avg);
        assert_eq!((dv.highest, dv.highest_on.as_str()), (100.0, "Sat 28 Nov"));
        assert_eq!(w.days.iter().map(|d| d.devices_late).collect::<Vec<_>>(), [1, 0, 1, 0, 0, 0, 0]);
        assert_eq!(w.not_measured.len(), 1);
        assert_eq!(w.not_measured[0].when, "Sun 29 – Wed 2", "the four days with no line");
        assert_eq!(w.tiles.critical, 1, "a device's level is its highest row's in the week");
    }

    fn reading(at: &str, dev: &str, state: &str, corrected: Option<f64>, raw: f64) -> Value {
        json!({ "measured_at": ms(at), "device": dev, "state": state, "delay_minutes": corrected, "raw_gap_minutes": raw,
                "event_time": ms(at) - 60_000, "event_field": "event_created", "log_type": "syslog", "extras": {}, "report_fields": true })
    }

    #[test]
    fn delay_min_is_the_corrected_minutes_and_only_another_zone_is_raw() {
        let lv = Levels::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        // state.rs: a device 40 min late on top of a 330-minute zone — Live says Delay 40.
        b.feed(&reading("2026-12-03T01:00:00Z", "slow", "delay", Some(40.0), 370.0));
        // A cluster stamped ahead: raw 45 − 330 = −285, corrected 45.
        b.feed(&reading("2026-12-03T02:00:00Z", "ahead", "delay", Some(45.0), -285.0));
        // Another zone: raw, flagged; a negative raw gap is not late.
        b.feed(&reading("2026-12-03T03:00:00Z", "utc", "other_tz", Some(0.1), 330.0));
        b.feed(&reading("2026-12-03T03:00:00Z", "west", "other_tz", Some(0.2), -327.0));
        // A delay reading with no minutes of its own: not known, neither late nor measured.
        b.feed(&reading("2026-12-03T04:00:00Z", "nomin", "delay", None, 400.0));
        let (dg, _) = b.finish(true);
        assert_eq!(dg.measured, 4, "slow, ahead, utc, west; not nomin");
        let c = [ClusterDay { id: "c", name: "C", levels: lv, digest: &dg, facts: DayFacts::default(), event_fields: &["event_created"] }];
        let r = day_report(d("2026-12-03"), &c);
        let of = |dev: &str| r.rows.iter().find(|x| x.src_hostname == dev).cloned();
        let slow = of("slow").unwrap();
        assert_eq!((slow.delay_min, slow.level, slow.other_tz), (40.0, Level::Delay, false), "not 370, not Critical");
        assert_eq!(of("ahead").unwrap().delay_min, 45.0, "never a negative delay_min");
        let utc = of("utc").unwrap();
        assert_eq!((utc.delay_min, utc.other_tz), (330.0, true));
        assert!(of("west").is_none() && of("nomin").is_none());
        assert_eq!((r.tiles.devices_late, r.tiles.delay, r.tiles.critical, r.tiles.critical_other_tz), (3, 2, 1, 1), "only the other-zone device is critical: {:?}", r.tiles);
    }

    #[test]
    fn a_device_read_in_both_ways_gets_two_rows_never_one_mixed_average() {
        let lv = Levels::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        b.feed(&reading("2026-12-03T01:00:00Z", "fw", "delay", Some(40.0), 370.0));
        b.feed(&reading("2026-12-03T05:00:00Z", "fw", "other_tz", Some(1.0), 331.0));
        let (dg, _) = b.finish(true);
        let c = [ClusterDay { id: "c", name: "C", levels: lv, digest: &dg, facts: DayFacts::default(), event_fields: &["event_created"] }];
        let r = day_report(d("2026-12-03"), &c);
        let mut got: Vec<(f64, bool)> = r.rows.iter().map(|x| (x.delay_min, x.other_tz)).collect();
        got.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(got, vec![(40.0, false), (331.0, true)]);
        assert_eq!(r.tiles.devices_late, 1, "one device");
    }

    #[test]
    fn an_event_time_from_the_ingest_fallback_is_not_shown_as_event_created() {
        let lv = Levels::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        let mut x = reading("2026-12-03T01:00:00Z", "fw", "delay", Some(40.0), 40.0);
        x["event_field"] = json!("ingested_time");
        b.feed(&x);
        let (dg, _) = b.finish(true);
        let c = [ClusterDay { id: "c", name: "C", levels: lv, digest: &dg, facts: DayFacts::default(), event_fields: &["event_created"] }];
        assert_eq!(day_report(d("2026-12-03"), &c).rows[0].event_created, None, "— on the page, never the ingest time");
    }

    #[test]
    fn one_good_run_and_many_failed_tries_is_partly_measured_never_measured() {
        assert_eq!(coverage(0, 24, 0), Coverage::NotMeasured);
        assert_eq!(coverage(3, 24, 23), Coverage::Partly);
        assert_eq!(coverage(3, 25, 4), Coverage::Measured, "4 of 25 is 16 %: under 20 %");
        assert_eq!(coverage(3, 25, 5), Coverage::Partly, "5 of 25 is 20 %");
        assert_eq!(coverage(3, 25, 1), Coverage::Measured);
        assert_eq!(coverage(3, 0, 0), Coverage::Measured, "tries not recorded: its readings stand");
        assert_eq!(runs_text(1, 24, 23), "measured in 1 of 24 runs");
        let lv = Levels::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        b.feed(&line("2026-12-03T05:00:00Z", "fw", "delay", 40.0, None, json!({})));
        let (dg, _) = b.finish(true);
        let facts = DayFacts { tries: 24, failed: 23, last_error: Some("no answer within 300 s".into()), ..DayFacts::default() };
        let c = [ClusterDay { id: "c", name: "C", levels: lv, digest: &dg, facts, event_fields: &["event_created"] }];
        let r = day_report(d("2026-12-03"), &c);
        assert_eq!((r.tiles.clusters_measured, r.tiles.clusters_partly, r.tiles.clusters), (0, 1, 1));
        assert_eq!(r.partly.len(), 1);
        assert!(r.partly[0].when.contains("1 of 24 runs") && r.partly[0].reason.contains("300 s"), "{:?}", r.partly[0]);
        assert_eq!(r.rows.len(), 1, "its rows are still listed");
        assert_eq!(r.per_cluster[0]["coverage"], json!("partly"));
    }

    #[test]
    fn a_past_day_without_a_recorded_reason_says_so_and_today_is_not_a_failure() {
        let (why, _, _) = not_measured_reason(&DayFacts::default());
        assert!(why.starts_with("reason not recorded"), "{why}");
        let (why, _, _) = not_measured_reason(&DayFacts { today: true, switches: Some(Switches { target: true, armed: true, off: false }), ..DayFacts::default() });
        assert!(why.starts_with("not measured yet today"), "{why}");
        let (why, _, _) = not_measured_reason(&DayFacts { past_kept: true, ..DayFacts::default() });
        assert!(why.contains("past the 90 days"), "{why}");
        let (why, _, _) = not_measured_reason(&DayFacts { switches: Some(Switches { off: true, target: true, armed: true }), ..DayFacts::default() });
        assert!(why.contains("switched off") && why.contains("as recorded that day"), "{why}");
    }

    /// 0.3.107: a day (or week) with nothing measured carries it once — the tiles and each day of
    /// the week — so nothing downstream writes 0 devices late; a cluster whose readings measured no
    /// device (all silent) is nothing measured too.
    #[test]
    fn nothing_measured_is_carried_once_on_the_tiles_and_each_week_day() {
        assert!(nothing_measured(0, 0, None));
        assert!(nothing_measured(1, 0, Some(0)), "readings, but no device measured");
        assert!(!nothing_measured(0, 1, Some(3)));
        assert!(!nothing_measured(1, 0, None), "not recorded (0.3.106 entry): by the clusters");
        let lv = Levels::default();
        let empty = DayDigest::default();
        let mut b = DigestBuilder::new(d("2026-12-03"), lv);
        b.feed(&line("2026-12-03T05:00:00Z", "quiet", "silent", 3.0, None, json!({})));
        let (silent, _) = b.finish(true);
        let on = Some(Switches { target: true, armed: true, off: false });
        let c = [ClusterDay { id: "c", name: "C", levels: lv, digest: &silent, facts: DayFacts { switches: on, ..DayFacts::default() }, event_fields: &[] }];
        let r = day_report(d("2026-12-03"), &c);
        assert_eq!((r.tiles.clusters_measured, r.tiles.devices_measured, r.tiles.nothing_measured), (1, 0, true));
        let thu = d("2026-11-26");
        let days: Vec<Vec<ClusterDay>> = (0..7).map(|_| vec![ClusterDay { id: "c", name: "C", levels: lv, digest: &empty,
            facts: DayFacts { switches: on, ..DayFacts::default() }, event_fields: &[] }]).collect();
        let w = week_report(thu, &days, 0);
        assert!(w.tiles.nothing_measured && w.days.iter().all(|x| x.nothing_measured), "every day unmeasured");
        assert_eq!(serde_json::to_value(&w.days[0]).unwrap()["nothingMeasured"], json!(true));
    }

    #[test]
    fn the_levels_say_late_is_as_classed_when_measured() {
        let t = levels_text(&[("A", Levels::default())]);
        assert!(t.starts_with(LEVELS_WHEN) && t.contains("by the levels in force then") && t.contains("Delay from 30 min, Critical over 60 min"), "{t}");
    }

    #[test]
    fn the_levels_are_said_as_the_clusters_have_them() {
        let a = Levels::default();
        let b = Levels { delay_from: 20.0, critical_over: 45.0, ..Levels::default() };
        assert!(levels_text(&[("A", a), ("B", a)]).contains("every cluster"));
        let two = levels_text(&[("A", a), ("B", b)]);
        assert!(two.contains("B 20–45 min"), "{two}");
    }
}
