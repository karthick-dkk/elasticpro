//! The Log Delay › Reports workbooks (docs/LOGDELAY.md "Reports"): date-wise, weekly and the
//! trend. Only .xlsx — no CSV of these reports anywhere (the owner's rule). The rows, the
//! figures and their definitions are logdelay/late.rs's; this file only lays them out.

use super::xlsx::{self, date_serial, Cell, Fmt, Sheet};
use crate::logdelay::late::{self, DayReport, Level, NotMeasured, Row, WeekReport};
use serde_json::Value;

/// The owner's eleven columns, in the owner's order.
pub const COLUMNS: [&str; 11] = ["Date (IST)", "company", "branch", "log_type", "zone", "device_ip", "src_hostname", "device", "device_status", "delay_min", "event_created (IST)"];

/// What delay_min is, in the words the page's footnote and the About sheet both use.
pub const DELAY_MIN_TEXT: &str = "The average of that day's readings of 30 min or more (the cluster's delay line) for that device and log type: \
arrival time minus event time, in minutes, raw — not corrected for time zone. A device whose logs are stamped in another time zone \
is listed with its raw minutes (a device in UTC reads about 330 min). 30–60 = Delay (yellow), over 60 = Critical (red), by each cluster's own levels.";
pub const EVENT_TEXT: &str = "The event time of the day's newest late reading, IST.";
pub const FIELDS_TEXT: &str = "company, branch, zone, device_ip, device and device_status are fields in the logs, read from the device's newest \
document with each measurement. — = the device's logs carry no such field.";
pub const FIELDS_BEFORE_TEXT: &str = "Readings stored before ElasticPro 0.3.106 did not read company, branch, device_ip, device and device_status: \
on those rows — means not collected, not absent from the logs.";
pub const SOURCE_TEXT: &str = "ElasticPro's stored measurements (kept 90 days). Building this report asks no cluster.";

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

fn header(cols: &[&str]) -> Vec<Cell> {
    cols.iter().map(|c| Cell::head(*c)).collect()
}

fn about_sheet(lines: &[(String, String)]) -> Sheet {
    let mut rows = vec![vec![Cell::head("About"), Cell::head("")]];
    rows.extend(lines.iter().map(|(k, v)| vec![Cell::head(k.as_str()), Cell::text(v.as_str())]));
    Sheet { name: "About".into(), rows }
}

/// "acme-dr-es: connection refused … (24 of 24 tries failed)"; "none".
pub fn not_measured_text(list: &[NotMeasured]) -> String {
    if list.is_empty() {
        return "none: every cluster in the report gave at least one reading".into();
    }
    list.iter().map(|n| {
        let tries = match (n.tries, n.failed) {
            (Some(t), Some(f)) => format!(" ({f} of {t} tries failed)"),
            _ => String::new(),
        };
        format!("{} — {}: {}{tries}", n.name, n.when, n.reason)
    }).collect::<Vec<_>>().join("; ")
}

/// Who built it and when, for the About sheet.
pub struct Built<'a> {
    pub at_text: String,
    pub by: &'a str,
    pub scheduled: bool,
    /// The clusters chosen when the export named some (the dialog's "Specific clusters").
    pub chosen: Option<Vec<String>>,
}

fn built_line(b: &Built<'_>, schedule: &str) -> String {
    if b.scheduled { format!("{} IST by the schedule ({schedule}; mailed to the log delay report's recipients)", b.at_text) } else { format!("{} IST by {}", b.at_text, b.by) }
}

fn clusters_line(measured: u64, total: u64, when: &str, b: &Built<'_>) -> String {
    let chosen = b.chosen.as_ref().map(|c| format!(" Clusters chosen: {}.", c.join(", "))).unwrap_or_else(|| " The whole report: every cluster.".into());
    format!("{measured} of {total} measured {when}.{chosen}")
}

