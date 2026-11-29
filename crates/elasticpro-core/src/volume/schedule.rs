//! When the daily run is due, and what "today" means.
//!
//! Two clocks, on purpose. A *day of data* is the date in the index name, finished when
//! it is before today's UTC date — index names are written in UTC by every shipper this
//! product meets, and the server's own time zone has nothing to do with them. The *run*
//! happens at `collectAt` in the server's local time (TZ of the core process), because
//! that is how an operator says "after the night's indices roll over, before we start".
//!
//! Everything here takes the time as an argument; only `local_now` and `local_to_ms` read
//! the clock or the zone database, so every rule is testable without either.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};

/// What the daily run does in a heavy-job window that leaves its own place out (docs/JOBS.md
/// "Per-cluster switches"): `Shift::of`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    /// This window session has had its run.
    NotDue,
    /// Due, but the window is closed: it waits for the window.
    Closed,
    /// The window is open, but the newest UTC day closed less than the run's usual margin ago;
    /// a later moment of this window session is far enough past UTC midnight: wait for it.
    Hold,
    /// Run now. `margin_ms` > 0: no moment of this window session is far enough past UTC
    /// midnight, so the run goes now and leaves a day that ended less than `margin_ms` ago not
    /// final — the next run makes it final.
    Run { margin_ms: u64 },
}

const DAY_MS: i64 = 86_400_000;

impl Shift {
    /// The window session `local` falls in, named by the date it ends on: a window across midnight
    /// (22–06) is one session from 22:00 to 06:00, the next day's date — so 22:00 and the 00:00
    /// after it are the same session, and one run covers it.
    pub fn session(local: NaiveDateTime, h: crate::collection::Hours) -> NaiveDate {
        use chrono::Timelike;
        if h.from > h.to && local.hour() >= h.from as u32 { local.date() + Duration::days(1) } else { local.date() }
    }

    /// The rule. The run's margin is how far past UTC midnight its own place (`start`, on this
    /// local date) lies — 06:00 IST is 00:30 UTC, 30 minutes — so a shifted run never makes a day
    /// final sooner after it ended than the run at its own place would. `to_ms` turns a local time
    /// into unix ms (`local_to_ms`; the tests give a fixed offset). `last`: the session last run.
    pub fn of(local: NaiveDateTime, start: NaiveTime, h: crate::collection::Hours, last: Option<NaiveDate>,
              to_ms: &dyn Fn(NaiveDateTime) -> Option<i64>) -> (Shift, NaiveDate) {
        let session = Shift::session(local, h);
        if last.is_some_and(|l| l >= session) {
            return (Shift::NotDue, session);
        }
        if !h.open_at(local) {
            return (Shift::Closed, session);
        }
        let tod = |t: NaiveDateTime| to_ms(t).map(|ms| ms.rem_euclid(DAY_MS));
        let margin = tod(local.date().and_time(start)).unwrap_or(0);
        if tod(local).is_none_or(|x| x >= margin) {
            return (Shift::Run { margin_ms: 0 }, session);
        }
        let mut t = local;
        while t - local < Duration::hours(24) {
            t += Duration::minutes(15);
            if !h.open_at(t) {
                break;
            }
            if tod(t).is_some_and(|x| x >= margin) {
                return (Shift::Hold, session);
            }
        }
        (Shift::Run { margin_ms: margin as u64 }, session)
    }
}

/// `HH:MM`, 00:00 to 23:59. Leading zeros required: this is a setting, not free text.
pub fn parse_hhmm(s: &str) -> Option<NaiveTime> {
    let b = s.trim().as_bytes();
    if b.len() != 5 || b[2] != b':' || !b.iter().enumerate().all(|(i, c)| i == 2 || c.is_ascii_digit()) {
        return None;
    }
    let s = s.trim();
    let (h, m) = (s[0..2].parse::<u32>().ok()?, s[3..5].parse::<u32>().ok()?);
    NaiveTime::from_hms_opt(h, m, 0).filter(|_| h < 24 && m < 60)
}

/// The UTC date of an instant.
pub fn utc_day(now_ms: i64) -> NaiveDate {
    chrono::DateTime::from_timestamp_millis(now_ms).map(|d| d.date_naive()).unwrap_or_default()
}

/// How long after a day ended (UTC midnight) it must have been read for its figures to be final.
/// Documents keep arriving after midnight — late shippers, devices behind a queue — and a day
/// read minutes after it ended would be frozen short. The one number: the daily record, the
/// hosts day files and the files' "not final" notes all read it.
pub const FINAL_AFTER_MS: i64 = 24 * 3_600_000;

