//! When the daily collections may run by themselves (docs/JOBS.md "Windows", owner's decision
//! 2026-12-03): the one definition every timer, every "next run" and every page reads.
//!
//! * `volume.daily` (the daily volume record) collects in its **volume window** [03:00–05:00].
//! * `hosts.collect` (volume by host) collects in its **hosts window** [05:00–07:00].
//! * Both share one **retry window** [08:00–09:00]: only what failed, or is not final yet, is
//!   fetched again there — that cluster and that day, nothing else.
//! * Outside them neither job starts anything by itself: no run, no retry, no backfill. A person's
//!   run (Collect now, `JOB_RUN`, `VOLUME_RUN`) goes at any hour, as before.
//!
//! Times are the server's local time (`chrono::Local`, the process's `TZ`; Asia/Kolkata on the
//! hosted stack). A window may cross midnight (`from` > `to`); its **session** is named by the date
//! it opened on, and a retry window belongs to the latest session of the job's own window that
//! opened before it. Kept in `controls.json` (`overall.windows`, `JOB_SETTINGS_SET`); the heavy-job
//! hours, quiet hours, the emergency stop, pause and the per-cluster switches still apply inside
//! a window — they can only narrow it.
//!
//! Pure: every function takes the time as an argument. Nothing here sends a cluster anything.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The reason a scheduled collection still going when its window ends stops with: its run's part
/// is `deferred` with these words first (docs/JOBS.md "Windows").
pub const WINDOW_CLOSED: &str = "window closed";

/// Clusters start in the first `1/SPREAD_SHARE` of a window (`jobs::spread`): the rest of it is
/// room for the run itself and for a failed try's retry.
pub const SPREAD_SHARE: i64 = 2;

/// `HH:MM` as a setting writes it.
fn hhmm(t: NaiveTime) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// One window of the day: `[from, to)` in the server's local time, across midnight when `to` is
/// earlier than `from`. Never empty: `from` and `to` differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub from: NaiveTime,
    pub to: NaiveTime,
}

impl Window {
    /// `None` for an empty window (`from` = `to`).
    pub fn new(from: NaiveTime, to: NaiveTime) -> Option<Window> {
        (from != to).then_some(Window { from, to })
    }

    /// Whole minutes, as the settings carry them.
    pub fn hm(fh: u32, fm: u32, th: u32, tm: u32) -> Option<Window> {
        Window::new(NaiveTime::from_hms_opt(fh, fm, 0)?, NaiveTime::from_hms_opt(th, tm, 0)?)
    }

    /// `"03:00"`, `"05:00"`, strict (`volume::schedule::parse_hhmm`).
    pub fn parse(from: &str, to: &str) -> Result<Window, String> {
        let p = |s: &str| crate::volume::schedule::parse_hhmm(s).ok_or_else(|| format!("{s:?} is not a time: use HH:MM, for example 03:00"));
        Window::new(p(from)?, p(to)?).ok_or_else(|| "a window must not start and end at the same time".to_string())
    }

    /// "03:00–05:00".
    pub fn text(&self) -> String {
        format!("{}–{}", hhmm(self.from), hhmm(self.to))
    }

    /// Its length.
    pub fn length(&self) -> Duration {
        let d = self.to.signed_duration_since(self.from);
        if d > Duration::zero() { d } else { d + Duration::days(1) }
    }

    /// Whether the time of day is inside.
    pub fn contains(&self, t: NaiveTime) -> bool {
        if self.from < self.to { t >= self.from && t < self.to } else { t >= self.from || t < self.to }
    }

    /// The latest opening at or before `local`, whether or not the window is still open.
    pub fn last_open(&self, local: NaiveDateTime) -> NaiveDateTime {
        let today = local.date().and_time(self.from);
        if today <= local { today } else { today - Duration::days(1) }
    }

    /// The opening of the session `local` is in; `None` when the window is shut.
    pub fn open_of(&self, local: NaiveDateTime) -> Option<NaiveDateTime> {
        let open = self.last_open(local);
        (local < open + self.length()).then_some(open)
    }

    /// The first opening at or after `local`.
    pub fn next_open(&self, local: NaiveDateTime) -> NaiveDateTime {
        let today = local.date().and_time(self.from);
        if today >= local { today } else { today + Duration::days(1) }
    }

    /// The latest close at or before `local`.
    pub fn last_close(&self, local: NaiveDateTime) -> NaiveDateTime {
        let open = self.last_open(local);
        let close = open + self.length();
        if close <= local { close } else { close - Duration::days(1) }
    }
}