pub fn datewise(r: &DayReport, b: &Built<'_>) -> Result<Vec<u8>, String> {
    let mut rows = vec![header(&COLUMNS)];
    rows.extend(r.rows.iter().map(row_cells));
    let day = late::parse_day(&r.day);
    let mut about = vec![
        ("Report".to_string(), "Date-wise late devices".to_string()),
        ("Day".into(), day.map(|d| format!("{}, 00:00 – 24:00 IST", crate::logdelay::time::long_date(d))).unwrap_or_else(|| r.day.clone())),
        ("Built".into(), built_line(b, "every day at 01:00 IST for the day before")),
        ("Clusters".into(), clusters_line(r.tiles.clusters_measured, r.tiles.clusters, &format!("on {}", r.date), b)),
        ("Not measured".into(), format!("{} Their devices are not in this report and are not counted as on time.", not_measured_text(&r.not_measured))),
        ("Rows".into(), format!("Devices late that day: one row per device and log type, longest delay first. {} rows; {} devices late of {} measured \
(Delay {}, Critical {}). A device late in two log types is one device; its level is its higher one.",
            r.rows.len(), r.tiles.devices_late, r.tiles.devices_measured, r.tiles.delay, r.tiles.critical)),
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
    let mut by_day = vec![header(&COLUMNS)];
    by_day.extend(w.by_day.iter().map(row_cells));
    let mut by_device = vec![header(&["company", "branch", "log_type", "zone", "device_ip", "src_hostname", "device", "device_status",
                                      "days_late (of 7)", "average delay_min (week)", "highest day delay_min", "highest on (IST)"])];
    for d in &w.by_device {
        let r = &d.last;
        by_device.push(vec![
            text(&r.company), text(&r.branch), text(&r.log_type), text(&r.zone), text(&r.device_ip), Cell::text(&r.src_hostname), text(&r.device),
            text(&r.device_status), Cell::Int(d.days_late as f64), Cell::Styled(d.week_avg, Fmt::Mins), mins(d.highest, r.level),
            date_cell(&iso_of(&d.highest_date)),
        ]);
    }
    let mut day_by_day = vec![header(&["Date (IST)", "devices late", "delay (30–60)", "critical (over 60)", "clusters measured", "clusters not measured"])];
    for d in &w.days {
        let not = if d.not_measured.is_empty() { "0".to_string() } else { format!("{} ({})", d.not_measured.len(), d.not_measured.join(", ")) };
        day_by_day.push(vec![date_cell(&d.day), Cell::Int(d.devices_late as f64), Cell::Int(d.delay as f64), Cell::Int(d.critical as f64),
                             Cell::Int(d.clusters_measured as f64), Cell::text(not)]);
    }
    let thu = late::parse_day(&w.week);
    let mut about = vec![
        ("Report".to_string(), "Weekly late devices".to_string()),
        ("Week".into(), thu.map(|t| format!("{} 00:00 → {} 00:00 IST (7 days, Thu – Wed)", crate::logdelay::time::long_date(t),
                                            crate::logdelay::time::long_date(t + chrono::Duration::days(7)))).unwrap_or_else(|| w.week.clone())),
        ("Built".into(), built_line(b, "every Friday at 01:00 IST for the week that ended on Thursday 00:00")),
        ("Clusters".into(), clusters_line(w.tiles.clusters_measured, w.tiles.clusters, "on at least one day of the week", b)),
        ("Not measured".into(), format!("{} A cluster is counted on each day it gave at least one reading.", not_measured_text(&w.not_measured))),
        ("By day".into(), format!("The owner's 11 columns for every day of the week: one row per device, log type and day it was late, by day then longest delay first. {} rows.", w.by_day.len())),
        ("By device".into(), format!("One row per device and log type late at least once in the week: days late, the average delay_min over the week's late readings, \
its highest day and when. {} rows. {} devices late of {} measured in the week.", w.by_device.len(), w.tiles.devices_late, w.tiles.devices_measured)),
        ("Day by day".into(), "Late devices per day by level, and the clusters with no reading that day (unknown for them, not on time).".into()),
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
        let pct = |k: &str| match c[k]["pct"].as_f64() { Some(p) => Cell::Styled(p, Fmt::OneDec), None => Cell::text("no data") };
        table.push(vec![Cell::text(c["name"].as_str().unwrap_or("")), Cell::Int(c["devices"].as_f64().unwrap_or(0.0)), pct("h2"), pct("h6"), pct("h12"),
                        pct("today"), pct("week"), Cell::text(c["trend"].as_str().unwrap_or("—"))]);
    }
    let about = vec![
        ("Report".to_string(), "Log delay trend: delay % per cluster".to_string()),
        ("Step".into(), format!("{} over the last {} days, IST", series["step"].as_str().unwrap_or(""), answer["days"].as_i64().unwrap_or(0))),
        ("Built".into(), built_line(b, "")),
        ("delay %".into(), "Devices late (a late reading in the window: 30 min or more, raw, as in the date-wise report) ÷ devices measured in that window. \
\"no data\" = nothing was measured in the window — never 0 %.".into()),
        ("Trend".into(), "The last 4 days' average delay % against the 4 days before: half a point or more up is rising, down is falling, else steady; — with fewer than two known days in either half.".into()),
        ("Source".into(), SOURCE_TEXT.into()),
    ];
    xlsx::workbook(&[Sheet { name: "Delay %".into(), rows }, Sheet { name: "By cluster".into(), rows: table }, about_sheet(&about)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logdelay::late::{ClusterDay, DayDigest, DayFacts, DigestBuilder};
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
        b.feed(&json!({ "measured_at": from + 7_200_000, "device": "fw & co", "state": "delay", "raw_gap_minutes": 45.5, "log_type": "firewall", "extras": {}, "report_fields": true }));
        let (dg, _) = b.finish(true);
        let empty = DayDigest::default();
        let facts = DayFacts { tries: 3, failed: 3, last_error: Some("no answer within 120 s".into()), target: true, armed: true, ..DayFacts::default() };
        late::day_report(day, &[ClusterDay { id: "c2", name: "Cluster-2", levels: Levels::default(), digest: &dg, facts: DayFacts::default() },
                                ClusterDay { id: "edge", name: "edge-iot-es", levels: Levels::default(), digest: &empty, facts }])
    }

    #[test]
    fn the_date_wise_book_has_the_owners_columns_raw_minutes_and_an_about() {
        let r = report();
        let b = Built { at_text: "Fri 4 Dec 2026 01:00".into(), by: "(schedule)", scheduled: true, chosen: None };
        let book = open(&datewise(&r, &b).unwrap());
        assert_eq!(book.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["Date-wise", "About"]);
        let rows = &book[0].1;
        assert_eq!(rows[0], COLUMNS.iter().map(|c| c.to_string()).collect::<Vec<_>>());
        assert_eq!(rows.len(), 3, "two late rows and the header");
        assert_eq!(rows[1][0], "46359", "3 Dec 2026 as an Excel date, shown dd-mm-yyyy");
        assert_eq!(&rows[1][1..10], ["Cluster-2", "AWS", "syslog", "UTC", "192.168.1.5", "pci-app", "linux", "Low", "330.059"]);
        assert_eq!(rows[2][6], "fw & co");
        assert_eq!(rows[2][1], "—", "absent: a dash, never a guess");
        let about: Vec<String> = book[1].1.iter().map(|r| r.join(" | ")).collect();
        assert!(about.iter().any(|l| l.contains("raw — not corrected for time zone") && l.contains("330")), "{about:?}");
        assert!(about.iter().any(|l| l.contains("edge-iot-es") && l.contains("3 of 3 tries failed")), "{about:?}");
        assert!(about.iter().any(|l| l.starts_with("Clusters") && l.contains("1 of 2 measured")));
    }

    #[test]
    fn a_chosen_cluster_export_says_which_clusters() {
        let mut r = report();
        r.rows.retain(|x| x.cluster == "c2");
        let b = Built { at_text: "x".into(), by: "ann", scheduled: false, chosen: Some(vec!["Cluster-2".into()]) };
        let book = open(&datewise(&r, &b).unwrap());
        assert!(book[1].1.iter().any(|r| r.join(" ").contains("Clusters chosen: Cluster-2")));
        assert!(book[1].1.iter().any(|r| r.join(" ").contains("by ann")));
    }

    #[test]
    fn the_weekly_book_has_its_four_sheets() {
        let lv = Levels::default();
        let thu = late::parse_day("2026-11-26").unwrap();
        let (from, _) = late::day_bounds(thu);
        let mut b = DigestBuilder::new(thu, lv);
        b.feed(&json!({ "measured_at": from + 3_600_000, "device": "fw", "state": "critical", "raw_gap_minutes": 142.604, "log_type": "firewall", "extras": {}, "report_fields": true }));
        let (dg, _) = b.finish(true);
        let empty = DayDigest::default();
        let days: Vec<Vec<ClusterDay>> = (0..7).map(|i| vec![ClusterDay { id: "c1", name: "Cluster-1", levels: lv, digest: if i == 0 { &dg } else { &empty },
            facts: DayFacts { target: true, armed: true, ..DayFacts::default() } }]).collect();
        let w = late::week_report(thu, &days, 1);
        let b = Built { at_text: "Fri 4 Dec 2026 01:00".into(), by: "(schedule)", scheduled: true, chosen: None };
        let book = open(&weekly(&w, &b).unwrap());
        assert_eq!(book.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["By day", "By device", "Day by day", "About"]);
        assert_eq!(book[1].1[1][8], "1", "days late");
        assert_eq!(book[1].1[1][10], "142.604", "highest day");
        assert_eq!(book[2].1.len(), 8, "seven days and the header");
        assert!(book[2].1[2][5].contains("Cluster-1"), "Fri: not measured, named: {:?}", book[2].1[2]);
    }
}