/// The first instant a read of day `d` is final.
pub fn final_from(d: NaiveDate) -> i64 {
    (d + Duration::days(1)).and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp_millis()).unwrap_or(i64::MAX - FINAL_AFTER_MS) + FINAL_AFTER_MS
}

/// Days before this date are final when read at `now_ms`. `margin_ms` is a run's own margin
/// (`Shift`), with `FINAL_AFTER_MS` its floor.
pub fn final_today(now_ms: i64, margin_ms: u64) -> NaiveDate {
    utc_day(now_ms - (margin_ms as i64).max(FINAL_AFTER_MS))
}

/// `YYYY-MM-DD`.
pub fn day_key(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

pub fn parse_day(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().filter(|_| s.len() == 10)
}

/// `YYYY-MM` of a date.
pub fn month_key(d: NaiveDate) -> String {
    d.format("%Y-%m").to_string()
}

/// Every `YYYY-MM` from `from`'s month to `to`'s, oldest first.
pub fn months_between(from: NaiveDate, to: NaiveDate) -> Vec<String> {
    use chrono::Datelike;
    let (mut y, mut m) = (from.year(), from.month());
    let mut out = vec![];
    while (y, m) <= (to.year(), to.month()) {
        out.push(format!("{y:04}-{m:02}"));
        (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    }
    out
}

/// The first day of the month `keep_months - 1` months before `today`'s: the oldest month
/// the record keeps. `keep_months` 1 keeps only the current month.
pub fn oldest_kept_month(today: NaiveDate, keep_months: u32) -> NaiveDate {
    use chrono::Datelike;
    let back = keep_months.max(1) as i32 - 1;
    let total = today.year() * 12 + today.month0() as i32 - back;
    NaiveDate::from_ymd_opt(total.div_euclid(12), total.rem_euclid(12) as u32 + 1, 1).unwrap_or(today)
}

/// Whether the scheduled run is due: local time is past `collect_at` and today's run has
/// not happened. `last` is the local date of the last scheduled run, persisted — so a
/// restart after the run does not repeat it, and a restart after a missed one (the core
/// was down at `collect_at`) runs it once, at the first tick.
pub fn is_due(local_now: NaiveDateTime, collect_at: NaiveTime, last: Option<NaiveDate>) -> bool {
    let today = local_now.date();
    local_now.time() >= collect_at && last.is_none_or(|l| l < today)
}

/// When the next scheduled run will happen, local time. Today's `collect_at` if today's
/// has not happened yet; otherwise tomorrow's. A run that is overdue (due now) answers now.
pub fn next_run(local_now: NaiveDateTime, collect_at: NaiveTime, last: Option<NaiveDate>) -> NaiveDateTime {
    let today = local_now.date();
    if last.is_some_and(|l| l >= today) {
        return (today + Duration::days(1)).and_time(collect_at);
    }
    if local_now.time() >= collect_at {
        return local_now;
    }
    today.and_time(collect_at)
}

/* ------------------------------ within 24 hours (0.3.103) ------------------------------ */

/// After a failed try the day's run is tried again this soon…
pub const RETRY_FIRST_MS: i64 = 15 * 60_000;
/// …and after that every hour, until it succeeds or the next day's run takes over.
pub const RETRY_LATER_MS: i64 = 60 * 60_000;
/// A busy cluster's run waits this long at most; past it the run goes anyway — the collection
/// asks one thing at a time, and its backfill still pauses for query pressure.
pub const BUSY_WAIT_CAP_MS: i64 = 4 * 3_600_000;

/// A day's scheduled run that has not succeeded yet, kept in the cluster's `state.json` so a
/// restart neither forgets it nor hands it a fresh set of tries. Gone once the day succeeds.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DayTries {
    /// The day the run is for (`YYYY-MM-DD`, what `lastScheduledDay` becomes on success).
    pub day: String,
    /// Tries started for it. Counted before the run begins, so a run that takes the process down
    /// is a failed try — retried on the same rule, not again by every restart.
    pub tries: u32,
    /// When it is tried again (epoch ms), after a try that failed. `None`: as soon as it may go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    /// Since when it has waited for its busy cluster (epoch ms): the wait ends at
    /// `BUSY_WAIT_CAP_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_since: Option<i64>,
}

/// How long after the `tries`-th failed try the next one goes.
pub fn retry_wait_ms(tries: u32) -> i64 {
    if tries <= 1 { RETRY_FIRST_MS } else { RETRY_LATER_MS }
}

impl DayTries {
    /// These tries, when they are for `day`; a fresh set otherwise.
    pub fn for_day(t: Option<&DayTries>, day: &str) -> DayTries {
        t.filter(|t| t.day == day).cloned().unwrap_or_else(|| DayTries { day: day.to_string(), ..DayTries::default() })
    }

    /// A try begins at `now_ms`: counted, and its retry time set now — a run that never reports
    /// back (the process went down) is retried at that time.
    pub fn begin(&mut self, now_ms: i64) {
        self.tries += 1;
        self.retry_at = Some(now_ms + retry_wait_ms(self.tries));
    }

    /// The try ended for a reason that passes and is not the cluster's fault to count (the
    /// emergency stop; a cluster that turned busy): given back, tried again as soon as it may go.
    pub fn give_back(&mut self) {
        self.tries = self.tries.saturating_sub(1);
        self.retry_at = None;
    }
}

/// Whether the day `day`'s run waits for its retry at `now_ms`: the time it waits for, if so.
pub fn retry_pending(t: Option<&DayTries>, day: &str, now_ms: i64) -> Option<i64> {
    t.filter(|t| t.day == day).and_then(|t| t.retry_at).filter(|at| *at > now_ms)
}

/// An earlier day whose run failed and whose retry has come, though the day's own place has
/// passed (after midnight, before `collectAt`): that day, to run for now. `last`: the last day
/// that succeeded.
pub fn retry_due(t: Option<&DayTries>, last: Option<NaiveDate>, now_ms: i64) -> Option<NaiveDate> {
    let t = t?;
    let day = parse_day(&t.day)?;
    (t.tries > 0 && last.is_none_or(|l| l < day) && t.retry_at.is_some_and(|at| at <= now_ms)).then_some(day)
}

/// What a busy cluster's due run does at `now_ms`, having waited since `busy_since`: `Some(until)`
/// — it waits, at most until then; `None` — the wait is over, it runs anyway.
pub fn busy_wait_until(busy_since: i64, now_ms: i64) -> Option<i64> {
    let until = busy_since + BUSY_WAIT_CAP_MS;
    (now_ms < until).then_some(until)
}

/// `HH:MM` of an epoch ms in the server's zone, for the run log's words.
pub fn local_hhmm(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).earliest().map(|d| d.format("%H:%M").to_string()).unwrap_or_else(|| "—".into())
}