impl Serialize for Window {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Window", 2)?;
        st.serialize_field("from", &hhmm(self.from))?;
        st.serialize_field("to", &hhmm(self.to))?;
        st.end()
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Window, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            from: String,
            to: String,
        }
        let r = Raw::deserialize(d)?;
        Window::parse(&r.from, &r.to).map_err(serde::de::Error::custom)
    }
}

/// The two collections that run in windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Job {
    Volume,
    Hosts,
}

impl Job {
    /// The job's id in the registry.
    pub fn id(self) -> &'static str {
        match self {
            Job::Volume => super::VOLUME_DAILY,
            Job::Hosts => super::HOSTS_COLLECT,
        }
    }

    pub fn of(id: &str) -> Option<Job> {
        match id {
            super::VOLUME_DAILY => Some(Job::Volume),
            super::HOSTS_COLLECT => Some(Job::Hosts),
            _ => None,
        }
    }
}

/// Where a moment falls for one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Inside the job's own window: its session (the date the window opened on), when it opened
    /// and when it closes.
    Main { session: NaiveDate, open: NaiveDateTime, closes: NaiveDateTime },
    /// Inside the retry window, which retries `session` (the latest session of the job's own
    /// window that opened before the retry window did).
    Retry { session: NaiveDate, open: NaiveDateTime, closes: NaiveDateTime },
    /// Neither: nothing starts by itself.
    Closed,
}

impl Phase {
    /// When the phase ends (`None` when closed): where a run still going stops (`WINDOW_CLOSED`).
    pub fn closes(&self) -> Option<NaiveDateTime> {
        match self {
            Phase::Main { closes, .. } | Phase::Retry { closes, .. } => Some(*closes),
            Phase::Closed => None,
        }
    }

    pub fn is_retry(&self) -> bool {
        matches!(self, Phase::Retry { .. })
    }

    /// The key a session's tries are kept under: its date (`YYYY-MM-DD`), with ` retry` after it in
    /// the retry window, so the retry window has tries of its own.
    pub fn key(&self) -> Option<String> {
        match self {
            Phase::Main { session, .. } => Some(crate::volume::schedule::day_key(*session)),
            Phase::Retry { session, .. } => Some(format!("{} retry", crate::volume::schedule::day_key(*session))),
            Phase::Closed => None,
        }
    }
}

/// The three windows. `Default` is the owner's decision: volume 03:00–05:00, hosts 05:00–07:00,
/// retry 08:00–09:00.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Windows {
    pub volume: Window,
    pub hosts: Window,
    pub retry: Window,
}

impl Default for Windows {
    fn default() -> Windows {
        let w = |f, t| Window { from: NaiveTime::from_hms_opt(f, 0, 0).unwrap_or_default(), to: NaiveTime::from_hms_opt(t, 0, 0).unwrap_or_default() };
        Windows { volume: w(3, 5), hosts: w(5, 7), retry: w(8, 9) }
    }
}

impl Windows {
    /// The job's own window.
    pub fn main(&self, job: Job) -> Window {
        match job {
            Job::Volume => self.volume,
            Job::Hosts => self.hosts,
        }
    }

    /// The session of `job`'s own window that the retry window opening at `retry_open` retries.
    pub fn session_for_retry(&self, job: Job, retry_open: NaiveDateTime) -> NaiveDate {
        self.main(job).last_open(retry_open).date()
    }

    /// Where `local` falls for `job`. The job's own window wins where the two overlap.
    pub fn phase(&self, job: Job, local: NaiveDateTime) -> Phase {
        let main = self.main(job);
        if let Some(open) = main.open_of(local) {
            return Phase::Main { session: open.date(), open, closes: open + main.length() };
        }
        if let Some(open) = self.retry.open_of(local) {
            return Phase::Retry { session: self.session_for_retry(job, open), open, closes: open + self.retry.length() };
        }
        Phase::Closed
    }

    /// Whether `local` is inside either of `job`'s windows: what a run moved to a quiet hour must
    /// be (nothing runs by itself outside them).
    pub fn open_for(&self, job: Job, local: NaiveDateTime) -> bool {
        self.phase(job, local) != Phase::Closed
    }

    /// Whether `job`'s own window has opened and closed again today (by `local`'s date): what a
    /// mailed report no longer waits past.
    pub fn main_over_today(&self, job: Job, local: NaiveDateTime) -> bool {
        let main = self.main(job);
        main.open_of(local).is_none() && main.last_close(local).date() == local.date()
    }

