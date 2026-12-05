//! The Log Delay › Reports workbooks (docs/LOGDELAY.md "Reports"): date-wise, weekly and the
//! trend. Only .xlsx — no CSV of these reports anywhere (the owner's rule). The rows, the
//! figures and their definitions are logdelay/late.rs's; this file only lays them out.

use super::xlsx::{self, date_serial, Cell, Fmt, Sheet};
use crate::logdelay::late::{self, DayReport, Level, NotMeasured, Row, WeekReport};
use serde_json::Value;

/// The owner's eleven columns, in the owner's order.
pub const COLUMNS: [&str; 11] = ["Date (IST)", "company", "branch", "log_type", "zone", "device_ip", "src_hostname", "device", "device_status", "delay_min", "event_created (IST)"];

/// What delay_min is, in the words the page's footnote and the About sheet both use.
pub const DELAY_MIN_TEXT: &str = "The average of that day's late readings for that device and log type, in minutes: arrival time minus event time, \
corrected for the device's time zone (the minutes the Live tab shows). A device whose logs carry another zone's time that could not be corrected \
is listed on a row of its own with its raw minutes, when they reach the delay line (a device in UTC reads about 330 min); its zone column says \
which zone. Delay is yellow, Critical red, by each cluster's own levels (see Levels).";
pub const EVENT_TEXT: &str = "The event time of the day's newest late reading, IST, when it was read from the cluster's event-time field; \
— when that reading's time came from a fallback field (the time the log was stored), which is not when the event happened.";
pub const FIELDS_TEXT: &str = "company, branch, zone, device_ip, device and device_status are fields in the logs, read from the device's newest \
document with each measurement. — = the device's logs carry no such field.";
pub const FIELDS_BEFORE_TEXT: &str = "Readings stored before ElasticPro 0.3.106 did not read company, branch, device_ip, device and device_status: \
on those rows — means not collected, not absent from the logs.";
pub const SOURCE_TEXT: &str = "ElasticPro's stored measurements (kept 90 days). Building this report asks no cluster.";
/// What a figure of a period with nothing measured is (`late::nothing_measured`): said, never 0.
pub const NOTHING_MEASURED_TEXT: &str = "Nothing was measured (no cluster gave a reading, or no reading measured a device): \
how many devices were late is not known — not 0.";
/// A cell whose period had nothing measured.
pub const NOT_MEASURED: &str = "not measured";
pub const COVERAGE_TEXT: &str ="Measured: readings that day and fewer than 20 % of its scheduled tries failed. Partly measured: readings, \
but 20 % or more of the tries failed — its late devices are listed, its count may be short. Not measured: no reading — unknown, never on time.";

fn text(v: &Option<String>) -> Cell {
    Cell::text(v.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "—".into()))
}

fn mins(v: f64, level: Level) -> Cell {
    Cell::Styled(v, if level == Level::Critical { Fmt::MinsCrit } else { Fmt::MinsDelay })
}

fn date_cell(day: &str) -> Cell {
    late::parse_day(day).map(|d| Cell::Styled(date_serial(d), Fmt::Date)).unwrap_or_else(|| Cell::text(day))
}

fn row_cells(r: &Row) -> Vec<Cell> {
    vec![
        date_cell(&r.day), text(&r.company), text(&r.branch), text(&r.log_type), text(&r.zone), text(&r.device_ip),
        Cell::text(&r.src_hostname), text(&r.device), text(&r.device_status), mins(r.delay_min, r.level),
        Cell::text(r.event_created.clone().unwrap_or_else(|| "—".into())),
    ]
}

/// A week's day with nothing measured, as one By day line: the date, then "not measured" and why.
fn day_not_measured(d: &late::WeekDay) -> Vec<Cell> {
    let who = if d.not_measured.is_empty() { "no device was measured".to_string() } else { format!("no reading from {}", d.not_measured.join(", ")) };
    vec![date_cell(&d.day), Cell::text(format!("{NOT_MEASURED} — {who}: whether any device was late is not known, never 0"))]
}

