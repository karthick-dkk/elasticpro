//! Log Delay › Reports (0.3.106, docs/LOGDELAY.md "Reports") through the message API: who may
//! read and build, the rows are only the late ones with their corrected minutes (raw only for
//! another zone), a cluster with no reading is listed apart and never counted as zero late, the
//! export's cluster filter, a file no longer kept gets no download, a day not over is "so far";
//! and the schedule's minute: built once when final, mailed once, retried, caught up, stopped by
//! a list it cannot read.

mod support;

use base64::Engine as _;
use elasticpro_core::auth::Edition;
use elasticpro_core::logdelay::late;
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use support::{TempDir, TestServer};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

const PASSWORD: &str = "correct-horse-battery";

async fn admin(c: &Arc<Core>) -> String {
    let res = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": elasticpro_core::auth::DEFAULT_PASSWORD })).await;
    let s = res["session"].as_str().expect("a session").to_string();
    let ch = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": &s, "name": "Admin", "current": elasticpro_core::auth::DEFAULT_PASSWORD, "password": PASSWORD })).await;
    assert_eq!(ch["ok"], json!(true), "{ch}");
    s
}

async fn account(c: &Arc<Core>, admin: &str, name: &str, role: &str) -> String {
    let a = c.handle(json!({ "type": "USER_ADD", "session": admin, "name": name, "password": PASSWORD, "role": role })).await;
    assert_eq!(a["ok"], json!(true), "{a}");
    let l = c.handle(json!({ "type": "LOGIN", "name": name, "password": PASSWORD })).await;
    l["session"].as_str().expect("a session").to_string()
}

/// A stored measurement line: `corrected` is the time-zone-corrected delay the measurement wrote
/// (`delay_minutes`), `raw` the gap as read.
fn line_tz(at: i64, dev: &str, state: &str, corrected: Option<f64>, raw: f64, ty: &str, extras: Value) -> String {
    json!({ "measured_at": at, "device": dev, "state": state, "delay_minutes": corrected, "raw_gap_minutes": raw, "event_time": at - (raw * 60_000.0) as i64,
            "event_field": "event_created", "log_type": ty, "extras": extras, "report_fields": true, "types": null }).to_string()
}

fn line(at: i64, dev: &str, state: &str, raw: f64, ty: &str, extras: Value) -> String {
    let corrected = (state != "other_tz").then_some(raw);
    line_tz(at, dev, state, corrected, raw, ty, extras)
}

/// Append lines to a cluster's day files, as the store writes them.
fn store(dir: &TempDir, cluster: &str, lines: &[(i64, String)]) {
    use std::io::Write as _;
    for (ms, l) in lines {
        let f = dir.join("logdelay").join(cluster).join("m").join(format!("{}.ndjson", elasticpro_core::logdelay::time::local_day_key(*ms)));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(&f).unwrap();
        writeln!(fh, "{l}").unwrap();
    }
}