/// The server's local time now (TZ of the process; UTC when the zone is unknown).
pub fn local_now() -> NaiveDateTime {
    chrono::Local::now().naive_local()
}

/// The server's zone, the one every schedule and local day uses (`chrono::Local`, the
/// process's `TZ`): its IANA name when it can be told, and the offset now in minutes. `PING`
/// carries both (`tz`, `tzOffsetMinutes`) so the pages show times in the server's zone.
pub fn server_zone() -> (Option<String>, i32) {
    let link = std::fs::read_link("/etc/localtime").ok();
    let file = std::fs::read_to_string("/etc/timezone").ok();
    let name = zone_name(std::env::var("TZ").ok().as_deref(), file.as_deref(), link.as_deref());
    (name, chrono::Local::now().offset().local_minus_utc() / 60)
}

/// The zone's IANA name from, in order: `TZ` (`Asia/Kolkata`, `:Asia/Kolkata`, `UTC`), the
/// `/etc/timezone` text, the `/etc/localtime` link (`…/zoneinfo/Asia/Kolkata`). `None` when
/// none says one — unknown, never a guess (a `TZ` rule like `IST-5:30` names no zone).
pub fn zone_name(tz: Option<&str>, etc_timezone: Option<&str>, localtime: Option<&std::path::Path>) -> Option<String> {
    let iana = |s: &str| {
        let s = s.trim().trim_start_matches(':');
        let s = s.strip_prefix("/usr/share/zoneinfo/").unwrap_or(s);
        let ok = !s.is_empty() && s.len() <= 64 && (s.contains('/') || matches!(s, "UTC" | "GMT" | "Etc/UTC"))
            && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
            && !s.starts_with('/') && !s.contains("..");
        ok.then(|| s.to_string())
    };
    if let Some(t) = tz.filter(|t| !t.trim().is_empty()) {
        return iana(t);
    }
    etc_timezone.and_then(iana).or_else(|| {
        let l = localtime?.to_string_lossy().to_string();
        l.split_once("zoneinfo/").and_then(|(_, z)| iana(z))
    })
}

