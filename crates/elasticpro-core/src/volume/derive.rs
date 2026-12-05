//! Every figure the pages show, worked out once (docs/VOLUME.md "Derived figures").
//!
//! The UI, the CSV, the .xlsx and the mails all show these answers; none of them does the
//! arithmetic again. Each rule is one function with its own test, because "the average"
//! has meant two different windows in two places in this codebase before.
//!
//! `None` is "not measured" and stays `null` on the wire. A sum over days where some were
//! not measured is the sum of the measured ones; a sum where none were is `None`.

use super::schedule::{day_key, month_key, parse_day};
use super::settings::SizeBasis;
use super::{Day, FIELD_KEYS};
use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// One day's totals, for the whole cluster or one source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Totals {
    pub indices: u64,
    /// The whole day's size (`Day::sizes`): `None` while an index split by time counts on it.
    pub pri_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub docs: Option<u64>,
    pub event_bytes: Option<u64>,
    pub sub_bytes: Option<u64>,
    /// Time-split indices whose size is not in the day's size (`Day::unmeasured_size_indices`).
    pub unmeasured_size_indices: u64,
    pub is_final: bool,
}

impl Totals {
    pub fn of(d: &Day, source: Option<&str>) -> Option<Totals> {
        match source {
            None => {
                let (pri, total) = d.sizes();
                Some(Totals {
                    indices: d.indices, pri_bytes: pri, total_bytes: total,
                    docs: d.docs, event_bytes: d.event_bytes, sub_bytes: d.sub_bytes,
                    unmeasured_size_indices: d.unmeasured_size_indices,
                    is_final: d.is_final,
                })
            }
            Some(name) => d.sources.get(name).map(|s| {
                let (pri, total) = s.sizes();
                Totals {
                    indices: s.indices, pri_bytes: pri, total_bytes: total,
                    docs: s.docs, event_bytes: s.event_bytes, sub_bytes: s.sub_bytes,
                    unmeasured_size_indices: s.unmeasured_size_indices,
                    is_final: d.is_final,
                }
            }),
        }
    }
}

/// The average window when nobody chose one: `VOLUME_DAILY`'s default, the mailed report's
/// "average per day (7)" and the reports' change column.
pub const AVG_DAYS_DEFAULT: u32 = 7;
/// Values per field a breakdown lists when nobody chose: `VOLUME_BREAKDOWN`'s default and
/// the reports' Breakdown sheet.
pub const BREAKDOWN_TOP_DEFAULT: usize = 25;

/// The totals per date of the days given (the whole cluster, or one source where it had
/// indices), for `avg_before`, `daily_row` and `cards`.
pub fn history(days: &[Day], source: Option<&str>) -> BTreeMap<NaiveDate, Totals> {
    days.iter().filter_map(|d| Some((parse_day(&d.day)?, Totals::of(d, source)?))).collect()
}

/// **basis(d)**: what the graph and the cards plot.
pub fn basis(t: &Totals, b: SizeBasis) -> Option<u64> {
    match b {
        SizeBasis::Primary => t.pri_bytes,
        SizeBasis::Total => t.total_bytes,
        SizeBasis::EventSize => t.event_bytes,
    }
}

fn sum_opt(xs: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    xs.fold(None, |acc, x| match (acc, x) {
        (a, None) => a,
        (None, Some(x)) => Some(x),
        (Some(a), Some(x)) => Some(a + x),
    })
}

/// **Average over N days for day d**: the mean of basis over the N calendar days before d
/// that have a record (d itself excluded). `(avg, days it was taken over)`.
pub fn avg_before(days: &BTreeMap<NaiveDate, Totals>, d: NaiveDate, n: u32, b: SizeBasis) -> (Option<f64>, usize) {
    let from = d - Duration::days(n as i64);
    let vals: Vec<u64> = days.range(from..d).filter_map(|(_, t)| basis(t, b)).collect();
    if vals.is_empty() {
        return (None, 0);
    }
    (Some(vals.iter().sum::<u64>() as f64 / vals.len() as f64), vals.len())
}

/// `changeVsAvgPct = (basis(d) − avg) / avg × 100`, `None` when there is no earlier day
/// (or the average is 0: no change can be a percentage of nothing). Two decimals.
pub fn change_vs_avg_pct(v: Option<u64>, avg: Option<f64>) -> Option<f64> {
    let (v, a) = (v? as f64, avg.filter(|a| *a > 0.0)?);
    Some(((v - a) / a * 100.0 * 100.0).round() / 100.0)
}