fn header(cols: &[&str]) -> Vec<Cell> {
    cols.iter().map(|c| Cell::head(*c)).collect()
}

fn about_sheet(lines: &[(String, String)]) -> Sheet {
    let mut rows = vec![vec![Cell::head("About"), Cell::head("")]];
    rows.extend(lines.iter().map(|(k, v)| vec![Cell::head(k.as_str()), Cell::text(v.as_str())]));
    Sheet { name: "About".into(), rows }
}

fn tries_words(n: &NotMeasured) -> String {
    match (n.tries, n.failed) {
        (Some(t), Some(f)) => format!("{f} of {t} tries failed"),
        _ => "no try recorded".into(),
    }
}

/// "acme-dr-es — all day: connection refused … (24 of 24 tries failed)"; "none".
pub fn not_measured_text(list: &[NotMeasured]) -> String {
    if list.is_empty() {
        return "none: every cluster in the report gave at least one reading".into();
    }
    list.iter().map(|n| format!("{} — {}: {} ({})", n.name, n.when, n.reason, tries_words(n))).collect::<Vec<_>>().join("; ")
}

/// "edge — measured in 3 of 24 runs: the request timed out"; "none".
pub fn partly_text(list: &[NotMeasured]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter().map(|n| format!("{} — {}: {}", n.name, n.when, n.reason)).collect::<Vec<_>>().join("; ")
}

/// The clusters not measured and partly measured, below a sheet's table: where the reader looks.
fn coverage_rows(not_measured: &[NotMeasured], partly: &[NotMeasured]) -> Vec<Vec<Cell>> {
    let mut rows = vec![vec![], vec![Cell::head("Clusters not measured"), Cell::head("when"), Cell::head("why"), Cell::head("tries")]];
    if not_measured.is_empty() {
        rows.push(vec![Cell::text("none")]);
    }
    for n in not_measured {
        rows.push(vec![Cell::text(&n.name), Cell::text(&n.when), Cell::text(&n.reason), Cell::text(tries_words(n))]);
    }
    if !partly.is_empty() {
        rows.push(vec![]);
        rows.push(vec![Cell::head("Clusters partly measured"), Cell::head("runs"), Cell::head("why the rest failed"), Cell::head("tries")]);
        for n in partly {
            rows.push(vec![Cell::text(&n.name), Cell::text(&n.when), Cell::text(&n.reason), Cell::text(tries_words(n))]);
        }
    }
    rows
}

/// Who built it and when, for the About sheet.
pub struct Built<'a> {
    pub at_text: String,
    pub by: &'a str,
    pub scheduled: bool,
    /// Built after its time by the schedule (a missed run caught up): said in the Built line.
    pub late: bool,
    /// Which clusters the report covers, and why those: the schedule's list, the clusters a
    /// person sees, the ones chosen — always only the clusters in it.
    pub scope: String,
    /// The period was not over (or a run was still writing it): "until 14:05 IST" — every
    /// figure is so far, not final.
    pub partial: Option<String>,
}

fn built_line(b: &Built<'_>, schedule: &str) -> String {
    let late = if b.late { " — built late, after its time (the server was not running then)" } else { "" };
    if b.scheduled {
        format!("{} IST by the schedule ({schedule}; mailed to the log delay report's recipients when its mailed schedule is on){late}", b.at_text)
    } else {
        format!("{} IST by {}", b.at_text, b.by)
    }
}

fn clusters_line(measured: u64, partly: u64, total: u64, when: &str, b: &Built<'_>) -> String {
    format!("{measured} of {total} measured {when}, {partly} partly measured. {}", b.scope)
}

/// "SO FAR, until 14:05 IST — not final", for the title rows and the file name's words.
pub fn partial_words(until: &str) -> String {
    format!("SO FAR, until {until} IST — not final: the day is not over, its figures will change")
}