/// A local time as epoch ms. In a DST gap the earlier reading is taken; a time that does
/// not exist at all is `None`, which the status shows as "not known".
pub fn local_to_ms(t: NaiveDateTime) -> Option<i64> {
    use chrono::TimeZone;
    chrono::Local.from_local_datetime(&t).earliest().map(|d| d.timestamp_millis())
}

#[cfg(test)]
mod shift_tests {
    use super::*;
    use crate::collection::Hours;

    /// A fixed offset, as Asia/Kolkata (+05:30) or UTC.
    fn at_offset(minutes: i64) -> impl Fn(NaiveDateTime) -> Option<i64> {
        move |t: NaiveDateTime| Some(t.and_utc().timestamp_millis() - minutes * 60_000)
    }
    fn at(d: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, d).unwrap().and_hms_opt(h, m, 0).unwrap()
    }
    fn six() -> NaiveTime {
        NaiveTime::from_hms_opt(6, 0, 0).unwrap()
    }

    #[test]
    fn ist_00_06_runs_at_midnight_with_the_utc_day_long_closed() {
        let ist = at_offset(330);
        let w = Hours::new(0, 6).unwrap();
        // 00:00 IST is 18:30 UTC: the newest wanted day (the UTC day before) ended 18.5 h ago,
        // far past the 30 minutes 06:00 IST (00:30 UTC) gives: final as at the usual place.
        assert_eq!(Shift::of(at(21, 0, 0), six(), w, None, &ist), (Shift::Run { margin_ms: 0 }, NaiveDate::from_ymd_opt(2026, 11, 21).unwrap()));
        assert_eq!(Shift::of(at(21, 3, 0), six(), w, NaiveDate::from_ymd_opt(2026, 11, 21), &ist).0, Shift::NotDue, "once a session");
        assert_eq!(Shift::of(at(21, 9, 0), six(), w, NaiveDate::from_ymd_opt(2026, 11, 20), &ist).0, Shift::Closed);
        // 05:45 IST is 00:15 UTC — the UTC day ended 15 minutes ago, and the window shuts at 06:00:
        // run, but leave that day not final (30 min margin).
        assert_eq!(Shift::of(at(21, 5, 45), six(), w, NaiveDate::from_ymd_opt(2026, 11, 20), &ist).0, Shift::Run { margin_ms: 30 * 60_000 });
    }

    #[test]
    fn ist_22_06_runs_once_a_session_at_22_and_never_twice_in_a_night() {
        let ist = at_offset(330);
        let w = Hours::new(22, 6).unwrap();
        let (s, session) = Shift::of(at(20, 22, 0), six(), w, None, &ist);
        assert_eq!(s, Shift::Run { margin_ms: 0 }, "22:00 IST is 16:30 UTC: yesterday's UTC day long closed");
        assert_eq!(session, NaiveDate::from_ymd_opt(2026, 11, 21).unwrap(), "the session ends on the 21st");
        // Marked with its session: the 00:00 that follows is the same session — no second run.
        assert_eq!(Shift::of(at(21, 0, 0), six(), w, Some(session), &ist).0, Shift::NotDue);
        assert_eq!(Shift::of(at(21, 12, 0), six(), w, Some(session), &ist).0, Shift::NotDue);
        assert_eq!(Shift::of(at(21, 22, 0), six(), w, Some(session), &ist).0, Shift::Run { margin_ms: 0 }, "the next night's");
    }

    #[test]
    fn a_window_with_no_moment_far_enough_past_utc_midnight_runs_and_leaves_the_day_not_final() {
        // A UTC server, 00–06, collectAt 06:00: its margin is 6 h, and every moment of the window
        // is less than 6 h past UTC midnight.
        let utc = at_offset(0);
        let w = Hours::new(0, 6).unwrap();
        assert_eq!(Shift::of(at(21, 0, 0), six(), w, None, &utc).0, Shift::Run { margin_ms: 6 * 3_600_000 });
        // A window 02–10 there: at 02:00 too soon, 06:00 is inside — wait for it.
        let w2 = Hours::new(2, 10).unwrap();
        assert_eq!(Shift::of(at(21, 2, 0), six(), w2, None, &utc).0, Shift::Hold);
        assert_eq!(Shift::of(at(21, 6, 0), six(), w2, None, &utc).0, Shift::Run { margin_ms: 0 });
    }
}