/// What makes a day's figures less than the whole day, in words: the one list every file and
/// page shows beside the figures. Empty: whole and final.
pub fn day_notes(d: &Day) -> Vec<String> {
    let at = crate::report::about::utc;
    let mut out = vec![];
    if d.aggregated_at.is_none() && d.docs.is_none() {
        out.push("documents and event bytes not measured: not searched yet".to_string());
    }
    if let Some(e) = &d.error {
        out.push(e.clone());
    }
    let read = d.aggregated_at.unwrap_or(d.totals_at);
    let late = parse_day(&d.day).is_some_and(|x| read >= super::schedule::final_from(x));
    if !d.is_final && read > 0 {
        out.push(format!("not final: read {}", at(read)));
    } else if d.is_final && !late && read > 0 {
        out.push(format!("read {}, less than 24 hours after the day ended: later documents are not in it", at(read)));
    }
    if d.unmeasured_size_indices > 0 {
        out.push(format!("{} of {} indices split by time: size not measured", d.unmeasured_size_indices, d.indices));
    }
    if d.unreadable_indices > 0 {
        out.push(format!("{} of {} indices closed or unreadable: size not measured", d.unreadable_indices, d.indices));
    }
    if d.gone_indices > 0 {
        out.push(format!("{} of {} indices deleted or closed since: the recorded figures of {}", d.gone_indices, d.indices, at(d.totals_at)));
    }
    if d.read_by_older() {
        out.push(super::READ_BY_OLDER.to_string());
    }
    if d.deleted_indices > 0 {
        out.push(super::deleted_early_note(d.deleted_indices, d.deleted_at));
    }
    if d.appeared_after_final > 0 {
        out.push(format!("{} {} dated on the day appeared after its final read: in no figure; read again when every index of the \
                          day can be read", d.appeared_after_final, if d.appeared_after_final == 1 { "index" } else { "indices" }));
    }
    if !d.live {
        out.push("kept from the record: its indices are no longer on the cluster".to_string());
    }
    // What the data holds, not a read that fell short: the sum over the documents that carry
    // the field is exact, and the rest are counted (docs/VOLUME.md "Final means complete").
    for (n, what) in [(d.event_missing_docs, "event_logsize"), (d.sub_missing_docs, "sub size")] {
        if let Some(n) = n.filter(|n| *n > 0) {
            out.push(missing_field_note(n, d.docs, what));
        }
    }
    out
}

/// "N of M documents have no event_logsize: the sum is over the ones that carry it" — the one
/// wording for documents without a size field, on the day and in every file.
pub fn missing_field_note(n: u64, docs: Option<u64>, field: &str) -> String {
    let of = docs.map_or(String::new(), |d| format!(" of {d}"));
    format!("{n}{of} documents have no {field}: the sum is over the ones that carry it")
}

/// When a day's figures were read: its search, else its sizes. `None`: never.
pub fn read_at(d: &Day) -> Option<i64> {
    d.aggregated_at.or((d.totals_at > 0).then_some(d.totals_at))
}

