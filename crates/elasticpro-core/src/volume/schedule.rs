//! What "today" and "final" mean, and the daily run's tries.
//!
//! Two clocks, on purpose. A *day of data* is the date in the index name, finished when
//! it is before today's UTC date — index names are written in UTC by every shipper this
//! product meets, and the server's own time zone has nothing to do with them. The *run*
//! happens in the volume window in the server's local time (TZ of the core process,
//! `jobs::windows`, docs/JOBS.md "Windows"), and a day it read too soon to be final is read
//! again in the retry window.
//!
//! Everything here takes the time as an argument; only `local_now` and `local_to_ms` read
//! the clock or the zone database, so every rule is testable without either.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};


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

/// The days a scheduled run left not final (`ClusterState::not_final`) that a read at `now_ms`
/// would make final: each ended `FINAL_AFTER_MS` ago or more. What the retry window fetches for a
/// cluster whose run succeeded (docs/JOBS.md "Windows"): the newest day read in the volume window
/// before it could be final — with Asia/Kolkata, the UTC day before yesterday's, final from 05:30
/// IST — and any day the run's own search left short. Empty: the cluster is not touched.
pub fn retry_wanted(not_final: &[String], now_ms: i64) -> Vec<NaiveDate> {
    let mut out: Vec<NaiveDate> = not_final.iter().filter_map(|d| parse_day(d)).filter(|d| final_from(*d) <= now_ms).collect();
    out.sort();
    out.dedup();
    out
}

/// What the retry window's run of one cluster searches (docs/JOBS.md "Windows", owner's decision
/// 2026-12-04), and nothing else — never a backfill day:
/// * the days the cluster's last run left not final (`ClusterState::not_final`) that are past their
///   finality now (`retry_wanted`), and
/// * when the volume window's run of the session did not succeed, the days that run would have
///   searched as its own: `main_failed` is the UTC days the volume window opened and closed on (one
///   day, or two when the window crosses UTC midnight), and the run's own days are each of them and
///   the days before it, `backfill::RUN_OWN_DAYS` in all — UTC yesterday included.
pub fn retry_days(not_final: &[String], now_ms: i64, main_failed: Option<(NaiveDate, NaiveDate)>) -> Vec<NaiveDate> {
    let mut out = retry_wanted(not_final, now_ms);
    if let Some((first, last)) = main_failed {
        let from = first - Duration::days(super::backfill::RUN_OWN_DAYS - 1);
        out.extend(from.iter_days().take_while(|d| *d <= last));
    }
    out.sort();
    out.dedup();
    out
}