#[tokio::test]
async fn the_reports_list_only_late_devices_name_the_unmeasured_and_keep_files_honestly() {
    let dir = TempDir::new("logdelay-reports");
    let srv = TestServer::with(|_| (200, r#"{"cluster_name":"t","status":"green"}"#.into())).await;
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let s = admin(&c).await;
    let user = account(&c, &s, "uma", "user").await;
    let guest = account(&c, &s, "gus", "guest").await;
    let operator = account(&c, &s, "ollie", "operator").await;
    let p = c.handle(json!({ "type": "PRIME", "session": &s, "readOnly": true,
                             "clusters": [{ "id": "prod", "name": "Production", "url": srv.url() }, { "id": "idle", "name": "Idle", "url": srv.url() }] })).await;
    assert_eq!(p["ok"], json!(true), "{p}");

    // Two days back (IST), settled: fw late at 40 and 50 (average 45, the on-time reading not in
    // it), pci-app in another zone at raw 330.059, ok-1 on time all day; slow on IST, 40 min late
    // on top of a zone the measurement corrected (raw 370: state.rs's case); ahead stamped ahead of
    // its clock (raw −285, corrected 45); ahead-tz in another zone with a negative raw (not late).
    let now = elasticpro_core::delay_sink::now_ms();
    let day = late::ist_date(now) - chrono::Duration::days(2);
    let at = |h: u32| late::ist_at(day, h) + 60_000;
    let x = json!({ "company": "Acme", "branch": "DC1", "Zone": "5.30 IST", "device_status": "Active" });
    let lines = [
        line(at(1), "fw", "delay", 40.0, "firewall", x.clone()),
        line(at(2), "fw", "no_delay", 5.0, "firewall", x.clone()),
        line(at(3), "fw", "delay", 50.0, "firewall", x.clone()),
        line(at(4), "pci-app", "other_tz", 330.059, "syslog", json!({ "company": "Acme" })),
        line(at(5), "ok-1", "no_delay", 2.0, "linux", json!({})),
        line_tz(at(6), "slow", "delay", Some(40.0), 370.0, "linux", json!({})),
        line_tz(at(7), "ahead", "delay", Some(45.0), -285.0, "linux", json!({})),
        line_tz(at(8), "ahead-tz", "other_tz", None, -285.0, "linux", json!({})),
    ];
    store(&dir, "prod", &lines.iter().enumerate().map(|(i, l)| (at(i as u32 + 1), l.clone())).collect::<Vec<_>>());
    let key = day.format("%Y-%m-%d").to_string();

    // A guest reads none of it; a user reads the day.
    let g = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &guest, "day": &key })).await;
    assert_eq!(g["kind"], json!("forbidden"), "{g}");
    let r = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": late::dmy(day) })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let rows = r["rows"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|x| x["srcHostname"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["pci-app", "ahead", "fw", "slow"], "only the late, longest first: {r}");
    assert_eq!(rows[0]["delayMin"], json!(330.059), "another zone: its raw minutes");
    assert_eq!(rows[0]["otherTz"], json!(true));
    assert_eq!(rows[1]["delayMin"], json!(45.0), "stamped ahead: the corrected minutes, never the raw −285");
    assert_eq!(rows[2]["delayMin"], json!(45.0), "the average of the late readings alone");
    assert_eq!(rows[2]["company"], json!("Acme"));
    assert_eq!(rows[2]["date"], json!(late::dmy(day)));
    assert_eq!(rows[3]["delayMin"], json!(40.0), "corrected 40, never the raw 370");
    assert_eq!(rows[3]["level"], json!("delay"), "its level by the corrected minutes: Delay, not Critical");
    assert_eq!(r["tiles"]["devicesLate"], json!(4));
    assert_eq!(r["tiles"]["devicesMeasured"], json!(6));
    assert_eq!(r["settled"], json!(true));
    assert_eq!(r["until"], Value::Null);
    // The cluster with no reading: listed apart, with what is known, never as zero late.
    let nm = r["notMeasured"].as_array().unwrap();
    assert_eq!(nm.len(), 1, "{r}");
    assert_eq!(nm[0]["cluster"], json!("idle"));
    // Nothing was recorded that day (no report timer ran): said so — never today's settings as that day's.
    assert!(nm[0]["reason"].as_str().unwrap().starts_with("reason not recorded"), "{}", nm[0]);
    assert_eq!(nm[0]["tries"], Value::Null, "no try recorded is not zero tries failed");
    assert_eq!(r["tiles"]["clustersMeasured"], json!(1));
    assert_eq!(r["tiles"]["clusters"], json!(2));

    // Narrowed to one cluster: the other is not in the answer at all.
    let one = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": &key, "clusterIds": ["prod"] })).await;
    assert_eq!(one["notMeasured"], json!([]), "{one}");

    // The export: one .xlsx, the clusters chosen.
    let xl = c.handle(json!({ "type": "LOGDELAY_REPORT_XLSX", "session": &user, "report": "datewise", "day": &key, "clusterIds": ["prod"] })).await;
    assert_eq!(xl["ok"], json!(true), "{xl}");
    let bytes = base64::engine::general_purpose::STANDARD.decode(xl["base64"].as_str().unwrap()).unwrap();
    assert!(bytes.starts_with(b"PK"), "an xlsx is a zip");
    assert!(xl["name"].as_str().unwrap().ends_with(".xlsx"));
    let none = c.handle(json!({ "type": "LOGDELAY_REPORT_XLSX", "session": &user, "report": "csv", "day": &key })).await;
    assert_eq!(none["kind"], json!("bad_request"), "xlsx only: {none}");

    // The trend: a cluster with nothing measured is "no data" (null), never 0 %.
    let t = c.handle(json!({ "type": "LOGDELAY_TREND", "session": &user, "step": "day", "days": 8 })).await;
    assert_eq!(t["ok"], json!(true), "{t}");
    let idle = t["table"].as_array().unwrap().iter().find(|x| x["id"] == "idle").unwrap().clone();
    assert_eq!(idle["today"]["pct"], Value::Null, "{idle}");
    // 0.3.107: no reading today is "not measured" (coverage), not pending and never 0 devices.
    assert_eq!((idle["devices"].clone(), idle["coverage"].clone()), (Value::Null, json!("not_measured")), "{idle}");
    assert_eq!(r["tiles"]["nothingMeasured"], json!(false));
    // The default graph: the highest on the last day with data — prod, though today has none.
    let prod = t["series"]["clusters"].as_array().unwrap().iter().find(|x| x["id"] == "prod").cloned().expect("prod in the default graph");
    let bad = c.handle(json!({ "type": "LOGDELAY_TREND", "session": &user, "step": "3h" })).await;
    assert_eq!(bad["kind"], json!("bad_request"));
    let i = t["series"]["points"].as_array().unwrap().iter().position(|p| p["label"] == json!(late::short_day(day))).unwrap();
    assert_eq!(prod["values"][i], json!({ "late": 4, "measured": 6, "pct": 66.7 }), "{prod}");
    assert!(t["levelsText"].as_str().unwrap().contains("Delay from 30 min"), "{t}");

    // Building to keep: an operator's, not a user's.
    let refused = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &user, "report": "datewise", "day": &key })).await;
    assert_eq!(refused["kind"], json!("forbidden"), "{refused}");
    let built = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &operator, "report": "datewise", "day": &key })).await;
    assert_eq!(built["ok"], json!(true), "{built}");
    let id = built["report"]["id"].as_str().unwrap().to_string();
    let again = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": &key })).await;
    assert_eq!(again["built"]["id"], json!(id), "the built pill: {again}");
    assert!(again["builtPeriods"].as_array().unwrap().contains(&json!(key)));
    let list = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": &user })).await;
    assert_eq!(list["reports"][0]["fileKept"], json!(true), "{list}");
    assert_eq!(list["keepDays"], json!(90));
    let f = c.handle(json!({ "type": "LOGDELAY_REPORT_FILE", "session": &user, "id": &id })).await;
    assert_eq!(f["ok"], json!(true), "{f}");
    // The file goes (pruned, or by hand): no download, said so.
    let name = list["reports"][0]["file"].as_str().unwrap().to_string();
    std::fs::remove_file(dir.join("logdelay-reports").join(name)).unwrap();
    let list = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": &user })).await;
    assert_eq!(list["reports"][0]["fileKept"], json!(false), "{list}");
    let gone = c.handle(json!({ "type": "LOGDELAY_REPORT_FILE", "session": &user, "id": &id })).await;
    assert_eq!(gone["kind"], json!("file_gone"), "{gone}");
    let after = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": &key })).await;
    assert_eq!(after["built"], Value::Null, "a pill for a file no longer kept: {after}");

    // Today, not over: built "so far", said in the name and the list, never the day's report.
    let today = late::ist_date(now).format("%Y-%m-%d").to_string();
    let so_far = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &operator, "report": "datewise", "day": &today })).await;
    assert_eq!(so_far["ok"], json!(true), "{so_far}");
    assert_eq!(so_far["report"]["partial"], json!(true));
    assert!(so_far["report"]["file"].as_str().unwrap().contains("-so-far-"), "{so_far}");
    let t_day = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": &today })).await;
    assert_eq!(t_day["settled"], json!(false));
    assert!(t_day["until"].is_string(), "the time it is so far until: {t_day}");
    assert_eq!(t_day["built"], Value::Null, "no Built pill for a day not over");
    assert!(!t_day["builtPeriods"].as_array().unwrap().contains(&json!(today)), "no calendar dot either");
    let ex = c.handle(json!({ "type": "LOGDELAY_REPORT_XLSX", "session": &user, "report": "datewise", "day": &today })).await;
    assert_eq!(ex["partial"], json!(true));
    assert!(ex["name"].as_str().unwrap().contains("-so-far-"));
    let future = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": (late::ist_date(now) + chrono::Duration::days(1)).format("%Y-%m-%d").to_string() })).await;
    assert_eq!(future["kind"], json!("bad_request"), "{future}");
}