/// **Top value** of a field on a day: the first `top` entry, share = docs ÷ day docs.
pub fn top_value(d: &Day, key: &str) -> Value {
    let Some(f) = d.fields.get(key).filter(|f| f.error.is_none()) else { return Value::Null };
    let Some(t) = f.top.first() else { return Value::Null };
    let share = d.docs.filter(|n| *n > 0).map(|n| round4(t.docs as f64 / n as f64));
    json!({ "value": t.value, "docs": t.docs, "share": share })
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn avg_bytes(a: Option<f64>) -> Option<u64> {
    a.map(|a| a.round() as u64)
}

/// `DailyRow` = Day totals + basis, avg, changeVsAvgPct, top. Under a source filter the
/// totals are that source's and `top` is not available (all `null`): top values are kept
/// for all sources together.
pub fn daily_row(d: &Day, t: &Totals, history: &BTreeMap<NaiveDate, Totals>, avg_days: u32, b: SizeBasis, source: Option<&str>) -> Value {
    let date = parse_day(&d.day).unwrap_or_default();
    let v = basis(t, b);
    let (avg, avg_n) = avg_before(history, date, avg_days, b);
    let earlier = history.range(date - Duration::days(avg_days as i64)..date).count();
    let mut top = Map::new();
    for key in FIELD_KEYS {
        top.insert(key.into(), if source.is_some() { Value::Null } else { top_value(d, key) });
    }
    json!({
        "day": d.day, "final": d.is_final, "live": d.live, "aggregatedAt": d.aggregated_at, "totalsAt": d.totals_at,
        "indices": t.indices, "priBytes": t.pri_bytes, "totalBytes": t.total_bytes,
        "docs": t.docs, "eventBytes": t.event_bytes, "subBytes": t.sub_bytes, "error": d.error,
        "unmeasuredSizeIndices": t.unmeasured_size_indices,
        "basis": v, "avg": avg_bytes(avg), "changeVsAvgPct": change_vs_avg_pct(v, avg),
        // Days the average was really taken over, of the days in its window that have a record.
        "avgDays": avg_n, "earlierDays": earlier,
        "unreadableIndices": d.unreadable_indices, "closedIndices": d.closed_indices, "goneIndices": d.gone_indices,
        "goneBeforeFinal": d.gone_before_final, "deletedIndices": d.deleted_indices, "deletedAt": d.deleted_at,
        // The one wording of it, in the server's zone: the status line says it as the notes do.
        "deletedNote": (d.deleted_indices > 0).then(|| super::deleted_early_note(d.deleted_indices, d.deleted_at)),
        "appearedAfterFinal": d.appeared_after_final, "readByOlder": d.read_by_older(),
        "finalNote": d.read_by_older().then(super::read_by_older_status), "notFinalCause": d.not_final_cause(),
        "eventMissingDocs": d.event_missing_docs, "subMissingDocs": d.sub_missing_docs,
        "readAt": read_at(d), "notes": day_notes(d),
        "top": top,
    })
}

/// The first day `cards` reads: the average's N days before yesterday, the first of the
/// month, the 30 days of event bytes — whichever reaches furthest. Whoever builds the
/// history the cards get loads at least from here, whatever its own window is.
pub fn cards_from(today: NaiveDate, avg_days: u32) -> NaiveDate {
    let month_start = NaiveDate::parse_from_str(&format!("{}-01", month_key(today)), "%Y-%m-%d").unwrap_or(today);
    (today - Duration::days(avg_days as i64 + 1)).min(month_start).min(today - Duration::days(30))
}

/// The four cards. `today` is today's UTC date; "finished" days are the ones before it.
///
/// * yesterday's basis;
/// * "Average per day · N days": the mean of the last N finished days, yesterday included
///   — which is `avg_before(today, N)`, the same rule as a row's average, on purpose;
/// * "This month so far": Σ basis of the current month's finished days; beside it how many of
///   them were measured (`daysMeasured` of `days`: nine days out of twenty-three is not the month),
///   how many of those are not final, and today as of the last run (`todayValue`), never in it;
/// * "Event bytes · 30 days": Σ eventBytes over the last 30 finished days.
pub fn cards(history: &BTreeMap<NaiveDate, Totals>, today: NaiveDate, avg_days: u32, b: SizeBasis, today_as_of: Option<i64>) -> Value {
    let yesterday = today - Duration::days(1);
    let (avg, n) = avg_before(history, today, avg_days, b);
    // Yesterday against the N days before it: the same rule as its row's "vs N-day avg".
    let yv = history.get(&yesterday).and_then(|t| basis(t, b));
    let (yavg, _) = avg_before(history, yesterday, avg_days, b);
    let month_start = NaiveDate::parse_from_str(&format!("{}-01", month_key(today)), "%Y-%m-%d").unwrap_or(today);
    let month = sum_opt(history.range(month_start..today).map(|(_, t)| basis(t, b)));
    let finished: Vec<&Totals> = history.range(month_start..today).map(|(_, t)| t).filter(|t| basis(t, b).is_some()).collect();
    let today_value = history.get(&today).and_then(|t| basis(t, b));
    let ev30: Vec<Option<u64>> = history.range(today - Duration::days(30)..today).map(|(_, t)| t.event_bytes).collect();
    json!({
        "basis": b,
        "yesterday": { "day": day_key(yesterday), "value": yv, "changeVsAvgPct": change_vs_avg_pct(yv, yavg),
                       "final": history.get(&yesterday).map(|t| t.is_final) },
        "average": { "days": avg_days, "daysWithData": n, "value": avg_bytes(avg) },
        "monthSoFar": { "month": month_key(today), "value": month,
                        "days": (today - month_start).num_days(), "daysMeasured": finished.len(),
                        "notFinal": finished.iter().filter(|t| !t.is_final).count(), "todayValue": today_value,
                        "asOf": history.contains_key(&today).then_some(today_as_of).flatten() },
        "eventBytes30": { "days": 30, "daysMeasured": ev30.iter().filter(|x| x.is_some()).count(),
                          "value": sum_opt(ev30.into_iter()) },
    })
}

/// The Daily table's totals row: Σ over the days shown. A figure no shown day measured
/// stays `null`; it is not summed to 0. `sizeUnmeasuredDays`: shown days whose size is
/// not measured (split by time), left out of the size sums.
pub fn window_totals(ts: &[&Totals]) -> Value {
    json!({
        "days": ts.len(),
        "indices": ts.iter().map(|t| t.indices).sum::<u64>(),
        "priBytes": sum_opt(ts.iter().map(|t| t.pri_bytes)),
        "totalBytes": sum_opt(ts.iter().map(|t| t.total_bytes)),
        "sizeUnmeasuredDays": ts.iter().filter(|t| t.pri_bytes.is_none()).count(),
        "docs": sum_opt(ts.iter().map(|t| t.docs)),
        "eventBytes": sum_opt(ts.iter().map(|t| t.event_bytes)),
        "subBytes": sum_opt(ts.iter().map(|t| t.sub_bytes)),
    })
}

/* --------------------------------------- months --------------------------------------- */

/// The Monthly graph's dashed line: the mean of `basisBytes` over the month rows shown,
/// the current month ("so far") left out because it is not over.
pub fn avg_per_month(rows: &[Value]) -> Option<u64> {
    let vals: Vec<u64> = rows.iter()
        .filter(|r| r["partial"] != json!(true))
        .filter_map(|r| r["basisBytes"].as_u64())
        .collect();
    (!vals.is_empty()).then(|| (vals.iter().sum::<u64>() as f64 / vals.len() as f64).round() as u64)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Peak {
    pub day: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopSum {
    pub value: String,
    pub docs: u64,
}

/// What `state.json` keeps per month, so the Monthly views never open a month file. The
/// peak is kept per basis: the basis is a setting, and changing it must not need a re-run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonthSummary {
    pub month: String,
    pub days_with_data: u64,
    pub live_days: u64,
    pub kept_days: u64,
    /// Days whose event bytes were measured: the divisor for an eventSize average.
    pub event_days: u64,
    /// Days whose size is not measured (`Day::sizes` is `None`: split by time). Left out of
    /// the size sums and of the size averages' divisor. Absent (0) before 0.3.53.
    #[serde(default)]
    pub size_unmeasured_days: u64,
    /// Days whose documents / sub size were measured, and days that are final. `None`: a summary
    /// kept before 0.3.89 (worked out again when its month is next written).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_days: Option<u64>,
    /// Σ of the days' sizes that were measured; `None` when none was.
    pub pri_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub docs: Option<u64>,
    pub event_bytes: Option<u64>,
    pub sub_bytes: Option<u64>,
    pub peak_primary: Option<Peak>,
    pub peak_total: Option<Peak>,
    pub peak_event_size: Option<Peak>,
    #[serde(default)]
    pub top: BTreeMap<String, Option<TopSum>>,
    /// The rule of "final" the summary was made under (`SUMMARY_RULE`). One made before 0.3.105
    /// (0) may count as final a day whose figures leave indices out: the views work such a
    /// month out again from its file (`Day::settle`) until the next run writes it again.
    #[serde(default)]
    pub rule: u32,
}

/// `MonthSummary::rule` of this version: "final" is complete (docs/VOLUME.md "Final means complete").
pub const SUMMARY_RULE: u32 = 1;

/// Summarise one month's days. Recomputed whenever the month file is written.
pub fn month_summary(month: &str, days: &BTreeMap<String, Day>) -> MonthSummary {
    let mut s = MonthSummary { month: month.into(), rule: SUMMARY_RULE, ..MonthSummary::default() };
    let peak = |cur: &mut Option<Peak>, day: &str, v: Option<u64>| {
        if let Some(v) = v {
            if cur.as_ref().is_none_or(|p| v > p.bytes) {
                *cur = Some(Peak { day: day.into(), bytes: v });
            }
        }
    };
    let mut by_value: BTreeMap<&str, BTreeMap<String, u64>> = BTreeMap::new();
    let count = |f: &dyn Fn(&Day) -> bool| Some(days.values().filter(|d| f(d)).count() as u64);
    s.docs_days = count(&|d| d.docs.is_some());
    s.sub_days = count(&|d| d.sub_bytes.is_some());
    s.final_days = count(&|d| d.is_final);
    for d in days.values() {
        s.days_with_data += 1;
        if d.live { s.live_days += 1 } else { s.kept_days += 1 }
        s.event_days += d.event_bytes.is_some() as u64;
        let (pri, total) = d.sizes();
        s.size_unmeasured_days += pri.is_none() as u64;
        s.pri_bytes = sum_opt([s.pri_bytes, pri].into_iter());
        s.total_bytes = sum_opt([s.total_bytes, total].into_iter());
        s.docs = sum_opt([s.docs, d.docs].into_iter());
        s.event_bytes = sum_opt([s.event_bytes, d.event_bytes].into_iter());
        s.sub_bytes = sum_opt([s.sub_bytes, d.sub_bytes].into_iter());
        peak(&mut s.peak_primary, &d.day, pri);
        peak(&mut s.peak_total, &d.day, total);
        peak(&mut s.peak_event_size, &d.day, d.event_bytes);
        for key in FIELD_KEYS {
            let Some(f) = d.fields.get(key).filter(|f| f.error.is_none()) else { continue };
            let m = by_value.entry(key).or_default();
            for t in &f.top {
                *m.entry(t.value.clone()).or_default() += t.docs;
            }
        }
    }
    for key in FIELD_KEYS {
        // By summed docs; on a tie, the value that sorts first, so the answer is stable.
        let best = by_value.get(key).and_then(|m| m.iter().max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0))))
            .map(|(v, n)| TopSum { value: v.clone(), docs: *n });
        s.top.insert(key.into(), best);
    }
    s
}