/// The days a run of the record keeps in `ClusterState::not_final`: the run's own days
/// (`backfill::RUN_OWN_DAYS`: today and the two UTC days before it) that a search has read (`aggregated_at`) and left not final,
/// still live, and not held back by a closed index (a read cannot make those final; they wait for
/// the index to open). A day never read — one the backfill has queued — is not among them: the
/// retry window reads again only what a read left not final, never a backfill day.
pub fn not_final_own(days: &[&super::Day], today: NaiveDate) -> Vec<String> {
    let from = today - Duration::days(super::backfill::RUN_OWN_DAYS - 1);
    let mut out: Vec<String> = days.iter()
        .filter(|d| d.live && !d.is_final && d.closed_indices == 0 && d.aggregated_at.is_some()
            && parse_day(&d.day).is_some_and(|x| x >= from && x <= today))
        .map(|d| d.day.clone()).collect();
    out.sort();
    out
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

    /// A busy cluster's run waits at most 4 h, then goes anyway.
    #[test]
    fn a_busy_wait_is_capped_at_four_hours() {
        let at_ms = |s: &str| at(s).and_utc().timestamp_millis();
        let since = at_ms("2026-10-29 06:00");
        assert_eq!(busy_wait_until(since, at_ms("2026-10-29 09:59")), Some(at_ms("2026-10-29 10:00")));
        assert_eq!(busy_wait_until(since, at_ms("2026-10-29 10:00")), None, "four hours: run anyway");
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

    /// The 05:30 IST finality (owner's decision 2026-12-03): index days are UTC days, final 24 h
    /// after their UTC end. The 03:00 IST run reads the UTC day before yesterday less than 24 h after
    /// it ended — not final — and the 08:00 IST retry reads it again, final. A UTC server's 03:00 run
    /// is already late enough: nothing for its retry window.
    #[test]
    fn a_day_crosses_its_finality_at_05_30_ist() {
        // 2026-12-03 03:00 IST is 2026-12-02 21:30 UTC.
        let ist = |s: &str| at(s).and_utc().timestamp_millis() - 330 * 60_000;
        let utc = |s: &str| at(s).and_utc().timestamp_millis();
        let run = ist("2026-12-03 03:00");
        assert_eq!(utc_day(run), d("2026-12-02"), "UTC today at 03:00 IST is the 2nd");
        assert_eq!(final_today(run, 0), d("2026-12-01"), "days before the 1st are final; the 1st is not");
        assert_eq!(final_from(d("2026-12-01")), ist("2026-12-03 05:30"), "the 1st is final from 05:30 IST on the 3rd");
        let left = vec!["2026-12-01".to_string(), "2026-12-02".to_string()];
        assert_eq!(retry_wanted(&left, ist("2026-12-03 05:29")), Vec::<NaiveDate>::new());
        assert_eq!(retry_wanted(&left, ist("2026-12-03 08:00")), vec![d("2026-12-01")], "the retry window makes the 1st final; the 2nd waits for tomorrow");
        assert_eq!(final_today(ist("2026-12-03 08:00"), 0), d("2026-12-02"));
        // A UTC server: 03:00 UTC on the 3rd is 27 h after the 1st ended — final already.
        assert_eq!(final_today(utc("2026-12-03 03:00"), 0), d("2026-12-02"));
        let left_utc = vec!["2026-12-02".to_string(), "2026-12-03".to_string()];
        assert_eq!(retry_wanted(&left_utc, utc("2026-12-03 08:00")), Vec::<NaiveDate>::new(), "a UTC server's retry window has nothing to make final");
        // FINAL_AFTER_MS is not shortened.
        assert_eq!(FINAL_AFTER_MS, 24 * 3_600_000);
    }

    /// The retry window's days (owner's decision 2026-12-04): only what is past finality now, and,
    /// for a cluster whose 03:00 run failed, that run's own days — never anything older.
    #[test]
    fn the_retry_window_searches_only_its_own_days() {
        let ist = |s: &str| at(s).and_utc().timestamp_millis() - 330 * 60_000;
        let left = vec!["2026-12-01".to_string(), "2026-12-02".to_string()];
        // The 03:00 IST run of the 3rd succeeded: only the 1st, final since 05:30.
        assert_eq!(retry_days(&left, ist("2026-12-03 08:00"), None), vec![d("2026-12-01")]);
        // It failed (03:00–05:00 IST is the 2nd in UTC): its own days, the 30th to the 2nd — no older day.
        let main = Some((d("2026-12-02"), d("2026-12-02")));
        assert_eq!(retry_days(&left, ist("2026-12-03 08:00"), main),
                   vec![d("2026-11-30"), d("2026-12-01"), d("2026-12-02")]);
        // A volume window across UTC midnight: either day's run's own days.
        let across = Some((d("2026-12-02"), d("2026-12-03")));
        assert_eq!(retry_days(&[], ist("2026-12-03 08:00"), across),
                   vec![d("2026-11-30"), d("2026-12-01"), d("2026-12-02"), d("2026-12-03")]);
        // Nothing left not final and the run went through: nothing to search.
        assert!(retry_days(&[], ist("2026-12-03 08:00"), None).is_empty());
    }

    #[test]
    fn a_run_keeps_its_own_days_that_are_not_final() {
        let day = |k: &str, is_final: bool, live: bool, closed: u64| super::super::Day { day: k.into(), is_final, live, closed_indices: closed, aggregated_at: Some(1), ..Default::default() };
        let mut days = vec![day("2026-11-28", false, true, 0), day("2026-11-29", false, true, 0), day("2026-11-30", true, true, 0),
                            day("2026-12-01", false, true, 0), day("2026-12-02", false, true, 2), day("2026-12-03", false, false, 0)];
        // Never read by a search (the backfill's, queued): not a day a read left not final.
        days.push(super::super::Day { aggregated_at: None, ..day("2026-12-03", false, true, 0) });
        let refs: Vec<&super::super::Day> = days.iter().collect();
        assert_eq!(not_final_own(&refs, d("2026-12-03")), vec!["2026-12-01".to_string()],
                   "older than the run's own days, final, held by a closed index, gone or never read: left out");
        // The run's own days are `backfill::RUN_OWN_DAYS`, one definition: on the 4th, the 1st is
        // the backfill's, not the run's.
        assert!(not_final_own(&refs, d("2026-12-04")).is_empty());
    }
}