/* ------------------------------------------ the schedule ------------------------------------------ */

/// An SMTP server that accepts everything and keeps what it was sent.
struct FakeSmtp {
    port: u16,
    mails: Arc<Mutex<Vec<String>>>,
}

async fn fake_smtp() -> FakeSmtp {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = l.local_addr().unwrap().port();
    let mails: Arc<Mutex<Vec<String>>> = Arc::default();
    let kept = mails.clone();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else { break };
            let kept = kept.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"220 fake ESMTP\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let up = line.to_ascii_uppercase();
                    let reply: &[u8] = if up.starts_with("EHLO") {
                        b"250-fake\r\n250 8BITMIME\r\n"
                    } else if up.starts_with("DATA") {
                        let _ = w.write_all(b"354 go ahead\r\n").await;
                        let mut body = String::new();
                        loop {
                            let mut l = String::new();
                            if r.read_line(&mut l).await.unwrap_or(0) == 0 || l == ".\r\n" {
                                break;
                            }
                            body.push_str(&l);
                        }
                        kept.lock().unwrap().push(body);
                        b"250 queued\r\n"
                    } else if up.starts_with("QUIT") {
                        let _ = w.write_all(b"221 bye\r\n").await;
                        break;
                    } else if up.starts_with("MAIL") || up.starts_with("RCPT") || up.starts_with("RSET") || up.starts_with("NOOP") || up.starts_with("HELO") {
                        b"250 ok\r\n"
                    } else {
                        b"502 not here\r\n"
                    };
                    let _ = w.write_all(reply).await;
                }
            });
        }
    });
    FakeSmtp { port, mails }
}