    /// The job's schedule in words, for `JOBS_LIST` (the Jobs page's schedule column).
    pub fn schedule_text(&self, job: Job) -> String {
        let w = self.main(job).text();
        let what = match job {
            Job::Volume => "every cluster's previous days",
            Job::Hosts => "the month's missing days of each cluster",
        };
        format!("daily {w}, server time: {what}, each cluster at its fixed place in the first half of the window; retry window {}: only a cluster \
                 whose run failed or whose newest day is not final yet, and only that day; nothing by itself outside these windows \
                 (Jobs › Settings, overall.windows)", self.retry.text())
    }

    /// The windows as `JOBS_LIST`, `VOLUME_*` and the report settings show them.
    pub fn view(&self) -> serde_json::Value {
        serde_json::json!({
            "volume": self.volume, "hosts": self.hosts, "retry": self.retry,
            "text": { "volume": self.volume.text(), "hosts": self.hosts.text(), "retry": self.retry.text() },
        })
    }
}

/// When a cluster at `offset_ms` into the spread starts in a window that opened at `open`: the
/// place itself, never past the window's first half (`SPREAD_SHARE`).
pub fn place(open: NaiveDateTime, w: &Window, members: &[super::spread::Member], id: &str) -> NaiveDateTime {
    let share = (w.length().num_milliseconds() / SPREAD_SHARE).max(0) as u64;
    open + Duration::milliseconds(super::spread::offset_ms(members, id, share) as i64)
}

/// When one cluster's next automatic run of `job` starts, local time (what `JOBS_LIST`'s
/// `nextRunAt` and the pages' "next run" show): its place in the window it is due in.
///
/// * `done(session)`: the session's main run has succeeded for the cluster.
/// * `wants_retry(session, at)`: the retry window opening at `at` would fetch something for it —
///   its main run did not succeed, or a day it left not final may be final by then — and it has
///   not had that retry yet.
/// * `retry_at`: a failed try's own retry time (`volume::schedule::DayTries`), honoured while its
///   window is open.
#[allow(clippy::too_many_arguments)]
pub fn next_run(w: &Windows, job: Job, local: NaiveDateTime, members: &[super::spread::Member], id: &str,
                done: &dyn Fn(NaiveDate) -> bool, wants_retry: &dyn Fn(NaiveDate, NaiveDateTime) -> bool,
                retry_at: Option<NaiveDateTime>) -> NaiveDateTime {
    let main = w.main(job);
    let at_least = |t: NaiveDateTime| t.max(local);
    let wait = |t: NaiveDateTime| retry_at.map_or(t, |r| t.max(r));
    match w.phase(job, local) {
        Phase::Main { session, open, closes } if !done(session) => {
            let t = wait(at_least(place(open, &main, members, id)));
            if t < closes {
                return t;
            }
        }
        Phase::Retry { session, open, closes } if wants_retry(session, open) => {
            let t = wait(at_least(place(open, &w.retry, members, id)));
            if t < closes {
                return t;
            }
        }
        _ => {}
    }
    // The next opening of either window after this moment's own: the retry window when it comes
    // first and would fetch something, else the job's own. An opening at this very moment is the
    // session just judged above, so it is tomorrow's; one a second away is still today's.
    let next = |win: &Window| {
        let t = win.next_open(local);
        if t == local { t + Duration::days(1) } else { t }
    };
    let m = next(&main);
    let r = next(&w.retry);
    if r < m && main.open_of(r).is_none() && wants_retry(w.session_for_retry(job, r), r) {
        return place(r, &w.retry, members, id);
    }
    place(m, &main, members, id)
}

/// The moment local time `t` names in zone `tz`, epoch ms. A time the clocks skip (spring
/// forward) is read with the offset before the change, so it lands just past the jump; a time
/// they pass twice (fall back) is its first passing.
pub fn instant_in<Tz: chrono::TimeZone>(tz: &Tz, t: NaiveDateTime) -> Option<i64> {
    tz.from_local_datetime(&t).earliest().map(|d| d.timestamp_millis()).or_else(|| {
        let before = t - Duration::hours(3);
        tz.from_local_datetime(&before).earliest().map(|d| d.timestamp_millis() + Duration::hours(3).num_milliseconds())
    })
}