/// **Month row**, under the basis in force now.
pub fn month_row(s: &MonthSummary, b: SizeBasis, current_month: &str) -> Value {
    let size_days = s.days_with_data.saturating_sub(s.size_unmeasured_days);
    let (sum, divisor, peak) = match b {
        SizeBasis::Primary => (s.pri_bytes, size_days, &s.peak_primary),
        SizeBasis::Total => (s.total_bytes, size_days, &s.peak_total),
        SizeBasis::EventSize => (s.event_bytes, s.event_days, &s.peak_event_size),
    };
    let mean = |sum: Option<u64>, divisor: u64| sum.filter(|_| divisor > 0).map(|x| (x as f64 / divisor as f64).round() as u64);
    let avg = mean(sum, divisor);
    let mut top = Map::new();
    for key in FIELD_KEYS {
        let t = s.top.get(key).cloned().flatten();
        top.insert(key.into(), match t {
            None => Value::Null,
            Some(t) => {
                let share = s.docs.filter(|n| *n > 0).map(|n| round4(t.docs as f64 / n as f64));
                json!({ "value": t.value, "docs": t.docs, "share": share })
            }
        });
    }
    json!({
        "month": s.month, "daysWithData": s.days_with_data, "partial": s.month == current_month,
        "priBytes": s.pri_bytes, "totalBytes": s.total_bytes, "docs": s.docs,
        "eventBytes": s.event_bytes, "subBytes": s.sub_bytes,
        "basis": b, "basisBytes": sum, "avgPerDay": avg, "peakDay": peak,
        // On primary size whatever the basis: what a column named for primary size shows.
        "avgPriPerDay": mean(s.pri_bytes, size_days), "peakPrimary": s.peak_primary,
        "sizeUnmeasuredDays": s.size_unmeasured_days,
        // Days each figure was measured on, of `daysWithData` recorded and `daysInMonth`.
        "daysMeasured": { "docs": s.docs_days, "eventBytes": s.event_days, "size": size_days, "subBytes": s.sub_days },
        "finalDays": s.final_days, "daysInMonth": days_in_month(&s.month),
        "liveDays": s.live_days, "keptDays": s.kept_days, "top": top,
    })
}

/// Days of a `YYYY-MM` month.
pub fn days_in_month(month: &str) -> Option<i64> {
    let first = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d").ok()?;
    Some((first.checked_add_months(chrono::Months::new(1))? - first).num_days())
}

/* -------------------------------------- breakdown -------------------------------------- */