pub fn datewise(r: &DayReport, b: &Built<'_>) -> Result<Vec<u8>, String> {
    let mut rows = vec![];
    if let Some(u) = &b.partial {
        rows.push(vec![Cell::head(partial_words(u))]);
    }
    rows.push(header(&COLUMNS));
    rows.extend(r.rows.iter().map(row_cells));
    rows.extend(coverage_rows(&r.not_measured, &r.partly));
    let day = late::parse_day(&r.day);
    let span = match &b.partial { Some(u) => format!("00:00 – {u} IST, so far — not final"), None => "00:00 – 24:00 IST".into() };
    let mut about = vec![
        ("Report".to_string(), "Date-wise late devices".to_string()),
        ("Day".into(), day.map(|d| format!("{}, {span}", crate::logdelay::time::long_date(d))).unwrap_or_else(|| r.day.clone())),
        ("Built".into(), built_line(b, "every day at 01:00 IST for the day before")),
        ("Clusters".into(), clusters_line(r.tiles.clusters_measured, r.tiles.clusters_partly, r.tiles.clusters, &format!("on {}", r.date), b)),
        ("Not measured".into(), format!("{} Their devices are not in this report and are not counted as on time. Also listed below the table.", not_measured_text(&r.not_measured))),
        ("Partly measured".into(), partly_text(&r.partly)),
        ("Measured, partly, not".into(), COVERAGE_TEXT.into()),
        ("Rows".into(), if r.tiles.nothing_measured {
            format!("Devices late that day: one row per device and log type, longest delay first. {} rows. {NOTHING_MEASURED_TEXT}", r.rows.len())
        } else {
            format!("Devices late that day: one row per device and log type, longest delay first. {} rows; {} devices late of {} measured \
(Delay {}, Critical {}). A device late in two log types is one device; its level is its higher one.",
                r.rows.len(), r.tiles.devices_late, r.tiles.devices_measured, r.tiles.delay, r.tiles.critical)
        }),
        ("Levels".into(), r.levels_text.clone()),
        ("delay_min".into(), DELAY_MIN_TEXT.into()),
        ("event_created".into(), EVENT_TEXT.into()),
        ("company … device_status".into(), FIELDS_TEXT.into()),
    ];
    if r.lines_before_fields > 0 {
        about.push(("Older readings".into(), FIELDS_BEFORE_TEXT.into()));
    }
    about.push(("Source".into(), SOURCE_TEXT.into()));
    xlsx::workbook(&[Sheet { name: "Date-wise".into(), rows }, about_sheet(&about)])
}

