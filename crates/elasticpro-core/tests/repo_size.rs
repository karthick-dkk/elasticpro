//! The snapshot size measurement (`repo_size.rs`, `bridge/repo_size_api.rs`; docs/JOBS.md
//! `repo.size`) through the message API, against a fake cluster with one repository:
//!
//!   * a run asks only finished snapshots, at most the cap, and never one already measured;
//!     a snapshot still running is neither asked nor kept; one gone from the listing is pruned;
//!   * the file keeps incremental and total bytes per snapshot and the run's counts;
//!   * a person's Measure is once a minute per cluster; a cluster the caller does not see is refused;
//!   * the timer runs a cluster every 5 days at its place, and not at all while the cluster's
//!     Snapshots switch is off (one skipped run), outside its heavy-job hours, or while the job is
//!     paused.

mod support;

use elasticpro_core::auth::{Caller, Edition, Role};
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use support::{TempDir, TestServer};

/// The listing the fake cluster answers: (id, status, start epoch s).
type Listing = Arc<Mutex<Vec<(&'static str, &'static str, i64)>>>;

async fn cluster(listing: Listing) -> TestServer {
    TestServer::with(move |hit| {
        let path = hit.path.as_str();
        if path.starts_with("/_snapshot?") {
            return (200, json!({ "nightly": { "type": "fs", "settings": { "location": "/mnt/backup/es" } } }).to_string());
        }
        if path.starts_with("/_cat/snapshots/nightly") {
            let rows: Vec<Value> = listing.lock().unwrap().iter()
                .map(|(id, st, s)| json!({ "id": id, "status": st, "start_epoch": s.to_string() })).collect();
            return (200, Value::Array(rows).to_string());
        }
        if let Some(rest) = path.strip_prefix("/_snapshot/nightly/") {
            let snap = rest.trim_end_matches("/_status");
            let n = snap.trim_start_matches('s').parse::<u64>().unwrap_or(1);
            return (200, json!({ "snapshots": [{ "snapshot": snap, "stats": {
                "incremental": { "size_in_bytes": n * 10 }, "total": { "size_in_bytes": n * 100 } } }] }).to_string());
        }
        (200, json!({ "status": "green" }).to_string())
    }).await
}

fn status_hits(es: &TestServer) -> Vec<String> {
    es.hits().into_iter().filter(|h| h.path.ends_with("/_status")).map(|h| h.path).collect()
}