#[derive(Default)]
struct Acc {
    docs: u64,
    event: Option<u64>,
    /// `None`: on no day with a measured size, so there is no estimate — not 0.
    est: Option<f64>,
    days: u64,
}

fn sum_f(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

/// What a breakdown's counts rest on, when that is less than the whole period exactly counted: the one
/// list the files and the page show. `days`: the period's calendar days, today included.
pub fn breakdown_notes(b: &Value, days: usize) -> Vec<String> {
    let t = &b["totals"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let mut out = vec![];
    if (n(&t["days"]) as usize) < days {
        out.push(format!("measured on {} of {days} days", n(&t["days"])));
    }
    if n(&t["sizeUnmeasuredDays"]) > 0 {
        out.push(format!("size measured on {} of {days} days", n(&t["days"]) - n(&t["sizeUnmeasuredDays"])));
    }
    if n(&b["notFinalDays"]) > 0 {
        out.push(format!("{} of the days not final", n(&b["notFinalDays"])));
    }
    if n(&b["errorBound"]) > 0 {
        out.push(format!("documents approximate: each count ±{}", n(&b["errorBound"])));
    }
    if n(&b["errorBoundUnknownDays"]) > 0 {
        out.push(format!("error of the counts not recorded on {} days", n(&b["errorBoundUnknownDays"])));
    }
    out
}

/// **Breakdown** of one field over `[from, to]`: per value Σ docs, Σ eventBytes (measured),
/// Σ estimated primary — Σ over days of (value docs ÷ day docs) × day primary size —, its
/// share of the estimated total, and the days it was seen. "(not set)" (missing) and
/// "all others" (other) are rows too, and count. Values beyond `top` are folded into
/// "all others".
pub fn breakdown(days: &[&Day], key: &str, top: usize) -> Value {
    let mut values: BTreeMap<String, Acc> = BTreeMap::new();
    let (mut missing, mut other) = (Acc::default(), Acc::default());
    let (mut total_docs, mut total_pri, mut measured_days, mut size_unmeasured) = (0u64, None::<u64>, 0u64, 0u64);
    // How far a value's count may be off, summed over the days that recorded it; the days that
    // did not are counted: their bound is unknown, not 0.
    let (mut bound, mut bound_unknown) = (None::<u64>, 0u64);
    let mut not_final = 0u64;
    let mut fields: Vec<String> = vec![];
    let mut error: Option<String> = None;
    // A day whose size is not measured (split by time) adds its documents and event bytes,
    // and nothing to the estimate: there is no size to share out.
    let add = |a: &mut Acc, docs: u64, ev: Option<u64>, day_docs: u64, pri: Option<u64>| {
        a.docs += docs;
        a.event = sum_opt([a.event, ev].into_iter());
        a.est = sum_f(a.est, pri.map(|p| docs as f64 / day_docs as f64 * p as f64));
        a.days += (docs > 0) as u64;
    };
    for d in days {
        let Some(f) = d.fields.get(key) else { continue };
        if let Some(e) = &f.error {
            error.get_or_insert_with(|| e.clone());
            continue;
        }
        let Some(day_docs) = d.docs.filter(|n| *n > 0) else { continue };
        not_final += !d.is_final as u64;
        if let Some(name) = &f.field {
            if !fields.contains(name) {
                fields.push(name.clone());
            }
        }
        measured_days += 1;
        total_docs += day_docs;
        let pri = d.sizes().0;
        total_pri = sum_opt([total_pri, pri].into_iter());
        size_unmeasured += pri.is_none() as u64;
        bound = sum_opt([bound, f.error_bound].into_iter());
        bound_unknown += f.error_bound.is_none() as u64;
        for t in &f.top {
            add(values.entry(t.value.clone()).or_default(), t.docs, t.event_bytes, day_docs, pri);
        }
        add(&mut missing, f.missing_docs, f.missing_event_bytes, day_docs, pri);
        add(&mut other, f.other_docs, f.other_event_bytes, day_docs, pri);
    }
    let mut ranked: Vec<(String, Acc)> = values.into_iter().collect();
    ranked.sort_by(|a, b| b.1.docs.cmp(&a.1.docs).then(a.0.cmp(&b.0)));
    let keep = top.min(ranked.len());
    for (_, a) in ranked.drain(keep..) {
        other.docs += a.docs;
        other.event = sum_opt([other.event, a.event].into_iter());
        other.est = sum_f(other.est, a.est);
        other.days = other.days.max(a.days);
    }
    let est_total = ranked.iter().map(|(_, a)| a.est).chain([missing.est, other.est]).fold(None, sum_f);
    let row = |value: &str, kind: &str, a: &Acc| json!({
        "value": value, "kind": kind, "docs": a.docs, "eventBytes": a.event,
        "estPriBytes": a.est.map(|e| e.round() as u64),
        "sharePct": a.est.zip(est_total.filter(|t| *t > 0.0)).map(|(e, t)| (e / t * 100.0 * 100.0).round() / 100.0),
        "daysSeen": a.days,
    });
    let mut rows: Vec<Value> = ranked.iter().map(|(v, a)| row(v, "value", a)).collect();
    rows.push(row("(not set)", "missing", &missing));
    rows.push(row("all others", "other", &other));
    let mut out = json!({
        "field": key, "resolved": fields.last(), "resolvedAll": fields, "rows": rows,
        "totals": { "docs": total_docs, "priBytes": total_pri, "estPriBytes": est_total.map(|e| e.round() as u64), "days": measured_days,
                    "sizeUnmeasuredDays": size_unmeasured },
        "errorBound": bound, "errorBoundUnknownDays": bound_unknown, "notFinalDays": not_final, "daysInPeriod": days.len(),
    });
    if measured_days == 0 {
        out["error"] = json!(error.unwrap_or_else(|| "no aggregated day in this period".into()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume::{FieldAgg, TopValue};

    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }
    fn t(pri: u64, ev: Option<u64>) -> Totals {
        Totals { indices: 1, pri_bytes: Some(pri), total_bytes: Some(pri * 2), docs: Some(pri / 10), event_bytes: ev, ..Totals::default() }
    }
    fn hist(rows: &[(&str, u64, Option<u64>)]) -> BTreeMap<NaiveDate, Totals> {
        rows.iter().map(|(k, p, e)| (d(k), t(*p, *e))).collect()
    }

    #[test]
    fn basis_follows_the_setting_and_event_size_may_be_unmeasured() {
        let x = t(100, None);
        assert_eq!(basis(&x, SizeBasis::Primary), Some(100));
        assert_eq!(basis(&x, SizeBasis::Total), Some(200));
        assert_eq!(basis(&x, SizeBasis::EventSize), None);
    }

    #[test]
    fn the_average_is_over_calendar_days_before_d_that_have_a_record() {
        // 3-day window before the 20th: 17, 18, 19. The 18th has no record; the 20th is d.
        let h = hist(&[("2026-10-16", 1000, None), ("2026-10-17", 100, None), ("2026-10-19", 300, None), ("2026-10-20", 999, None)]);
        assert_eq!(avg_before(&h, d("2026-10-20"), 3, SizeBasis::Primary), (Some(200.0), 2));
        assert_eq!(avg_before(&h, d("2026-10-16"), 3, SizeBasis::Primary), (None, 0), "no earlier day");
        assert_eq!(change_vs_avg_pct(Some(300), Some(200.0)), Some(50.0));
        assert_eq!(change_vs_avg_pct(Some(100), Some(300.0)), Some(-66.67));
        assert_eq!(change_vs_avg_pct(Some(100), None), None);
        assert_eq!(change_vs_avg_pct(None, Some(1.0)), None);
        assert_eq!(change_vs_avg_pct(Some(1), Some(0.0)), None);
        // Unmeasured event bytes are left out of the mean, not counted as 0.
        let e = hist(&[("2026-10-18", 1, Some(10)), ("2026-10-19", 1, None)]);
        assert_eq!(avg_before(&e, d("2026-10-20"), 7, SizeBasis::EventSize), (Some(10.0), 1));
    }

    #[test]
    fn cards() {
        let h = hist(&[
            ("2026-09-29", 50, Some(5)), // 30 days before the 29th: inside the event window
            ("2026-09-28", 70, Some(7)), // 31 days: outside
            ("2026-10-01", 100, Some(1)),
            ("2026-10-27", 200, None),
            ("2026-10-28", 400, Some(40)),
            ("2026-10-29", 1000, Some(100)), // today, as of the last run
        ]);
        let c = super::cards(&h, d("2026-10-29"), 3, SizeBasis::Primary, Some(123));
        assert_eq!(c["yesterday"], json!({ "day": "2026-10-28", "value": 400, "changeVsAvgPct": 100.0, "final": false }),
                   "against the 25th..27th: only the 27th (200) has a record");
        assert_eq!(c["average"], json!({ "days": 3, "daysWithData": 2, "value": 300 }), "26th, 27th, 28th: two with a record");
        assert_eq!(c["monthSoFar"], json!({ "month": "2026-10", "value": 700, "days": 28, "daysMeasured": 3, "notFinal": 3,
                                            "todayValue": 1000, "asOf": 123 }), "today beside it, not in it; three of the 28 finished days, none final");
        assert_eq!(c["eventBytes30"]["value"], 46, "29 Sep .. 28 Oct, measured only; today excluded");
        assert_eq!(c["eventBytes30"]["daysMeasured"], 3);
        assert_eq!(cards_from(d("2026-10-29"), 3), d("2026-09-29"), "30 days back reaches furthest");
        assert_eq!(cards_from(d("2026-10-29"), 60), d("2026-08-29"), "the average before yesterday");
        assert_eq!(cards_from(d("2026-10-31"), 3), d("2026-10-01"), "the first of the month");
        let none = super::cards(&hist(&[("2026-10-28", 1, None)]), d("2026-10-29"), 7, SizeBasis::EventSize, None);
        assert_eq!(none["eventBytes30"]["value"], Value::Null, "nothing measured is null, not 0");
        assert_eq!(none["yesterday"]["value"], Value::Null);
        assert_eq!(none["monthSoFar"]["value"], Value::Null);
        assert_eq!((none["monthSoFar"]["days"].as_i64(), none["monthSoFar"]["daysMeasured"].as_u64()), (Some(28), Some(0)), "0 of 28 finished days measured");
        assert_eq!(none["yesterday"]["changeVsAvgPct"], Value::Null, "no earlier day, no change");
    }

    #[test]
    fn window_totals_keep_unmeasured_null() {
        let a = Totals { indices: 2, pri_bytes: Some(10), total_bytes: Some(20), docs: Some(5), ..Totals::default() };
        let b = Totals { indices: 1, pri_bytes: Some(1), total_bytes: Some(2), docs: None, event_bytes: Some(7), ..Totals::default() };
        // Split by time: documents and event bytes count, the size is not measured.
        let c = Totals { indices: 1, pri_bytes: None, total_bytes: None, docs: Some(3), event_bytes: Some(1), unmeasured_size_indices: 1, ..Totals::default() };
        let t = super::window_totals(&[&a, &b, &c]);
        assert_eq!(t, json!({ "days": 3, "indices": 4, "priBytes": 11, "totalBytes": 22, "sizeUnmeasuredDays": 1,
                              "docs": 8, "eventBytes": 8, "subBytes": null }));
        let none = super::window_totals(&[&c]);
        assert_eq!((none["priBytes"].clone(), none["totalBytes"].clone()), (Value::Null, Value::Null), "not measured is null, never 0");
    }

    #[test]
    fn avg_per_month_leaves_the_current_month_out() {
        let rows = [json!({ "partial": false, "basisBytes": 300 }), json!({ "partial": false, "basisBytes": null }),
                    json!({ "partial": false, "basisBytes": 100 }), json!({ "partial": true, "basisBytes": 5000 })];
        assert_eq!(super::avg_per_month(&rows), Some(200));
        assert_eq!(super::avg_per_month(&rows[3..]), None, "only the month so far: no average");
    }

    fn day(k: &str, pri: u64, docs: Option<u64>, live: bool, tag: &[(&str, u64)], missing: u64, other: u64) -> Day {
        let mut x = Day { day: k.into(), live, pri_bytes: Some(pri), total_bytes: Some(pri * 2), docs, event_bytes: docs.map(|n| n * 2), ..Day::default() };
        x.fields.insert("tag".into(), FieldAgg {
            field: Some("tag1".into()),
            top: tag.iter().map(|(v, n)| TopValue { value: v.to_string(), docs: *n, event_bytes: Some(n * 2), sub_bytes: None }).collect(),
            missing_docs: missing, other_docs: other, missing_event_bytes: Some(missing * 2), other_event_bytes: Some(other * 2),
            ..FieldAgg::default()
        });
        x.fields.insert("sourceHost".into(), FieldAgg { error: Some("src_hostname: not in the mapping".into()), ..FieldAgg::default() });
        x
    }

    #[test]
    fn top_value_and_daily_row() {
        let x = day("2026-10-20", 1000, Some(100), true, &[("fw", 60), ("px", 30)], 10, 0);
        assert_eq!(top_value(&x, "tag"), json!({ "value": "fw", "docs": 60, "share": 0.6 }));
        assert_eq!(top_value(&x, "sourceHost"), Value::Null, "an unresolved field has no top value");
        let h = hist(&[("2026-10-19", 500, None)]);
        let r = daily_row(&x, &Totals::of(&x, None).unwrap(), &h, 7, SizeBasis::Primary, None);
        assert_eq!((r["basis"].as_u64(), r["avg"].as_u64(), r["changeVsAvgPct"].as_f64()), (Some(1000), Some(500), Some(100.0)));
        assert_eq!(r["top"]["tag"]["value"], "fw");
        assert_eq!((r["avgDays"].as_u64(), r["earlierDays"].as_u64()), (Some(1), Some(1)), "one day averaged, not 7");
        let e = daily_row(&x, &Totals::of(&x, None).unwrap(), &h, 7, SizeBasis::EventSize, None);
        assert_eq!((e["avgDays"].as_u64(), e["earlierDays"].as_u64(), e["changeVsAvgPct"].clone()), (Some(0), Some(1), Value::Null),
                   "an earlier day whose event bytes are not measured is an earlier day");
        let r = daily_row(&x, &Totals::of(&x, None).unwrap(), &h, 7, SizeBasis::Primary, Some("linux"));
        assert_eq!(r["top"]["tag"], Value::Null, "under a source filter top values are not available");
    }

    #[test]
    fn month_summary_and_row() {
        let mut days = BTreeMap::new();
        for x in [
            day("2026-10-01", 100, Some(10), false, &[("fw", 8)], 2, 0),
            day("2026-10-02", 300, Some(30), true, &[("px", 20), ("fw", 5)], 5, 0),
            day("2026-10-03", 200, None, true, &[], 0, 0),
        ] {
            days.insert(x.day.clone(), x);
        }
        let s = month_summary("2026-10", &days);
        assert_eq!((s.days_with_data, s.live_days, s.kept_days), (3, 2, 1));
        assert_eq!((s.pri_bytes, s.docs, s.event_bytes), (Some(600), Some(40), Some(80)));
        assert_eq!(s.peak_primary, Some(Peak { day: "2026-10-02".into(), bytes: 300 }));
        assert_eq!(s.top["tag"], Some(TopSum { value: "px".into(), docs: 20 }), "by summed docs: px 20 > fw 13");
        assert_eq!(s.top["sourceHost"], None);
        let r = month_row(&s, SizeBasis::Primary, "2026-10");
        assert_eq!(r["avgPerDay"], 200, "Σ basis ÷ daysWithData");
        assert_eq!(r["partial"], true);
        assert_eq!(r["peakDay"], json!({ "day": "2026-10-02", "bytes": 300 }));
        assert_eq!(r["top"]["tag"]["share"], 0.5);
        assert_eq!((r["avgPriPerDay"].clone(), r["peakPrimary"].clone()), (json!(200), json!({ "day": "2026-10-02", "bytes": 300 })));
        let r = month_row(&s, SizeBasis::EventSize, "2026-11");
        assert_eq!(r["avgPerDay"], 40, "event bytes over the two days they were measured");
        assert_eq!(r["partial"], false);
        assert_eq!(r["avgPriPerDay"], 200, "primary beside the basis, whatever the basis");
        assert_eq!(r["peakPrimary"], json!({ "day": "2026-10-02", "bytes": 300 }));
        assert_eq!(r["peakDay"]["bytes"], 60, "the basis peak is event bytes: day 2's 30 docs × 2");
        let t = month_row(&s, SizeBasis::Total, "2026-11");
        assert_eq!((t["avgPerDay"].as_u64(), t["avgPriPerDay"].as_u64()), (Some(400), Some(200)));
    }

    /// A day split by time has documents and event bytes but no size: the month's size sums
    /// and averages leave it out and say how many they left out; nothing becomes 0.
    #[test]
    fn a_day_whose_size_is_not_measured_is_left_out_of_the_sizes() {
        let mut days = BTreeMap::new();
        let dated = day("2026-10-01", 100, Some(10), true, &[("fw", 10)], 0, 0);
        let mut split = day("2026-10-02", 0, Some(30), true, &[("fw", 30)], 0, 0);
        split.pri_bytes = None;
        split.total_bytes = None;
        split.unmeasured_size_indices = 1;
        // Dated in part, split by time in part: the dated part is kept, not shown as the day's.
        let mut mixed = day("2026-10-03", 500, Some(20), true, &[("fw", 20)], 0, 0);
        mixed.unmeasured_size_indices = 2;
        assert_eq!(mixed.sizes(), (None, None));
        assert_eq!(dated.sizes(), (Some(100), Some(200)));
        for x in [dated, split.clone(), mixed] {
            days.insert(x.day.clone(), x);
        }
        let s = month_summary("2026-10", &days);
        assert_eq!((s.pri_bytes, s.size_unmeasured_days, s.docs), (Some(100), 2, Some(60)));
        assert_eq!(s.peak_primary, Some(Peak { day: "2026-10-01".into(), bytes: 100 }));
        let r = month_row(&s, SizeBasis::Primary, "2026-11");
        assert_eq!((r["avgPerDay"].as_u64(), r["avgPriPerDay"].as_u64(), r["sizeUnmeasuredDays"].as_u64()), (Some(100), Some(100), Some(2)),
                   "the average is over the one day whose size was measured");
        let only = month_summary("2026-10", &[("2026-10-02".to_string(), split.clone())].into_iter().collect());
        assert_eq!(month_row(&only, SizeBasis::Primary, "2026-11")["priBytes"], Value::Null);
        assert_eq!(month_row(&only, SizeBasis::Primary, "2026-11")["avgPerDay"], Value::Null);
        let t = Totals::of(&split, None).unwrap();
        assert_eq!((t.pri_bytes, t.docs, t.unmeasured_size_indices), (None, Some(30), 1));
        assert_eq!(basis(&t, SizeBasis::Primary), None);
        let b = breakdown(&[&split], "tag", 25);
        assert_eq!((b["rows"][0]["docs"].as_u64(), b["rows"][0]["estPriBytes"].clone()), (Some(30), Value::Null), "no size measured: no estimate, not 0");
        assert_eq!((b["totals"]["priBytes"].clone(), b["totals"]["estPriBytes"].clone(), b["rows"][0]["sharePct"].clone()), (Value::Null, Value::Null, Value::Null));
        assert_eq!(b["totals"]["sizeUnmeasuredDays"], 1);
        assert_eq!((b["errorBound"].clone(), b["errorBoundUnknownDays"].as_u64()), (Value::Null, Some(1)), "a day that recorded no bound is unknown, not exact");
    }

    #[test]
    fn breakdown_estimates_primary_per_value_and_lists_missing_and_other() {
        let a = day("2026-10-01", 1000, Some(100), true, &[("fw", 50), ("px", 40)], 10, 0);
        let b = day("2026-10-02", 2000, Some(100), true, &[("fw", 100)], 0, 0);
        let skipped = day("2026-10-03", 5000, None, true, &[("zz", 1)], 0, 0);
        let r = breakdown(&[&a, &b, &skipped], "tag", 25);
        let rows = r["rows"].as_array().unwrap();
        assert_eq!(rows[0]["value"], "fw");
        assert_eq!(rows[0]["docs"], 150);
        assert_eq!(rows[0]["eventBytes"], 300);
        assert_eq!(rows[0]["estPriBytes"], 2500, "50/100×1000 + 100/100×2000");
        assert_eq!(rows[0]["daysSeen"], 2);
        assert_eq!(rows[1]["estPriBytes"], 400);
        let missing = rows.iter().find(|r| r["kind"] == "missing").unwrap();
        assert_eq!((missing["value"].as_str(), missing["docs"].as_u64(), missing["estPriBytes"].as_u64()), (Some("(not set)"), Some(10), Some(100)));
        assert_eq!(r["totals"]["estPriBytes"], 3000, "the estimate adds up to the measured primary size");
        assert_eq!(rows[0]["sharePct"], 83.33);
        assert_eq!(r["resolved"], "tag1");
        // Top 1: px folds into "all others".
        let r1 = breakdown(&[&a, &b], "tag", 1);
        let other = r1["rows"].as_array().unwrap().iter().find(|r| r["kind"] == "other").unwrap().clone();
        assert_eq!(other["docs"], 40);
        // A field that never resolved says so instead of a table of zeroes.
        let e = breakdown(&[&a], "sourceHost", 25);
        assert!(e["error"].as_str().unwrap().contains("not in the mapping"), "{e}");
    }
}