/// The server-local time at instant `ms` in zone `tz`. A tick reads its local time from its own
/// instant, never the other way round: in the hour a fall-back change repeats, 01:30 is two
/// instants, and only the instant says which.
pub fn local_in<Tz: chrono::TimeZone>(tz: &Tz, ms: i64) -> Option<NaiveDateTime> {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.with_timezone(tz).naive_local())
}

/// What is left of a window (ms) at the tick's instant `tick_ms`, the window closing at local
/// time `closes` in zone `tz`: real time, an hour less or more across a clock change.
pub fn left_in<Tz: chrono::TimeZone>(tz: &Tz, tick_ms: i64, closes: NaiveDateTime) -> i64 {
    instant_in(tz, closes).map_or(0, |c| c - tick_ms)
}

/// A window's close on the process clock (epoch ms): `now_ms` plus what is left of the window at
/// the tick's instant (`left_in`) — the close's own instant in production, where the tick is the
/// clock; a test's tick names its own instant, so the close is measured from it (docs/JOBS.md
/// "Windows").
pub fn close_in<Tz: chrono::TimeZone>(tz: &Tz, tick_ms: i64, closes: NaiveDateTime, now_ms: i64) -> i64 {
    now_ms + left_in(tz, tick_ms, closes)
}

/// `close_in` for the server's zone (`chrono::Local`) and the process clock now: the `until` every
/// scheduled collection stops at.
pub fn close_on_clock(tick_ms: i64, closes: NaiveDateTime) -> i64 {
    close_in(&chrono::Local, tick_ms, closes, crate::fleet::now_ms() as i64)
}