async fn wait_idle(c: &Arc<Core>, id: &str) -> Value {
    for _ in 0..400 {
        let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": id })).await;
        if g["running"] == json!(false) && !g["measuredAt"].is_null() {
            return g;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the measurement of {id} did not end");
}

async fn runs(c: &Arc<Core>) -> Vec<Value> {
    let l = c.handle(json!({ "type": "JOBS_LIST", "jobId": "repo.size", "limit": 200 })).await;
    l["runs"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_run_measures_finished_snapshots_up_to_the_cap_never_twice_and_prunes_what_is_gone() {
    let listing: Listing = Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1_700_000_000), ("s2", "SUCCESS", 1_700_086_400),
                                                     ("s3", "PARTIAL", 1_700_172_800), ("s9", "IN_PROGRESS", 1_700_259_200)]));
    let es = cluster(listing.clone()).await;
    let dir = TempDir::new("repo-size-run");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    assert_eq!(c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await["ok"], true);
    c.repo_size_tune(2, 0);

    // Never measured: the file is empty, said so — not 0.
    let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await;
    assert_eq!((g["ok"].clone(), g["measuredAt"].clone(), g["everyDays"].clone()), (json!(true), Value::Null, json!(5)), "{g}");

    // A person's Measure: two of the three finished snapshots (the cap), newest first.
    let r = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await;
    assert_eq!(r["started"], json!(true), "{r}");
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"], json!({ "of": 3, "counted": 2, "failed": 0, "more": 1, "inProgress": 1 }), "{g}");
    let snaps = &g["repos"]["nightly"]["snapshots"];
    assert_eq!((snaps["s3"]["incremental"].clone(), snaps["s3"]["total"].clone()), (json!(30), json!(300)), "{g}");
    assert!(snaps["s1"]["incremental"].is_null(), "left for the next run: {g}");
    assert!(snaps.get("s9").is_none(), "a running snapshot is not kept");
    assert_eq!(g["repos"]["nightly"]["where"], json!("/mnt/backup/es"));
    assert_eq!(g["lastRun"]["stopped"], json!("at most 2 snapshots are measured a run"), "{g}");
    let asked = status_hits(&es);
    assert_eq!(asked, vec!["/_snapshot/nightly/s3/_status", "/_snapshot/nightly/s2/_status"], "the running one is never asked");
    assert!(es.hits().iter().all(|h| h.method == "GET"), "reads only");
    assert!(es.hits().iter().all(|h| h.header("x-opaque-id").is_none_or(|o| o.contains("repo-size"))));

    // Once a minute per cluster.
    let again = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await;
    assert_eq!(again["kind"], json!("rate_limited"), "{again}");

    // The job's Run now goes on where it stopped: only s1 is asked.
    let j = c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["prod"] })).await;
    assert_eq!(j["started"], json!(["prod"]), "{j}");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(3), "{g}");
    assert_eq!(status_hits(&es).len(), 3, "a measured snapshot is never asked again");

    // s1 deleted, s9 finished: s1 pruned, only s9 asked.
    *listing.lock().unwrap() = vec![("s2", "SUCCESS", 1_700_086_400), ("s3", "PARTIAL", 1_700_172_800), ("s9", "SUCCESS", 1_700_259_200)];
    c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["prod"] })).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let g = wait_idle(&c, "prod").await;
    let snaps = g["repos"]["nightly"]["snapshots"].as_object().unwrap();
    assert_eq!(snaps.keys().cloned().collect::<Vec<_>>(), vec!["s2", "s3", "s9"], "{g}");
    assert_eq!(g["counts"], json!({ "of": 3, "counted": 3, "failed": 0, "more": 0, "inProgress": 0 }));
    assert_eq!(status_hits(&es).last().map(String::as_str), Some("/_snapshot/nightly/s9/_status"));
    assert_eq!(status_hits(&es).len(), 4);

    // The run log: completed parts, with the counts said.
    let rs = runs(&c).await;
    assert!(rs.iter().any(|r| r["status"] == "completed" && r["note"].as_str().is_some_and(|n| n.contains("3 of 3 snapshots measured"))), "{rs:?}");

    // On disk, per cluster.
    let file: Value = serde_json::from_slice(&std::fs::read(dir.join("repo-size").join("prod.json")).unwrap()).unwrap();
    assert_eq!(file["repos"]["nightly"]["snapshots"]["s9"]["total"], json!(900));
}

#[tokio::test]
async fn a_cluster_the_caller_does_not_see_is_refused() {
    let es = cluster(Arc::new(Mutex::new(vec![]))).await;
    let dir = TempDir::new("repo-size-scope");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let root = Caller { name: "root".into(), role: Role::Admin, must_change: false, scope: None, play: None };
    let r = c.handle_as(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] }), Some(root)).await;
    assert_eq!(r["ok"], true, "{r}");
    let user = Caller { name: "uma".into(), role: Role::User, must_change: false, scope: None, play: None };
    let guest = Caller { name: "gus".into(), role: Role::Guest, must_change: false, scope: None, play: None };
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" }), Some(user.clone())).await["ok"], json!(true));
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "ghost" }), Some(user.clone())).await["kind"], json!("forbidden"));
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_RUN", "clusterId": "ghost" }), Some(user)).await["kind"], json!("forbidden"));
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" }), Some(guest)).await["kind"], json!("forbidden"));
    assert!(es.hits().iter().all(|h| !h.path.contains("_snapshot")), "nothing asked");
}

