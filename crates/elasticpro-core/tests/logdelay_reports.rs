//! Log Delay › Reports (0.3.106, docs/LOGDELAY.md "Reports") through the message API: who may
//! read and build, the rows are only the late ones with their average and raw minutes, a cluster
//! with no reading is listed apart and never counted as zero late, the export's cluster filter,
//! and a file no longer kept gets no download.

mod support;

use base64::Engine as _;
use elasticpro_core::auth::Edition;
use elasticpro_core::logdelay::late;
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::Arc;
use support::{TempDir, TestServer};

const PASSWORD: &str = "correct-horse-battery";

async fn admin(c: &Arc<Core>) -> String {
    let res = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": elasticpro_core::auth::DEFAULT_PASSWORD })).await;
    let s = res["session"].as_str().expect("a session").to_string();
    let ch = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": &s, "name": "Admin", "password": PASSWORD })).await;
    assert_eq!(ch["ok"], json!(true), "{ch}");
    s
}

async fn account(c: &Arc<Core>, admin: &str, name: &str, role: &str) -> String {
    let a = c.handle(json!({ "type": "USER_ADD", "session": admin, "name": name, "password": PASSWORD, "role": role })).await;
    assert_eq!(a["ok"], json!(true), "{a}");
    let l = c.handle(json!({ "type": "LOGIN", "name": name, "password": PASSWORD })).await;
    l["session"].as_str().expect("a session").to_string()
}

fn line(at: i64, dev: &str, state: &str, raw: f64, ty: &str, extras: Value) -> String {
    json!({ "measured_at": at, "device": dev, "state": state, "raw_gap_minutes": raw, "event_time": at - (raw * 60_000.0) as i64,
            "log_type": ty, "extras": extras, "report_fields": true, "types": null }).to_string()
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
    // it), pci-app in another zone at raw 330.059, ok-1 on time all day.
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
    ];
    for (i, l) in lines.iter().enumerate() {
        let ms = at(i as u32 + 1);
        let f = dir.join("logdelay").join("prod").join("m").join(format!("{}.ndjson", elasticpro_core::logdelay::time::local_day_key(ms)));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        use std::io::Write as _;
        let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(&f).unwrap();
        writeln!(fh, "{l}").unwrap();
    }
    let key = day.format("%Y-%m-%d").to_string();

    // A guest reads none of it; a user reads the day.
    let g = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &guest, "day": &key })).await;
    assert_eq!(g["kind"], json!("forbidden"), "{g}");
    let r = c.handle(json!({ "type": "LOGDELAY_REPORT_DAY", "session": &user, "day": late::dmy(day) })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let rows = r["rows"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|x| x["srcHostname"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["pci-app", "fw"], "only the late, longest first: {r}");
    assert_eq!(rows[0]["delayMin"], json!(330.059), "raw minutes, never corrected");
    assert_eq!(rows[1]["delayMin"], json!(45.0), "the average of the late readings alone");
    assert_eq!(rows[1]["company"], json!("Acme"));
    assert_eq!(rows[1]["date"], json!(late::dmy(day)));
    assert_eq!(r["tiles"]["devicesLate"], json!(2));
    assert_eq!(r["tiles"]["devicesMeasured"], json!(3));
    // The cluster with no reading: listed apart, with what is known, never as zero late.
    let nm = r["notMeasured"].as_array().unwrap();
    assert_eq!(nm.len(), 1, "{r}");
    assert_eq!(nm[0]["cluster"], json!("idle"));
    assert!(nm[0]["reason"].as_str().unwrap().contains("not armed"), "{}", nm[0]);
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
    let prod = t["series"]["clusters"].as_array().unwrap().iter().find(|x| x["id"] == "prod").cloned();
    let bad = c.handle(json!({ "type": "LOGDELAY_TREND", "session": &user, "step": "3h" })).await;
    assert_eq!(bad["kind"], json!("bad_request"));
    if let Some(prod) = prod {
        let i = t["series"]["points"].as_array().unwrap().iter().position(|p| p["label"] == json!(late::short_day(day))).unwrap();
        assert_eq!(prod["values"][i], json!({ "late": 2, "measured": 3, "pct": 66.7 }), "{prod}");
    }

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
}