/// A scheduled run does not start with less than this left of its window: it would be stopped
/// before it had done anything (docs/JOBS.md "Windows").
pub const MIN_LEFT_MS: i64 = 60_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::spread::Member;

    /// The close is real time, not wall-clock time: in Europe/London a 00:30–02:30 window lasts one
    /// hour on the spring-forward day and three on the fall-back day (review finding, 2026-12-04).
    #[test]
    fn a_windows_close_is_real_time_across_a_clock_change() {
        let london = chrono_tz::Europe::London;
        let h = 3_600_000;
        let utc = |s: &str| at(s).and_utc().timestamp_millis();
        // 00:30 GMT on the spring day is 00:30 UTC; 02:30 BST is 01:30 UTC.
        assert_eq!(close_in(&london, utc("2026-03-29 00:30"), at("2026-03-29 02:30"), 0), h, "the clocks jump 01:00 -> 02:00: one hour");
        // 00:30 BST on the autumn day is 23:30 UTC the day before; 02:30 GMT is 02:30 UTC.
        assert_eq!(close_in(&london, utc("2026-10-24 23:30"), at("2026-10-25 02:30"), 0), 3 * h, "01:00-02:00 passes twice: three hours");
        assert_eq!(close_in(&london, utc("2026-12-03 03:00"), at("2026-12-03 05:00"), 1_000), 1_000 + 2 * h);
        // A close the clocks skip lands just past the jump: 01:30 on the spring day is 02:30 BST.
        assert_eq!(close_in(&london, utc("2026-03-29 00:30"), at("2026-03-29 01:30"), 0), h);
    }

    /// The hour a fall-back change repeats (review finding): 01:30 on 2026-10-25 in London is two
    /// instants. Each tick reads its local time, its phase and what is left of the window from its
    /// own instant — never from the local time read back with `earliest()`.
    #[test]
    fn a_tick_in_the_repeated_hour_measures_from_its_own_instant() {
        let london = chrono_tz::Europe::London;
        let h = 3_600_000;
        let utc = |s: &str| at(s).and_utc().timestamp_millis();
        let (first, second) = (utc("2026-10-25 00:30"), utc("2026-10-25 01:30"));
        assert_eq!(local_in(&london, first), Some(at("2026-10-25 01:30")), "01:30 BST");
        assert_eq!(local_in(&london, second), Some(at("2026-10-25 01:30")), "01:30 GMT, an hour later");
        // A window 01:00–02:30: open at both, the same session.
        let w = Windows { volume: Window::hm(1, 0, 2, 30).unwrap(), ..Windows::default() };
        assert!(matches!(w.phase(Job::Volume, local_in(&london, second).unwrap()), Phase::Main { .. }));
        // From the first 01:30 the close (02:30 GMT, 02:30 UTC) is two hours away; from the second, one.
        assert_eq!(left_in(&london, first, at("2026-10-25 02:30")), 2 * h);
        assert_eq!(left_in(&london, second, at("2026-10-25 02:30")), h);
    }

    /// The last minute before a window opens: its opening today, not tomorrow's (review finding).
    #[test]
    fn the_last_minute_before_a_window_names_todays_opening() {
        let w = Windows::default();
        let one = [Member::new("prod", None)];
        let never = |_: NaiveDate| false;
        let no_retry = |_: NaiveDate, _: NaiveDateTime| false;
        let t = NaiveDateTime::parse_from_str("2026-12-03 02:59:30", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(next_run(&w, Job::Volume, t, &one, "prod", &never, &no_retry, None), at("2026-12-03 03:00"));
        let done = |_: NaiveDate| true;
        let always = |_: NaiveDate, _: NaiveDateTime| true;
        let t = NaiveDateTime::parse_from_str("2026-12-03 07:59:30", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(next_run(&w, Job::Volume, t, &one, "prod", &done, &always, None), at("2026-12-03 08:00"));
        // Exactly at the opening, the session done: tomorrow's.
        assert_eq!(next_run(&w, Job::Volume, at("2026-12-03 03:00"), &one, "prod", &done, &no_retry, None), at("2026-12-04 03:00"));
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }
    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn the_defaults_are_the_owners_decision() {
        let w = Windows::default();
        assert_eq!((w.volume.text(), w.hosts.text(), w.retry.text()), ("03:00–05:00".into(), "05:00–07:00".into(), "08:00–09:00".into()));
        assert_eq!(serde_json::to_value(w).unwrap(), serde_json::json!({
            "volume": {"from": "03:00", "to": "05:00"}, "hosts": {"from": "05:00", "to": "07:00"}, "retry": {"from": "08:00", "to": "09:00"} }));
        // A file without the key, or with only some windows, reads the rest as the defaults.
        let part: Windows = serde_json::from_value(serde_json::json!({ "retry": {"from": "08:30", "to": "09:30"} })).unwrap();
        assert_eq!((part.volume, part.retry.text()), (w.volume, "08:30–09:30".into()));
        assert!(serde_json::from_value::<Windows>(serde_json::json!({ "volume": {"from": "3:00", "to": "05:00"} })).is_err(), "strict HH:MM");
        assert!(serde_json::from_value::<Windows>(serde_json::json!({ "volume": {"from": "05:00", "to": "05:00"} })).is_err(), "never empty");
    }

    /// IST boundaries, minute by minute where it matters: in at the first minute, out at the last.
    #[test]
    fn the_phases_at_their_boundaries() {
        let w = Windows::default();
        let p = |job, s: &str| w.phase(job, at(s));
        assert_eq!(p(Job::Volume, "2026-12-03 02:59"), Phase::Closed);
        assert_eq!(p(Job::Volume, "2026-12-03 03:00"), Phase::Main { session: d("2026-12-03"), open: at("2026-12-03 03:00"), closes: at("2026-12-03 05:00") });
        assert!(matches!(p(Job::Volume, "2026-12-03 04:59"), Phase::Main { .. }));
        assert_eq!(p(Job::Volume, "2026-12-03 05:00"), Phase::Closed, "the volume window shuts at 05:00");
        assert!(matches!(p(Job::Hosts, "2026-12-03 05:00"), Phase::Main { .. }), "where the hosts window opens");
        assert_eq!(p(Job::Hosts, "2026-12-03 07:00"), Phase::Closed);
        assert_eq!(p(Job::Volume, "2026-12-03 07:59"), Phase::Closed);
        for job in [Job::Volume, Job::Hosts] {
            assert_eq!(p(job, "2026-12-03 08:00"), Phase::Retry { session: d("2026-12-03"), open: at("2026-12-03 08:00"), closes: at("2026-12-03 09:00") },
                       "the retry window retries the same morning's session");
            assert!(p(job, "2026-12-03 08:59").is_retry());
            // After 09:00 and until 03:00 (05:00 for hosts) next day: nothing by itself.
            for t in ["2026-12-03 09:00", "2026-12-03 12:00", "2026-12-03 23:59", "2026-12-04 00:00", "2026-12-04 02:59"] {
                assert_eq!(p(job, t), Phase::Closed, "{job:?} {t}");
                assert!(!w.open_for(job, at(t)));
            }
        }
        assert_eq!(p(Job::Volume, "2026-12-03 08:00").key().as_deref(), Some("2026-12-03 retry"));
        assert_eq!(p(Job::Volume, "2026-12-03 03:10").key().as_deref(), Some("2026-12-03"));
    }

    #[test]
    fn a_window_across_midnight_is_one_session_named_by_its_opening() {
        let w = Windows { volume: Window::hm(22, 0, 2, 0).unwrap(), ..Windows::default() };
        let s = |t: &str| match w.phase(Job::Volume, at(t)) {
            Phase::Main { session, closes, .. } => Some((session, closes)),
            _ => None,
        };
        assert_eq!(s("2026-12-03 22:00"), Some((d("2026-12-03"), at("2026-12-04 02:00"))));
        assert_eq!(s("2026-12-04 01:59"), Some((d("2026-12-03"), at("2026-12-04 02:00"))), "the same session after midnight");
        assert_eq!(s("2026-12-04 02:00"), None);
        // The 08:00 retry window retries the session that opened the evening before.
        assert!(matches!(w.phase(Job::Volume, at("2026-12-04 08:00")), Phase::Retry { session, .. } if session == d("2026-12-03")));
        assert_eq!(w.volume.length(), Duration::hours(4));
    }

    #[test]
    fn the_main_window_is_over_today_only_after_it_closed_today() {
        let w = Windows::default();
        assert!(!w.main_over_today(Job::Volume, at("2026-12-03 02:00")), "yesterday's closed, today's not opened");
        assert!(!w.main_over_today(Job::Volume, at("2026-12-03 04:00")));
        assert!(w.main_over_today(Job::Volume, at("2026-12-03 05:00")));
        assert!(w.main_over_today(Job::Hosts, at("2026-12-03 23:00")));
        assert!(!w.main_over_today(Job::Hosts, at("2026-12-03 06:30")));
    }

    #[test]
    fn places_fill_the_first_half_of_the_window() {
        let members: Vec<Member> = (0..4).map(|i| Member::new(&format!("c{i}"), None)).collect();
        let w = Windows::default();
        let mut places: Vec<NaiveDateTime> = members.iter().map(|m| place(at("2026-12-03 03:00"), &w.volume, &members, &m.id)).collect();
        places.sort();
        assert_eq!(places, vec![at("2026-12-03 03:00"), at("2026-12-03 03:15"), at("2026-12-03 03:30"), at("2026-12-03 03:45")]);
    }

    /// `nextRunAt` is the real next window start: never a moment outside a window.
    #[test]
    fn the_next_run_is_a_window_start() {
        let w = Windows::default();
        let one = [Member::new("prod", None)];
        let never = |_: NaiveDate| false;
        let always = |_: NaiveDate, _: NaiveDateTime| true;
        let no_retry = |_: NaiveDate, _: NaiveDateTime| false;
        let next = |t: &str, done: &dyn Fn(NaiveDate) -> bool, wr: &dyn Fn(NaiveDate, NaiveDateTime) -> bool|
            next_run(&w, Job::Volume, at(t), &one, "prod", done, wr, None);
        assert_eq!(next("2026-12-03 01:00", &never, &no_retry), at("2026-12-03 03:00"));
        assert_eq!(next("2026-12-03 03:20", &never, &no_retry), at("2026-12-03 03:20"), "due now, inside its window");
        let done_today = |s: NaiveDate| s == d("2026-12-03");
        assert_eq!(next("2026-12-03 03:20", &done_today, &always), at("2026-12-03 08:00"), "done; the newest day waits for the retry window");
        assert_eq!(next("2026-12-03 03:20", &done_today, &no_retry), at("2026-12-04 03:00"), "done and final: tomorrow's window");
        assert_eq!(next("2026-12-03 08:30", &done_today, &always), at("2026-12-03 08:30"), "in the retry window, wanted: now");
        assert_eq!(next("2026-12-03 09:00", &done_today, &always), at("2026-12-04 03:00"), "after 09:00: tomorrow's window, nothing before");
        assert_eq!(next("2026-12-03 14:00", &never, &always), at("2026-12-04 03:00"));
        // A failed try's retry time inside the window is honoured; past the window, the next window.
        let r = next_run(&w, Job::Volume, at("2026-12-03 03:20"), &one, "prod", &never, &no_retry, Some(at("2026-12-03 03:35")));
        assert_eq!(r, at("2026-12-03 03:35"));
        let r = next_run(&w, Job::Volume, at("2026-12-03 04:50"), &one, "prod", &never, &always, Some(at("2026-12-03 05:50")));
        assert_eq!(r, at("2026-12-03 08:00"), "the retry past the window waits for the retry window");
    }
}