/// A mail as a person reads it: quoted-printable undone, encoded subject words decoded.
fn readable(mail: &str) -> String {
    let soft = mail.replace("=\r\n", "");
    let b = soft.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'=' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    let mut text = String::from_utf8_lossy(&out).to_string();
    // =?utf-8?b?…?= words (the subject).
    while let Some(a) = text.to_ascii_lowercase().find("=?utf-8?b?") {
        let Some(len) = text[a + 10..].find("?=") else { break };
        let word = base64::engine::general_purpose::STANDARD.decode(&text[a + 10..a + 10 + len]).map(|v| String::from_utf8_lossy(&v).to_string()).unwrap_or_default();
        text.replace_range(a..a + 10 + len + 2, &word);
    }
    text
}

async fn reports(c: &Arc<Core>, s: &str) -> Value {
    let l = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": s })).await;
    assert_eq!(l["ok"], json!(true), "{l}");
    l
}

/// The schedule's minute, through restarts, a failed build, a mail server that is down, missed
/// days and a run still writing: each period built once when final, each mail sent once.
#[tokio::test]
async fn the_schedule_builds_each_period_once_when_final_and_mails_it_once() {
    let dir = TempDir::new("ldr-schedule");
    let srv = TestServer::with(|_| (200, r#"{"cluster_name":"t","status":"green"}"#.into())).await;
    let smtp = fake_smtp().await;
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let s = admin(&c).await;
    let p = c.handle(json!({ "type": "PRIME", "session": &s, "readOnly": true, "clusters": [{ "id": "prod", "name": "Production", "url": srv.url() }] })).await;
    assert_eq!(p["ok"], json!(true), "{p}");
    // A mail server that is not there (the port of a listener already closed).
    let closed = { let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap(); l.local_addr().unwrap().port() };
    let m = c.handle(json!({ "type": "MAIL_SETTINGS_SET", "session": &s, "host": "127.0.0.1", "port": closed, "security": "none", "auth": "none", "from": "ElasticPro <ep@example.com>" })).await;
    assert_eq!(m["ok"], json!(true), "{m}");
    let sc = c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "session": &s, "kind": "log_delay", "enabled": true, "to": ["noc@example.com"] })).await;
    assert_eq!(sc["ok"], json!(true), "{sc}");

    // A Monday ten days back or more: no Friday 01:00 (the weekly build) falls in the minutes
    // ticked below (Sat d−2 … Wed d+2), so only the date-wise schedule builds.
    let base = late::ist_date(elasticpro_core::delay_sink::now_ms()) - chrono::Duration::days(10);
    let d = base - chrono::Duration::days(i64::from(chrono::Datelike::weekday(&base).num_days_from_monday()));
    let days = |n: i64| d + chrono::Duration::days(n);
    let mut lines = vec![];
    for n in -3..=0 {
        let at = late::ist_at(days(n), 6);
        lines.push((at, line(at, "fw", "delay", 50.0, "firewall", json!({}))));
    }
    store(&dir, "prod", &lines);
    let mails = || smtp.mails.lock().unwrap().clone();

    // The first minute sets where the schedule starts: nothing built, nothing mailed.
    c.ldr_tick_at(late::ist_at(days(-2), 2)).await;
    let l = reports(&c, &s).await;
    assert_eq!(l["reports"], json!([]), "{l}");
    assert_eq!(l["schedules"]["datewise"]["last"], json!(days(-3).format("%Y-%m-%d").to_string()));

    // Down for three days, back at 01:00: the three days are due, oldest first. The first build fails.
    let t = late::ist_at(days(1), 1);
    c.ldr_fail_next_build_for_tests("the disk refused the file");
    c.ldr_tick_at(t).await;
    let l = reports(&c, &s).await;
    assert_eq!(l["reports"], json!([]), "a failed build keeps nothing and marks nothing handled");
    assert_eq!(l["schedules"]["datewise"]["failing"]["attempts"], json!(1), "{l}");
    assert_eq!(l["schedules"]["datewise"]["last"], json!(days(-3).format("%Y-%m-%d").to_string()));
    c.ldr_tick_at(t + 60_000).await;
    assert_eq!(reports(&c, &s).await["reports"], json!([]), "not retried before its wait");

    // After the wait: built, late; the mail server is down: failed, to be tried again.
    c.ldr_tick_at(t + 5 * 60_000).await;
    let l = reports(&c, &s).await;
    let first = l["reports"][0].clone();
    assert_eq!(first["period"], json!(days(-2).format("%Y-%m-%d").to_string()), "{l}");
    assert_eq!(first["late"], json!(true));
    assert_eq!(first["mail"]["status"], json!("failed"), "{first}");
    assert!(first["mail"]["nextAt"].is_i64());
    assert_eq!(l["schedules"]["datewise"]["failing"], Value::Null);
    assert_eq!(mails().len(), 0);

    // The mail server is back. Next minute: the next day is built and mailed; the first mail waits its turn.
    let m = c.handle(json!({ "type": "MAIL_SETTINGS_SET", "session": &s, "host": "127.0.0.1", "port": smtp.port, "security": "none", "auth": "none", "from": "ElasticPro <ep@example.com>" })).await;
    assert_eq!(m["ok"], json!(true), "{m}");
    c.ldr_tick_at(t + 6 * 60_000).await;
    assert_eq!(mails().len(), 1);
    // Its wait over: the last day is built (on time enough: not late), and the first mail goes.
    c.ldr_tick_at(t + 10 * 60_000).await;
    let l = reports(&c, &s).await;
    assert_eq!(l["reports"].as_array().unwrap().len(), 3, "{l}");
    assert!(l["reports"].as_array().unwrap().iter().all(|r| r["mail"]["status"] == json!("sent")), "{l}");
    assert_eq!(l["reports"][0]["late"], json!(false), "the newest, built ten minutes after its time");
    assert_eq!(mails().len(), 3);
    let late_mail = mails().iter().map(|m| readable(m)).find(|m| m.contains(&late::dmy(days(-2)))).expect("the first day's mail");
    assert!(late_mail.contains("Built late, at 01:05 IST"), "{late_mail}");
    assert!(late_mail.contains("Devices late: 1 "), "{late_mail}");

    // A restart, and a second process on the same data, after the minute: nothing built or mailed again.
    let c2 = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    c2.ldr_tick_at(t + 11 * 60_000).await;
    c.ldr_tick_at(t + 11 * 60_000).await;
    assert_eq!(mails().len(), 3, "no mail twice");
    assert_eq!(reports(&c, &s).await["reports"].as_array().unwrap().len(), 3, "no build twice");

    // A try cut off mid-send (the process stopped): it may have gone — not sent again.
    let ip = dir.join("logdelay-reports").join("index.json");
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    idx["kept"][0]["mail"] = json!({ "status": "sending", "attempts": 1, "nextAt": null, "at": t - 3_600_000, "to": 1, "error": null });
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    c.ldr_tick_at(t + 12 * 60_000).await;
    let l = reports(&c, &s).await;
    let cut = l["reports"].as_array().unwrap().iter().find(|r| r["mail"]["status"] == json!("failed")).cloned().expect("marked, not resent");
    assert!(cut["mail"]["error"].as_str().unwrap().contains("may have gone"), "{cut}");
    assert_eq!(cut["mail"]["nextAt"], Value::Null);
    assert_eq!(mails().len(), 3);

    // The next day has no reading at all, and a run begun before its end is still writing at 01:00.
    let st = elasticpro_core::logdelay::store::Store::new(&dir.0);
    let run = elasticpro_core::logdelay::late_io::InFlight::begin(&st, late::ist_at(days(2), 0) - 5 * 60_000);
    let t2 = late::ist_at(days(2), 1);
    c.ldr_tick_at(t2).await;
    assert_eq!(reports(&c, &s).await["reports"].as_array().unwrap().len(), 3, "not final: not built");
    drop(run);
    // Final now: both processes tick the same due minute — one build, one mail.
    tokio::join!(c.ldr_tick_at(t2 + 60_000), c2.ldr_tick_at(t2 + 60_000));
    let l = reports(&c, &s).await;
    assert_eq!(l["reports"].as_array().unwrap().len(), 4, "one build of the period: {l}");
    assert_eq!(mails().len(), 4, "one mail");
    let none = readable(mails().last().unwrap());
    assert!(none.contains("No cluster was measured in this period"), "never 0 devices late: {none}");
    assert!(!none.contains("Devices late: 0"), "{none}");
    assert_eq!(l["reports"][0]["devicesLate"], json!(0));
    assert_eq!(l["reports"][0]["clustersMeasured"], json!(0));
    // 0.3.108: the list says so, so the page prints "not measured" in place of 0 late rows.
    assert_eq!(l["reports"][0]["nothingMeasured"], json!(true), "{l}");
    assert_eq!(l["reports"][1]["nothingMeasured"], json!(false), "{l}");

    // A restart between keeping a file and mailing it: the mail still pending goes on the next
    // minute, once.
    let newest = days(1).format("%Y-%m-%d").to_string();
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().iter_mut().find(|k| k["period"] == json!(newest)).unwrap();
    k["mail"] = json!({ "status": "pending", "attempts": 0, "nextAt": null, "at": null, "to": 1, "error": null });
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    for e in std::fs::read_dir(dir.join("logdelay-reports").join("mail")).unwrap().flatten() {
        if e.file_name().to_string_lossy().starts_with(&format!("datewise-{newest}.")) {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    let c3 = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    c3.ldr_tick_at(t2 + 2 * 60_000).await;
    c3.ldr_tick_at(t2 + 3 * 60_000).await;
    assert_eq!(mails().len(), 5, "the pending mail, once");

    // 0.3.108: the send-once marker cannot be written (its folder is a file here): nothing is
    // sent, the mail is pending with why and waits five minutes — not tried every minute.
    let mail_dir = dir.join("logdelay-reports").join("mail");
    let kept_dir = dir.join("logdelay-reports").join("mail.kept");
    std::fs::rename(&mail_dir, &kept_dir).unwrap();
    std::fs::write(&mail_dir, b"not a folder").unwrap();
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().iter_mut().find(|k| k["period"] == json!(newest)).unwrap();
    k["mail"] = json!({ "status": "pending", "attempts": 0, "nextAt": null, "at": null, "to": 1, "error": null });
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    let t3 = t2 + 4 * 60_000;
    let held = |l: &Value| l["reports"].as_array().unwrap().iter().find(|r| r["period"] == json!(newest)).cloned().unwrap();
    c.ldr_tick_at(t3).await;
    assert_eq!(mails().len(), 5, "nothing sent without its marker");
    let h = held(&reports(&c, &s).await);
    assert_eq!((h["mail"]["status"].clone(), h["mail"]["attempts"].clone(), h["mail"]["nextAt"].clone()), (json!("pending"), json!(0), json!(t3 + 5 * 60_000)), "{h}");
    assert!(h["mail"]["error"].as_str().unwrap().contains("send-once marker could not be written"), "{h}");
    c.ldr_tick_at(t3 + 60_000).await;
    assert_eq!(held(&reports(&c, &s).await)["mail"]["nextAt"], json!(t3 + 5 * 60_000), "not tried again before its wait");
    assert_eq!(h["mail"]["notTried"], json!(1), "{h}");
    // 0.3.109: still refused once its wait is over — nothing sent, and the wait doubles (10 min),
    // so a disk that keeps refusing does not make a failed run every five minutes for ever.
    c.ldr_tick_at(t3 + 5 * 60_000).await;
    assert_eq!(mails().len(), 5, "nothing sent without its marker");
    let h = held(&reports(&c, &s).await);
    assert_eq!((h["mail"]["status"].clone(), h["mail"]["attempts"].clone(), h["mail"]["nextAt"].clone(), h["mail"]["notTried"].clone()),
               (json!("pending"), json!(0), json!(t3 + 15 * 60_000), json!(2)), "{h}");
    std::fs::remove_file(&mail_dir).unwrap();
    std::fs::rename(&kept_dir, &mail_dir).unwrap();
    for e in std::fs::read_dir(&mail_dir).unwrap().flatten() {
        if e.file_name().to_string_lossy().starts_with(&format!("datewise-{newest}.")) {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    c.ldr_tick_at(t3 + 10 * 60_000).await;
    assert_eq!(mails().len(), 5, "not tried again before its longer wait");
    c.ldr_tick_at(t3 + 15 * 60_000).await;
    assert_eq!(mails().len(), 6, "its wait over, the marker written: sent, once");
    let h = held(&reports(&c, &s).await);
    assert_eq!((h["mail"]["status"].clone(), h["mail"]["error"].clone(), h["mail"]["notTried"].clone()), (json!("sent"), Value::Null, json!(0)), "{h}");

    // 0.3.109: a try left "sending" with no send-once marker (its marker could not be written and
    // the list could not take the try back then): it never began, so nothing was sent. The
    // 15-minute sweep gives it back as not tried — never "may have gone".
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().iter_mut().find(|k| k["period"] == json!(newest)).unwrap();
    k["mail"] = json!({ "status": "sending", "attempts": 2, "nextAt": null, "at": t3 - 3_600_000, "to": 1, "error": null });
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    let t4 = t3 + 15 * 60_000 + 30_000;
    c.ldr_tick_at(t4).await;
    assert_eq!(mails().len(), 6, "nothing sent by the sweep");
    let h = held(&reports(&c, &s).await);
    assert_eq!((h["mail"]["status"].clone(), h["mail"]["attempts"].clone(), h["mail"]["nextAt"].clone(), h["mail"]["notTried"].clone()),
               (json!("pending"), json!(1), json!(t4 + 5 * 60_000), json!(1)), "{h}");
    let why = h["mail"]["error"].as_str().unwrap();
    assert!(why.contains("never began") && why.contains("nothing was sent") && !why.contains("may have gone"), "{h}");

    // 0.3.107: the mailed schedule switched off since the build — a pending mail is not sent; it
    // is off, said why.
    let sc = c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "session": &s, "kind": "log_delay", "enabled": false, "to": ["noc@example.com"] })).await;
    assert_eq!(sc["ok"], json!(true), "{sc}");
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().iter_mut().find(|k| k["period"] == json!(newest)).unwrap();
    k["mail"] = json!({ "status": "pending", "attempts": 1, "nextAt": null, "at": null, "to": 1, "error": null });
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    c.ldr_tick_at(t2 + 20 * 60_000).await;
    assert_eq!(mails().len(), 6, "not sent with its schedule off");
    let l = reports(&c, &s).await;
    let off = l["reports"].as_array().unwrap().iter().find(|r| r["period"] == json!(newest)).cloned().unwrap();
    assert_eq!(off["mail"]["status"], json!("off"), "{off}");
    assert!(off["mail"]["error"].as_str().unwrap().contains("switched off"), "{off}");

    // 0.3.109: a report built over a cluster not in the cluster list now (gone from the config, or a
    // Zabbix list that could not be read) names it, so its rows are not read against a Date-wise
    // page that cannot show that cluster. The clusters listed are not named.
    assert!(l["reports"].as_array().unwrap().iter().all(|r| r["notListed"] == json!([])), "{l}");
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().iter_mut().find(|k| k["period"] == json!(newest)).unwrap();
    k["clusters"].as_array_mut().unwrap().push(json!("zbx-gone"));
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    let l = reports(&c, &s).await;
    let r = l["reports"].as_array().unwrap().iter().find(|r| r["period"] == json!(newest)).cloned().unwrap();
    assert_eq!(r["notListed"], json!(["zbx-gone"]), "{r}");
}