#[cfg(test)]
mod zone_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_zone_is_named_from_tz_then_the_system_files_and_unknown_otherwise() {
        assert_eq!(zone_name(Some("Asia/Kolkata"), None, None).as_deref(), Some("Asia/Kolkata"));
        assert_eq!(zone_name(Some(":Asia/Kolkata"), Some("Europe/Berlin"), None).as_deref(), Some("Asia/Kolkata"), "TZ first");
        assert_eq!(zone_name(Some("UTC"), None, None).as_deref(), Some("UTC"));
        assert_eq!(zone_name(Some("IST-5:30"), Some("Asia/Kolkata"), None), None, "a TZ rule names no zone: unknown, not the file's");
        assert_eq!(zone_name(None, Some("Asia/Kolkata\n"), None).as_deref(), Some("Asia/Kolkata"));
        assert_eq!(zone_name(None, None, Some(Path::new("/usr/share/zoneinfo/America/New_York"))).as_deref(), Some("America/New_York"));
        assert_eq!(zone_name(None, None, Some(Path::new("../zoneinfo/Etc/UTC"))).as_deref(), Some("Etc/UTC"));
        assert_eq!(zone_name(None, None, None), None);
        assert_eq!(zone_name(Some("../../etc/passwd"), None, None), None);
        let (_, off) = server_zone();
        assert!((-14 * 60..=14 * 60).contains(&off));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }
    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }

    #[test]
    fn hhmm_is_strict() {
        assert_eq!(parse_hhmm("06:00"), NaiveTime::from_hms_opt(6, 0, 0));
        assert_eq!(parse_hhmm("23:59"), NaiveTime::from_hms_opt(23, 59, 0));
        assert_eq!(parse_hhmm("00:00"), NaiveTime::from_hms_opt(0, 0, 0));
        for bad in ["24:00", "6:00", "06:60", "0600", "06-00", "", "aa:bb", "06:00:00", "+6:00"] {
            assert_eq!(parse_hhmm(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn due_once_a_local_day_after_collect_at() {
        let six = parse_hhmm("06:00").unwrap();
        // Before collectAt: not due, even with no run ever.
        assert!(!is_due(at("2026-10-29 05:59"), six, None));
        // At and after: due, once.
        assert!(is_due(at("2026-10-29 06:00"), six, None));
        assert!(is_due(at("2026-10-29 06:00"), six, Some(d("2026-10-28"))));
        // The run happened today: no repeat the same local day, restart or not.
        assert!(!is_due(at("2026-10-29 06:01"), six, Some(d("2026-10-29"))));
        assert!(!is_due(at("2026-10-29 23:59"), six, Some(d("2026-10-29"))));
        // Tomorrow it is due again, not before collectAt.
        assert!(!is_due(at("2026-10-30 05:00"), six, Some(d("2026-10-29"))));
        assert!(is_due(at("2026-10-30 06:00"), six, Some(d("2026-10-29"))));
    }

    #[test]
    fn a_missed_run_after_restart_runs_once() {
        let six = parse_hhmm("06:00").unwrap();
        // Down from 05:00 to 09:30: the first tick after the restart runs it...
        assert!(is_due(at("2026-10-29 09:30"), six, Some(d("2026-10-28"))));
        // ...and records today, so the next tick and the next restart do not.
        assert!(!is_due(at("2026-10-29 09:31"), six, Some(d("2026-10-29"))));
        // Down for days: still one run, not one per missed day.
        assert!(is_due(at("2026-10-29 09:30"), six, Some(d("2026-10-20"))));
        assert!(!is_due(at("2026-10-29 09:31"), six, Some(d("2026-10-29"))));
    }

    /// 0.3.103: the day is done only after it succeeded; a failed try is tried again 15 min later,
    /// then hourly; a restart keeps the count (it is in `state.json`).
    #[test]
    fn a_failed_day_is_tried_again_15_min_then_hourly() {
        let at_ms = |s: &str| at(s).and_utc().timestamp_millis();
        let mut t = DayTries::for_day(None, "2026-10-29");
        t.begin(at_ms("2026-10-29 06:00"));
        assert_eq!(t.retry_at, Some(at_ms("2026-10-29 06:15")));
        assert_eq!(retry_pending(Some(&t), "2026-10-29", at_ms("2026-10-29 06:14")), Some(at_ms("2026-10-29 06:15")), "waits for its retry");
        assert_eq!(retry_pending(Some(&t), "2026-10-29", at_ms("2026-10-29 06:15")), None, "then goes");
        // Through JSON, as a restart reads it: the same tries.
        let back: DayTries = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
        let mut t = back;
        t.begin(at_ms("2026-10-29 06:15"));
        assert_eq!(t.retry_at, Some(at_ms("2026-10-29 07:15")), "then hourly");
        t.begin(at_ms("2026-10-29 07:15"));
        assert_eq!((t.tries, t.retry_at), (3, Some(at_ms("2026-10-29 08:15"))));
        // A stop, or a cluster that turned busy, gives the try back: tried as soon as it may go.
        t.give_back();
        assert_eq!((t.tries, t.retry_at), (2, None));
        // Another day's tries are not these.
        assert_eq!(DayTries::for_day(Some(&t), "2026-10-30").tries, 0);
        assert_eq!(retry_pending(Some(&t), "2026-10-30", at_ms("2026-10-29 06:00")), None);
    }

    /// A day still failing at midnight is tried at its retry time, before the next day's
    /// `collectAt` — the measurement comes within 24 h.
    #[test]
    fn a_failed_day_is_retried_after_midnight() {
        let at_ms = |s: &str| at(s).and_utc().timestamp_millis();
        let t = DayTries { day: "2026-10-29".into(), tries: 5, retry_at: Some(at_ms("2026-10-30 01:00")), busy_since: None };
        assert_eq!(retry_due(Some(&t), Some(d("2026-10-28")), at_ms("2026-10-30 00:59")), None);
        assert_eq!(retry_due(Some(&t), Some(d("2026-10-28")), at_ms("2026-10-30 01:00")), Some(d("2026-10-29")));
        assert_eq!(retry_due(Some(&t), Some(d("2026-10-29")), at_ms("2026-10-30 01:00")), None, "it succeeded since");
        assert_eq!(retry_due(Some(&DayTries { retry_at: None, ..t.clone() }), None, at_ms("2026-10-30 01:00")), None, "nothing to retry");
        assert_eq!(retry_due(Some(&DayTries { tries: 0, ..t }), None, at_ms("2026-10-30 01:00")), None, "never tried");
    }

    /// A busy cluster's run waits at most 4 h, then goes anyway.
    #[test]
    fn a_busy_wait_is_capped_at_four_hours() {
        let at_ms = |s: &str| at(s).and_utc().timestamp_millis();
        let since = at_ms("2026-10-29 06:00");
        assert_eq!(busy_wait_until(since, at_ms("2026-10-29 09:59")), Some(at_ms("2026-10-29 10:00")));
        assert_eq!(busy_wait_until(since, at_ms("2026-10-29 10:00")), None, "four hours: run anyway");
    }

    #[test]
    fn next_run_is_today_tomorrow_or_now() {
        let six = parse_hhmm("06:00").unwrap();
        assert_eq!(next_run(at("2026-10-29 05:00"), six, Some(d("2026-10-28"))), at("2026-10-29 06:00"));
        assert_eq!(next_run(at("2026-10-29 07:00"), six, Some(d("2026-10-29"))), at("2026-10-30 06:00"));
        assert_eq!(next_run(at("2026-10-29 07:00"), six, None), at("2026-10-29 07:00"), "overdue: now");
        assert_eq!(next_run(at("2026-12-31 07:00"), six, Some(d("2026-12-31"))), at("2027-01-01 06:00"));
    }

    #[test]
    fn utc_day_and_kept_months() {
        // 2026-10-29T23:30:00Z and 00:30 the next day.
        assert_eq!(utc_day(1_793_316_600_000), d("2026-10-29"));
        assert_eq!(utc_day(1_793_320_200_000), d("2026-10-30"));
        assert_eq!(oldest_kept_month(d("2026-10-29"), 13), d("2025-10-01"));
        assert_eq!(oldest_kept_month(d("2026-10-29"), 1), d("2026-10-01"));
        assert_eq!(oldest_kept_month(d("2026-01-15"), 2), d("2025-12-01"));
        assert_eq!(oldest_kept_month(d("2026-03-01"), 36), d("2023-04-01"));
        assert_eq!(parse_day("2026-02-30"), None);
        assert_eq!(parse_day("2026-1-01"), None);
    }
}