#[tokio::test]
async fn the_timer_runs_every_five_days_and_obeys_the_switch_the_hours_and_the_pause() {
    let listing: Listing = Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1_700_000_000)]));
    let (on, off, night) = (cluster(listing.clone()).await, cluster(listing.clone()).await, cluster(listing).await);
    let dir = TempDir::new("repo-size-timer");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "on", "url": on.url() },
        { "id": "off", "url": off.url(), "collection": { "snapshots": false } },
        { "id": "night", "url": night.url(), "collection": { "heavyHours": { "from": 22, "to": 6 } } } ] })).await;
    assert_eq!(p["ok"], true, "{p}");
    c.repo_size_tune(10, 0);
    let today = chrono::Local::now().date_naive();
    let at = |d: chrono::NaiveDate, t: &str| chrono::NaiveDateTime::parse_from_str(&format!("{d} {t}"), "%Y-%m-%d %H:%M").unwrap();
    let snap_hits = |s: &TestServer| s.hits().iter().filter(|h| h.path.contains("snapshot")).count();

    // Paused: nothing.
    assert_eq!(c.handle(json!({ "type": "JOB_PAUSE", "jobId": "repo.size" })).await["ok"], json!(true));
    assert!(c.repo_size_tick_at(at(today, "12:00")).await.is_empty());
    assert_eq!(c.handle(json!({ "type": "JOB_RESUME", "jobId": "repo.size" })).await["ok"], json!(true));

    // Before every place in 02:00–04:00: nothing.
    assert!(c.repo_size_tick_at(at(today, "01:59")).await.is_empty());
    // 12:00: the cluster that is on runs; the switched-off one is skipped (one run a day); the
    // night one waits for its hours.
    assert_eq!(c.repo_size_tick_at(at(today, "12:00")).await, vec!["on".to_string()]);
    assert!(c.repo_size_tick_at(at(today, "12:01")).await.is_empty(), "one run, not one a tick");
    wait_idle(&c, "on").await;
    assert_eq!(snap_hits(&off), 0, "switched off: never asked");
    assert_eq!(snap_hits(&night), 0, "outside its heavy-job hours: never asked");
    let rs = runs(&c).await;
    let off_runs: Vec<&Value> = rs.iter().filter(|r| r["clusters"] == json!(["off"])).collect();
    assert_eq!(off_runs.len(), 1, "{rs:?}");
    assert_eq!(off_runs[0]["status"], "skipped");
    assert!(off_runs[0]["error"].as_str().unwrap_or("").contains("snapshots switched off for this cluster"), "{}", off_runs[0]);
    assert!(rs.iter().any(|r| r["clusters"] == json!(["night"]) && r["status"] == "deferred"
        && r["error"].as_str().unwrap_or("").contains("heavy jobs only 22:00–06:00")), "{rs:?}");
    // A person's Measure is held by the switch too.
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "off" })).await["kind"], json!("switched_off"));

    // 23:00: the night cluster's window is open; it runs. The one measured today is not due.
    assert_eq!(c.repo_size_tick_at(at(today, "23:00")).await, vec!["night".to_string()]);
    wait_idle(&c, "night").await;
    // Four days on: not due; five days on, at its place: due again.
    let n0 = snap_hits(&on);
    assert!(c.repo_size_tick_at(at(today + chrono::Duration::days(4), "23:00")).await.iter().all(|id| id != "on"));
    let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "on" })).await;
    assert_eq!(g["lastScheduledDay"], json!(today.format("%Y-%m-%d").to_string()), "{g}");
    assert!(c.repo_size_tick_at(at(today + chrono::Duration::days(5), "12:00")).await.contains(&"on".to_string()));
    wait_idle(&c, "on").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let g = wait_idle(&c, "on").await;
    assert!(snap_hits(&on) > n0, "listed again");
    assert_eq!(on.hits().iter().filter(|h| h.path.ends_with("/_status")).count(), 1, "the measured snapshot is not asked again");
    assert_eq!(g["counts"]["counted"], json!(1));
}