/// A reports list that cannot be read stops every write; it is rebuilt only by an admin, on purpose.
#[tokio::test]
async fn an_unreadable_reports_list_stops_the_schedule_until_an_admin_rebuilds_it() {
    let dir = TempDir::new("ldr-index");
    let srv = TestServer::with(|_| (200, r#"{"cluster_name":"t","status":"green"}"#.into())).await;
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let s = admin(&c).await;
    let operator = account(&c, &s, "ollie", "operator").await;
    let p = c.handle(json!({ "type": "PRIME", "session": &s, "readOnly": true, "clusters": [{ "id": "prod", "name": "Production", "url": srv.url() }] })).await;
    assert_eq!(p["ok"], json!(true), "{p}");
    let d = late::ist_date(elasticpro_core::delay_sink::now_ms()) - chrono::Duration::days(3);
    let key = d.format("%Y-%m-%d").to_string();
    let built = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &operator, "report": "datewise", "day": &key })).await;
    assert_eq!(built["ok"], json!(true), "{built}");
    let ip = dir.join("logdelay-reports").join("index.json");
    std::fs::write(&ip, b"{ half a file").unwrap();

    let l = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": &s })).await;
    assert_eq!(l["kind"], json!("index_unreadable"), "{l}");
    assert!(l["message"].as_str().unwrap().contains("could not be read"), "{l}");
    let day = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &s, "day": &key })).await;
    assert_eq!(day["ok"], json!(true), "the figures still read");
    assert!(day["indexError"].as_str().unwrap().contains("could not be read"));
    let again = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &operator, "report": "datewise", "day": &key })).await;
    assert_eq!(again["ok"], json!(false), "nothing kept over a list that cannot be read: {again}");
    c.ldr_tick_at(late::ist_at(d + chrono::Duration::days(5), 1)).await;
    assert_eq!(std::fs::read(&ip).unwrap(), b"{ half a file", "left as it is");

    let refused = c.handle(json!({ "type": "LOGDELAY_REPORT_REINDEX", "session": &operator })).await;
    assert_eq!(refused["kind"], json!("forbidden"), "{refused}");
    let re = c.handle(json!({ "type": "LOGDELAY_REPORT_REINDEX", "session": &s })).await;
    assert_eq!(re["ok"], json!(true), "{re}");
    assert_eq!(re["found"], json!(1));
    let l = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": &s })).await;
    assert_eq!(l["reports"][0]["rebuilt"], json!(true), "{l}");
    assert_eq!(l["reports"][0]["devicesLate"], Value::Null, "not known from a file's name: never 0");
    let twice = c.handle(json!({ "type": "LOGDELAY_REPORT_REINDEX", "session": &s })).await;
    assert_eq!(twice["kind"], json!("bad_request"), "a list that reads is not rebuilt by accident: {twice}");
}