pub fn weekly(w: &WeekReport, b: &Built<'_>) -> Result<Vec<u8>, String> {
    let n_days = w.days.len();
    let mut by_day = vec![];
    if let Some(u) = &b.partial {
        by_day.push(vec![Cell::head(format!("SO FAR, until {u} IST — not final: the week is not over ({n_days} of 7 days begun), its figures will change"))]);
    }
    by_day.push(header(&COLUMNS));
    // 0.3.108: a day nothing was measured has a line of its own, in its place among the days (the
    // page's By day does the same): such a day has no late row, and that is not "none late".
    let mut dark = w.days.iter().filter(|d| d.nothing_measured).peekable();
    for r in &w.by_day {
        while let Some(d) = dark.next_if(|d| d.day < r.day) {
            by_day.push(day_not_measured(d));
        }
        by_day.push(row_cells(r));
    }
    by_day.extend(dark.map(day_not_measured));
    by_day.extend(coverage_rows(&w.not_measured, &w.partly));
    let days_head = format!("days_late (of {n_days})");
    let mut by_device = vec![header(&["company", "branch", "log_type", "zone", "device_ip", "src_hostname", "device", "device_status",
                                      days_head.as_str(), "average delay_min (week)", "highest day delay_min", "highest on (IST)"])];
    for d in &w.by_device {
        let r = &d.last;
        by_device.push(vec![
            text(&r.company), text(&r.branch), text(&r.log_type), text(&r.zone), text(&r.device_ip), Cell::text(&r.src_hostname), text(&r.device),
            text(&r.device_status), Cell::Int(d.days_late as f64), Cell::Styled(d.week_avg, Fmt::Mins), mins(d.highest, r.level),
            date_cell(&iso_of(&d.highest_date)),
        ]);
    }
    let mut day_by_day = vec![header(&["Date (IST)", "devices late", "Delay", "Critical", "clusters measured", "clusters partly measured", "clusters not measured"])];
    for d in &w.days {
        let named = |l: &[String]| if l.is_empty() { "0".to_string() } else { format!("{} ({})", l.len(), l.join(", ")) };
        // A day with nothing measured: its counts are not known, never 0.
        let count = |n: u64| if d.nothing_measured { Cell::text(NOT_MEASURED) } else { Cell::Int(n as f64) };
        day_by_day.push(vec![date_cell(&d.day), count(d.devices_late), count(d.delay), count(d.critical),
                             Cell::Int(d.clusters_measured as f64), Cell::text(named(&d.partly)), Cell::text(named(&d.not_measured))]);
    }
    let thu = late::parse_day(&w.week);
    let span = |t: chrono::NaiveDate| match &b.partial {
        Some(u) => format!("{} 00:00 → {u} IST so far, {n_days} of 7 days begun — not final", crate::logdelay::time::long_date(t)),
        None => format!("{} 00:00 → {} 00:00 IST (7 days, Thu – Wed)", crate::logdelay::time::long_date(t), crate::logdelay::time::long_date(t + chrono::Duration::days(7))),
    };
    let mut about = vec![
        ("Report".to_string(), "Weekly late devices".to_string()),
        ("Week".into(), thu.map(span).unwrap_or_else(|| w.week.clone())),
        ("Built".into(), built_line(b, "every Friday at 01:00 IST for the week that ended on Thursday 00:00")),
        ("Clusters".into(), clusters_line(w.tiles.clusters_measured, w.tiles.clusters_partly, w.tiles.clusters, "every day of the week", b)),
        ("Not measured".into(), format!("{} Also listed below the By day table.", not_measured_text(&w.not_measured))),
        ("Partly measured".into(), format!("{} A cluster with readings on some days and none on others, or with too many failed tries, is partly measured.", partly_text(&w.partly))),
        ("Measured, partly, not".into(), COVERAGE_TEXT.into()),
        ("By day".into(), format!("The owner's 11 columns for every day of the week: one row per device, log type and day it was late, by day then longest delay first, and a \"not measured\" line for a day nothing was measured. {} rows.", w.by_day.len())),
        ("By device".into(), format!("One row per device and log type late at least once in the week: days late, the average delay_min over the week's late readings, \
its highest day and when. {} rows. {}", w.by_device.len(),
            if w.tiles.nothing_measured { NOTHING_MEASURED_TEXT.to_string() } else { format!("{} devices late of {} measured in the week.", w.tiles.devices_late, w.tiles.devices_measured) })),
        ("Day by day".into(), format!("Late devices per day by level, and the clusters partly measured or with no reading that day (unknown for them, not on time). \
A day with nothing measured reads \"{NOT_MEASURED}\": its counts are not known, not 0.")),
        ("Levels".into(), w.levels_text.clone()),
        ("delay_min".into(), DELAY_MIN_TEXT.into()),
        ("event_created".into(), EVENT_TEXT.into()),
        ("company … device_status".into(), FIELDS_TEXT.into()),
    ];
    if w.lines_before_fields > 0 {
        about.push(("Older readings".into(), FIELDS_BEFORE_TEXT.into()));
    }
    about.push(("Source".into(), SOURCE_TEXT.into()));
    xlsx::workbook(&[Sheet { name: "By day".into(), rows: by_day }, Sheet { name: "By device".into(), rows: by_device },
                     Sheet { name: "Day by day".into(), rows: day_by_day }, about_sheet(&about)])
}

/// `03-12-2026` → `2026-12-03`.
fn iso_of(dmy: &str) -> String {
    late::parse_day(dmy).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_else(|| dmy.to_string())
}

/// The trend's workbook: the series shown (one column group per cluster) and the by-cluster table.
pub fn trend(answer: &Value, b: &Built<'_>) -> Result<Vec<u8>, String> {
    let series = &answer["series"];
    let clusters = series["clusters"].as_array().cloned().unwrap_or_default();
    let mut head = vec![Cell::head("From (IST)"), Cell::head("To (IST)")];
    for c in &clusters {
        let n = c["name"].as_str().unwrap_or("");
        head.extend([Cell::head(format!("{n} delay %")), Cell::head(format!("{n} devices late")), Cell::head(format!("{n} devices measured"))]);
    }
    let mut rows = vec![head];
    for (i, p) in series["points"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        let t = |k: &str| p[k].as_i64().map(late::ist_text).map(|s| s.get(..16).unwrap_or("").to_string()).unwrap_or_default();
        let mut r = vec![Cell::text(t("from")), Cell::text(t("to"))];
        for c in &clusters {
            let v = &c["values"][i];
            if v.is_null() {
                r.extend([Cell::text("still being read"), Cell::Empty, Cell::Empty]);
                continue;
            }
            r.push(match v["pct"].as_f64() { Some(p) => Cell::Styled(p, Fmt::OneDec), None => Cell::text("no data") });
            r.push(Cell::Int(v["late"].as_f64().unwrap_or(0.0)));
            r.push(Cell::Int(v["measured"].as_f64().unwrap_or(0.0)));
        }
        rows.push(r);
    }
    let mut table = vec![header(&["Cluster", "Devices (today)", "Last 2 h %", "Last 6 h %", "Last 12 h %", "Today %", "This week %", "Trend (8 days)"])];
    for c in answer["table"].as_array().cloned().unwrap_or_default() {
        // null: not read yet within the answer's time (pending); a count with no pct: nothing measured.
        let pct = |k: &str| match (&c[k], c[k]["pct"].as_f64()) {
            (Value::Null, _) => Cell::text("still being read"),
            (_, Some(p)) => Cell::Styled(p, Fmt::OneDec),
            (_, None) => Cell::text("no data"),
        };
        // Today's devices: not measured today (no reading) is said so; not read yet is pending — never 0.
        let devices = match c["devices"].as_f64() {
            Some(n) => Cell::Int(n),
            None if c["coverage"] == "not_measured" => Cell::text(NOT_MEASURED),
            None => Cell::text("pending"),
        };
        let name = c["name"].as_str().unwrap_or("");
        let name = if c["coverage"] == "partly" { format!("{name} (partly measured today: {})", c["runs"].as_str().unwrap_or("some tries failed")) } else { name.to_string() };
        table.push(vec![Cell::text(name), devices, pct("h2"), pct("h6"), pct("h12"),
                        pct("today"), pct("week"), Cell::text(c["trend"].as_str().unwrap_or("—"))]);
    }
    let about = vec![
        ("Report".to_string(), "Log delay trend: delay % per cluster".to_string()),
        ("Step".into(), format!("{} over the last {} days, IST", series["step"].as_str().unwrap_or(""), answer["days"].as_i64().unwrap_or(0))),
        ("Built".into(), built_line(b, "")),
        ("Clusters".into(), b.scope.clone()),
        ("delay %".into(), "Devices late (a late reading in the window, as in the date-wise report: corrected minutes at or over the cluster's delay line; \
raw minutes only for a device in another zone) ÷ devices measured in that window. \"no data\" = nothing was measured in the window — never 0 %. \
\"still being read\" and \"pending\" = not read yet within the time the answer may take: export again shortly. \
Devices (today) \"not measured\" = the cluster has no reading today.".into()),
        ("Levels".into(), answer["levelsText"].as_str().unwrap_or("each cluster's own levels (Settings › Log delay)").to_string()),
        ("Trend".into(), "The last 4 days' average delay % against the 4 days before: half a point or more up is rising, down is falling, else steady; — with fewer than two known days in either half.".into()),
        ("Source".into(), SOURCE_TEXT.into()),
    ];
    xlsx::workbook(&[Sheet { name: "Delay %".into(), rows }, Sheet { name: "By cluster".into(), rows: table }, about_sheet(&about)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logdelay::late::{ClusterDay, DayDigest, DayFacts, DigestBuilder, Switches};
    use crate::logdelay::levels::Levels;
    use serde_json::json;

    /// The sheets of a book, each as its rows of cell texts (inline strings and numbers).
    fn open(bytes: &[u8]) -> Vec<(String, Vec<Vec<String>>)> {
        let files = super::super::zip::read(bytes).unwrap();
        let get = |n: &str| String::from_utf8(files.iter().find(|(name, _)| name == n).unwrap().1.clone()).unwrap();
        let wb = get("xl/workbook.xml");
        let names: Vec<String> = wb.split("<sheet name=\"").skip(1).map(|s| s.split('"').next().unwrap().to_string()).collect();
        names.into_iter().enumerate().map(|(i, n)| {
            let xml = get(&format!("xl/worksheets/sheet{}.xml", i + 1));
            let rows = xml.split("<row ").skip(1).map(|r| r.split("<c ").skip(1).map(|c| {
                if let Some(t) = c.split("<t xml:space=\"preserve\">").nth(1) { t.split("</t>").next().unwrap().replace("&amp;", "&") }
                else { c.split("<v>").nth(1).map(|v| v.split("</v>").next().unwrap().to_string()).unwrap_or_default() }
            }).collect()).collect();
            (n, rows)
        }).collect()
    }

    fn report() -> DayReport {
        let day = late::parse_day("2026-12-03").unwrap();
        let (from, _) = late::day_bounds(day);
        let mut b = DigestBuilder::new(day, Levels::default());
        b.feed(&json!({ "measured_at": from + 3_600_000, "device": "pci-app", "state": "other_tz", "raw_gap_minutes": 330.059, "event_time": from, "log_type": "syslog",
                        "extras": { "company": "Cluster-2", "branch": "AWS", "Zone": "UTC", "device_ip": "192.168.1.5", "device": "linux", "device_status": "Low" }, "report_fields": true }));
        b.feed(&json!({ "measured_at": from + 7_200_000, "device": "fw & co", "state": "delay", "raw_gap_minutes": 45.5, "delay_minutes": 45.5, "log_type": "firewall", "extras": {}, "report_fields": true }));
        let (dg, _) = b.finish(true);
        let empty = DayDigest::default();
        let on = Some(Switches { off: false, target: true, armed: true });
        let facts = DayFacts { tries: 3, failed: 3, last_error: Some("no answer within 120 s".into()), switches: on, ..DayFacts::default() };
        late::day_report(day, &[ClusterDay { id: "c2", name: "Cluster-2", levels: Levels::default(), digest: &dg, facts: DayFacts { switches: on, ..DayFacts::default() }, event_fields: &[] },
                                ClusterDay { id: "edge", name: "edge-iot-es", levels: Levels::default(), digest: &empty, facts, event_fields: &[] }])
    }

    fn built(scheduled: bool, scope: &str, partial: Option<&str>) -> Built<'static> {
        Built { at_text: "Fri 4 Dec 2026 01:00".into(), by: if scheduled { "(schedule)" } else { "ann" }, scheduled, late: false, scope: scope.into(), partial: partial.map(String::from) }
    }

    #[test]
    fn the_date_wise_book_has_the_owners_columns_and_an_about() {
        let r = report();
        let book = open(&datewise(&r, &built(true, "The log delay report's clusters: Cluster-2, edge-iot-es.", None)).unwrap());
        assert_eq!(book.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["Date-wise", "About"]);
        let rows = &book[0].1;
        assert_eq!(rows[0], COLUMNS.iter().map(|c| c.to_string()).collect::<Vec<_>>());
        assert_eq!(rows[1][0], "46359", "3 Dec 2026 as an Excel date, shown dd-mm-yyyy");
        assert_eq!(&rows[1][1..10], ["Cluster-2", "AWS", "syslog", "UTC", "192.168.1.5", "pci-app", "linux", "Low", "330.059"]);
        assert_eq!(rows[2][6], "fw & co");
        assert_eq!(rows[2][9], "45.5", "the corrected minutes");
        assert_eq!(rows[2][1], "—", "absent: a dash, never a guess");
        // The clusters with no reading are on the sheet with the table, not only in About.
        let below: Vec<String> = rows.iter().skip(3).map(|r| r.join(" | ")).collect();
        assert!(below.iter().any(|l| l.starts_with("Clusters not measured")), "{below:?}");
        assert!(below.iter().any(|l| l.contains("edge-iot-es") && l.contains("3 of 3 tries failed")), "{below:?}");
        let about: Vec<String> = book[1].1.iter().map(|r| r.join(" | ")).collect();
        assert!(about.iter().any(|l| l.contains("corrected for the device's time zone") && l.contains("330")), "{about:?}");
        assert!(about.iter().any(|l| l.starts_with("Clusters") && l.contains("1 of 2 measured") && l.contains("The log delay report's clusters")), "{about:?}");
        assert!(about.iter().any(|l| l.starts_with("Levels") && l.contains("Delay from 30 min, Critical over 60 min")), "{about:?}");
        assert!(about.iter().any(|l| l.starts_with("Day") && l.contains("00:00 – 24:00 IST")));
        assert!(about.iter().any(|l| l.starts_with("Levels") && l.contains("by the levels in force then")), "{about:?}");
    }

    /// 0.3.107: a day nobody measured says so in About, never "0 devices late of 0 measured".
    #[test]
    fn a_day_with_nothing_measured_is_not_zero_late_in_about() {
        let day = late::parse_day("2026-12-03").unwrap();
        let empty = DayDigest::default();
        let facts = DayFacts { tries: 3, failed: 3, last_error: Some("refused".into()), ..DayFacts::default() };
        let r = late::day_report(day, &[ClusterDay { id: "edge", name: "edge", levels: Levels::default(), digest: &empty, facts, event_fields: &[] }]);
        let book = open(&datewise(&r, &built(false, "Every cluster: edge.", None)).unwrap());
        let rows = book[1].1.iter().map(|r| r.join(" | ")).find(|l| l.starts_with("Rows")).unwrap();
        assert!(rows.contains("not known") && !rows.contains("0 devices late"), "{rows}");
    }

    #[test]
    fn a_scoped_export_says_which_clusters_and_a_day_not_over_says_so_far() {
        let mut r = report();
        r.rows.retain(|x| x.cluster == "c2");
        let book = open(&datewise(&r, &built(false, "Clusters you can see: 1 of 3 — Cluster-2.", Some("14:05"))).unwrap());
        assert!(book[0].1[0][0].starts_with("SO FAR, until 14:05 IST — not final"), "{:?}", book[0].1[0]);
        let about: Vec<String> = book[1].1.iter().map(|r| r.join(" ")).collect();
        assert!(about.iter().any(|l| l.contains("Clusters you can see: 1 of 3 — Cluster-2.")), "{about:?}");
        assert!(about.iter().any(|l| l.contains("by ann")));
        assert!(about.iter().any(|l| l.starts_with("Day") && l.contains("00:00 – 14:05 IST, so far — not final")), "{about:?}");
    }

    #[test]
    fn the_weekly_book_has_its_four_sheets() {
        let lv = Levels::default();
        let thu = late::parse_day("2026-11-26").unwrap();
        let (from, _) = late::day_bounds(thu);
        let mut b = DigestBuilder::new(thu, lv);
        b.feed(&json!({ "measured_at": from + 3_600_000, "device": "fw", "state": "critical", "raw_gap_minutes": 142.604, "delay_minutes": 142.604, "log_type": "firewall", "extras": {}, "report_fields": true }));
        let (dg, _) = b.finish(true);
        let empty = DayDigest::default();
        let days: Vec<Vec<ClusterDay>> = (0..7).map(|i| vec![ClusterDay { id: "c1", name: "Cluster-1", levels: lv, digest: if i == 0 { &dg } else { &empty },
            facts: DayFacts { switches: Some(Switches { off: false, target: true, armed: true }), ..DayFacts::default() }, event_fields: &[] }]).collect();
        let w = late::week_report(thu, &days, 1);
        let book = open(&weekly(&w, &built(true, "The log delay report's clusters: Cluster-1.", None)).unwrap());
        assert_eq!(book.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["By day", "By device", "Day by day", "About"]);
        assert_eq!(book[1].1[0][8], "days_late (of 7)");
        assert_eq!(book[1].1[1][8], "1", "days late");
        assert_eq!(book[1].1[1][10], "142.604", "highest day");
        assert_eq!(book[2].1.len(), 8, "seven days and the header");
        assert!(book[2].1[2][6].contains("Cluster-1"), "Fri: not measured, named: {:?}", book[2].1[2]);
        // 0.3.107: a day with nothing measured is "not measured" in its counts, never 0.
        assert_eq!(&book[2].1[2][1..4], ["not measured", "not measured", "not measured"], "{:?}", book[2].1[2]);
        assert_eq!(&book[2].1[1][1..4], ["1", "0", "1"], "Thu: measured, one critical device");
        // 0.3.108: By day has the late Thursday row, then a "not measured" line for each dark day.
        assert_eq!(book[0].1[1][9], "142.604", "Thu's late row first: {:?}", book[0].1[1]);
        assert!(book[0].1[2][1].starts_with("not measured — no reading from Cluster-1"), "Fri: {:?}", book[0].1[2]);
        assert_eq!(book[0].1[2..8].iter().filter(|r| r[1].starts_with("not measured")).count(), 6, "{:?}", book[0].1);
    }

    /// The trend's devices not read yet are "pending", never 0.
    #[test]
    fn the_trend_book_says_pending_for_devices_not_read_yet() {
        let answer = json!({ "days": 8, "levelsText": "Delay from 30 min, Critical over 60 min (every cluster in the report)",
            "series": { "step": "day", "points": [], "clusters": [] },
            "table": [{ "name": "slow", "devices": null, "h2": null, "h6": null, "h12": null, "today": null, "week": null, "trend": null },
                      { "name": "flaky", "devices": 4, "coverage": "partly", "runs": "measured in 3 of 24 runs", "h2": null, "h6": null, "h12": null, "today": null, "week": null, "trend": null },
                      { "name": "dark", "devices": null, "coverage": "not_measured", "h2": { "late": 0, "measured": 0, "pct": null }, "h6": null, "h12": null,
                        "today": { "late": 0, "measured": 0, "pct": null }, "week": { "late": 1, "measured": 4, "pct": 25.0 }, "trend": null }] });
        let book = open(&trend(&answer, &built(false, "Every cluster you see: slow.", None)).unwrap());
        assert_eq!(book[1].1[1][1], "pending");
        assert_eq!(book[1].1[1][2], "still being read", "a window not read yet is not \"no data\"");
        assert_eq!(book[1].1[2][0], "flaky (partly measured today: measured in 3 of 24 runs)");
        assert_eq!(&book[1].1[3][1..6], ["not measured", "no data", "still being read", "still being read", "no data"],
                   "no reading today: not measured, not pending; nothing measured in a window: no data");
        assert_eq!(book[1].1[3][6].parse::<f64>().ok(), Some(25.0));
        let about: Vec<String> = book[2].1.iter().map(|r| r.join(" ")).collect();
        assert!(about.iter().any(|l| l.contains("pending") && l.contains("not read yet")), "{about:?}");
    }
}
