//! The snapshot size measurement (`repo_size.rs`, `bridge/repo_size_api.rs`; docs/JOBS.md
//! `repo.size`) through the message API, against a fake cluster with one repository:
//!
//!   * nothing measures on a timer: a run is a person's Measure (REPO_SIZE_RUN) or Run now;
//!   * a run asks only finished snapshots, at most the cap, and never one already measured;
//!     a snapshot still running is neither asked nor kept; one gone from the listing is pruned;
//!   * the file keeps incremental and total bytes per snapshot, the figure worked out at the
//!     run's end with when and by whom; the per-shard sizes are kept apart and never sent;
//!   * a person's Measure is once a minute per cluster; a cluster the caller does not see is
//!     refused; the Snapshots switch and the heavy-job hours refuse it;
//!   * a queued run asks every gate again once it is its turn; a run stops at the emergency stop,
//!     busy, a 429, the time limit, its heavy hours closing, or three failures in a row, keeping
//!     what it measured, and the next Measure goes on; an unreachable cluster is refused;
//!   * a snapshot taken again under its name is measured again, a cluster at another address
//!     starts afresh, and a file that cannot be read is never replaced.

mod support;

use elasticpro_core::auth::{Caller, Edition, Role};
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use support::{GaugedServer, TempDir, TestServer};

/// The listing the fake cluster answers: (id, status, start epoch s).
type Listing = Arc<Mutex<Vec<(&'static str, &'static str, i64)>>>;

/// A snapshot's (incremental, total), as a repository grows: s1 writes 100 bytes, each later one
/// 10 more and still uses everything before it (so the kept snapshots s1..sN use 100 + 10·(N−1)).
/// s9 is the one after s3.
fn sizes(snap: &str) -> (u64, u64) {
    match snap {
        "s9" => (10, 130),
        _ => match snap.trim_start_matches('s').parse::<u64>().unwrap_or(1) {
            1 => (100, 100),
            n => (10, 100 + 10 * (n - 1)),
        },
    }
}

/// A `_status` answer: the snapshot's sizes, and index `logs` shard 0 the same; shard 1 failed in
/// s3 when `s3_partial` (the PARTIAL one), else empty.
fn status_answer(snap: &str, s3_partial: bool) -> Value {
    let (inc, tot) = sizes(snap);
    let shard = |inc: u64, tot: u64, stage: &str| json!({ "stage": stage, "stats": {
        "incremental": { "size_in_bytes": inc }, "total": { "size_in_bytes": tot } } });
    let second = if s3_partial && snap == "s3" { shard(7, 70, "FAILURE") } else { shard(0, 0, "DONE") };
    json!({ "snapshots": [{ "snapshot": snap, "stats": {
        "incremental": { "size_in_bytes": inc }, "total": { "size_in_bytes": tot } },
        "indices": { "logs": { "shards": { "0": shard(inc, tot, "DONE"), "1": second } } } }] })
}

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
            return (200, status_answer(rest.trim_end_matches("/_status"), true).to_string());
        }
        (200, json!({ "status": "green" }).to_string())
    }).await
}

fn status_hits(es: &TestServer) -> Vec<String> {
    es.hits().into_iter().filter(|h| h.path.ends_with("/_status")).map(|h| h.path).collect()
}

/// The cluster's run has ended (neither queued nor measuring); its file as REPO_SIZE_GET says it.
/// The cluster is taken in the same call that starts a run, so this never returns before one.
async fn wait_idle(c: &Arc<Core>, id: &str) -> Value {
    for _ in 0..800 {
        let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": id, "statusOnly": true })).await;
        assert_eq!(g["ok"], json!(true), "{g}");
        if g["running"] == json!(false) && g["queued"] == json!(false) {
            return c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": id })).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the measurement of {id} did not end");
}

async fn wait_until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..800 {
        if f() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// The last run record of `repo.size` for `id`.
async fn last_run(c: &Arc<Core>, id: &str) -> Value {
    runs(c).await.into_iter().find(|r| r["clusters"] == json!([id])).unwrap_or(Value::Null)
}

fn at(d: chrono::NaiveDate, t: &str) -> chrono::NaiveDateTime {
    chrono::NaiveDateTime::parse_from_str(&format!("{d} {t}"), "%Y-%m-%d %H:%M").unwrap()
}

/// The job's Run now for one cluster; the cluster is taken before it answers.
async fn run_now(c: &Arc<Core>, id: &str) {
    let j = c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": [id] })).await;
    assert_eq!(j["started"], json!([id]), "{j}");
}

/// A person, by name (an administrator: Retry and the job settings are theirs).
fn person(name: &str) -> Caller {
    Caller { name: name.into(), role: Role::Admin, must_change: false, scope: None, play: None }
}

/// How a fake cluster answers, changed while a test runs.
#[derive(Clone, Default)]
struct Mode {
    /// The `_status` answer's HTTP status (0: a size).
    status: u16,
    /// Held this long before answering a `_status`.
    status_delay: u64,
    /// The listing answers a body that is not a list.
    bad_listing: bool,
}
type Shared = Arc<Mutex<Mode>>;

/// One repository `nightly` with `listing`, answering as `mode` says. `/_cat/indices/x` answers
/// 429 (a person's request that makes the cluster busy).
async fn fake(listing: Listing, mode: Shared) -> GaugedServer {
    GaugedServer::start(move |hit| {
        let m = mode.lock().unwrap().clone();
        let path = hit.path.as_str();
        if path.starts_with("/_cat/indices/x") {
            return (429, json!({ "error": "too many requests" }).to_string(), 0);
        }
        if path.starts_with("/_snapshot?") {
            return (200, json!({ "nightly": { "type": "fs", "settings": { "location": "/mnt/backup/es" } } }).to_string(), 0);
        }
        if path.starts_with("/_cat/snapshots/nightly") {
            if m.bad_listing {
                return (200, json!({ "not": "a list" }).to_string(), 0);
            }
            let rows: Vec<Value> = listing.lock().unwrap().iter()
                .map(|(id, st, s)| json!({ "id": id, "status": st, "start_epoch": s.to_string() })).collect();
            return (200, Value::Array(rows).to_string(), 0);
        }
        if let Some(rest) = path.strip_prefix("/_snapshot/nightly/") {
            if m.status != 0 {
                return (m.status, json!({ "error": "no" }).to_string(), m.status_delay);
            }
            return (200, status_answer(rest.trim_end_matches("/_status"), false).to_string(), m.status_delay);
        }
        (200, json!({ "cluster_name": "x", "status": "green", "version": { "number": "8.15.0" } }).to_string(), 0)
    }).await
}

fn six() -> Listing {
    Arc::new(Mutex::new((1..=6).map(|i| (["s1", "s2", "s3", "s4", "s5", "s6"][i - 1], "SUCCESS", 1_700_000_000 + i as i64 * 86_400)).collect()))
}

fn asked(es: &GaugedServer) -> usize {
    es.hits().iter().filter(|h| h.path.ends_with("/_status")).count()
}

/// The measurement's own requests (the poller's are not): the listing with its three columns, and `_status`.
fn ours(es: &GaugedServer) -> usize {
    es.hits().iter().filter(|h| h.path.ends_with("/_status") || h.path.contains("h=id,status,start_epoch")).count()
}

async fn portable(dir: &TempDir, clusters: Value) -> Arc<Core> {
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": clusters })).await;
    assert_eq!(p["ok"], true, "{p}");
    c
}

async fn runs(c: &Arc<Core>) -> Vec<Value> {
    let l = c.handle(json!({ "type": "JOBS_LIST", "jobId": "repo.size", "limit": 200 })).await;
    l["runs"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_run_measures_finished_snapshots_up_to_the_cap_never_twice_and_keeps_the_figure() {
    let listing: Listing = Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1_700_000_000), ("s2", "SUCCESS", 1_700_086_400),
                                                     ("s3", "PARTIAL", 1_700_172_800), ("s9", "IN_PROGRESS", 1_700_259_200)]));
    let es = cluster(listing.clone()).await;
    let dir = TempDir::new("repo-size-run");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    assert_eq!(c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await["ok"], true);
    c.repo_size_tune(2, 0);

    // Never measured: no figure, said so — not 0.
    let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await;
    assert_eq!((g["ok"].clone(), g["measuredAt"].clone(), g["size"].clone()), (json!(true), Value::Null, Value::Null), "{g}");
    assert!(g.get("everyDays").is_none() && g.get("nextDueAt").is_none(), "no timer, no next run: {g}");

    // A person's Measure: two of the three finished snapshots (the cap), newest first.
    let r = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await;
    assert_eq!(r["started"], json!(true), "{r}");
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"], json!({ "of": 3, "counted": 2, "failed": 0, "more": 1, "inProgress": 1 }), "{g}");
    let snaps = &g["repos"]["nightly"]["snapshots"];
    assert_eq!((snaps["s3"]["incremental"].clone(), snaps["s3"]["total"].clone()), (json!(10), json!(120)), "{g}");
    // Per shard as well, kept apart: the page is never sent them. s3's failed shard is counted.
    assert_eq!((snaps["s3"]["perShard"].clone(), snaps["s3"]["unfinished"].clone(), snaps["s2"]["perShard"].clone()), (json!(true), json!(1), json!(true)), "{g}");
    assert!(!g.to_string().contains("logs#"), "no per-shard size in REPO_SIZE_GET: {g}");
    let book = dir.join("repo-size").join("shards").join("prod.json");
    assert!(std::fs::read_to_string(&book).unwrap().contains("logs#0"), "the per-shard file");
    assert!(snaps["s1"]["incremental"].is_null(), "left for the next run: {g}");
    assert!(snaps.get("s9").is_none(), "a running snapshot is not kept");
    assert_eq!(g["repos"]["nightly"]["where"], json!("/mnt/backup/es"));
    assert_eq!(g["lastRun"]["stopped"], json!("at most 2 snapshots are measured a run"), "{g}");
    // The figure, worked out by the core: "at least" while s1 is not measured, and when and by whom.
    let size = &g["size"];
    assert_eq!((size["def"].clone(), size["bytes"].clone(), size["by"].clone()), (json!(4), Value::Null, json!("local")), "{g}");
    assert!(size["atLeast"].is_u64() && size["at"].as_i64().unwrap_or(0) > 0, "{size}");
    assert!(size["why"].to_string().contains("2 of 3 snapshots measured"), "{size}");
    assert_eq!(size["again"], json!(true));
    let asked = status_hits(&es);
    assert_eq!(asked, vec!["/_snapshot/nightly/s3/_status", "/_snapshot/nightly/s2/_status"], "the running one is never asked");
    assert!(es.hits().iter().all(|h| h.method == "GET"), "reads only");
    assert!(es.hits().iter().all(|h| h.header("x-opaque-id").is_none_or(|o| o.contains("repo-size"))));

    // Once a minute per cluster.
    let again = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await;
    assert_eq!(again["kind"], json!("rate_limited"), "{again}");

    // The job's Run now goes on where it stopped: only s1 is asked. Every snapshot measured: the
    // figure is the kept snapshots' 120 bytes — "at least" only for s3's shard that did not finish.
    // Kept as the figure of the person who pressed Run now.
    let j = c.handle_as(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["prod"] }), Some(person("bob"))).await;
    assert_eq!(j["started"], json!(["prod"]), "{j}");
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["size"]["by"], json!("bob"), "{g}");
    assert_eq!(g["counts"]["counted"], json!(3), "{g}");
    assert_eq!(status_hits(&es).len(), 3, "a measured snapshot is never asked again");
    assert_eq!((g["size"]["atLeast"].clone(), g["size"]["repos"]["nightly"]["perShard"].clone()), (json!(120), json!(true)), "{g}");
    assert_eq!(g["size"]["why"], json!(["1 snapshot with a shard that did not finish (s3): what it wrote is not in the statistics"]), "{g}");

    // s1 deleted, s9 finished: s1 pruned, only s9 asked.
    *listing.lock().unwrap() = vec![("s2", "SUCCESS", 1_700_086_400), ("s3", "PARTIAL", 1_700_172_800), ("s9", "SUCCESS", 1_700_259_200)];
    run_now(&c, "prod").await;
    let g = wait_idle(&c, "prod").await;
    let snaps = g["repos"]["nightly"]["snapshots"].as_object().unwrap();
    assert_eq!(snaps.keys().cloned().collect::<Vec<_>>(), vec!["s2", "s3", "s9"], "{g}");
    assert_eq!(g["counts"], json!({ "of": 3, "counted": 3, "failed": 0, "more": 0, "inProgress": 0 }));
    assert_eq!(status_hits(&es).last().map(String::as_str), Some("/_snapshot/nightly/s9/_status"));
    assert_eq!(status_hits(&es).len(), 4);
    assert_eq!(g["size"]["atLeast"], json!(130), "{g}");

    // The run log: completed parts, with the counts said.
    let rs = runs(&c).await;
    assert!(rs.iter().any(|r| r["status"] == "completed" && r["note"].as_str().is_some_and(|n| n.contains("3 of 3 snapshots measured"))), "{rs:?}");

    // On disk, per cluster.
    let path = dir.join("repo-size").join("prod.json");
    let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["repos"]["nightly"]["snapshots"]["s9"]["total"], json!(130));
    assert!(!std::fs::read_to_string(&book).unwrap().contains("s1"), "a pruned snapshot's per-shard sizes go");

    // The per-shard file lost: each snapshot is asked once more, for them (two a run here, the
    // cap), and then never again; the figure stays meanwhile, from the snapshot totals.
    std::fs::remove_file(&book).unwrap();
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await["size"]["atLeast"], json!(130));
    run_now(&c, "prod").await;
    let g = wait_idle(&c, "prod").await;
    assert_eq!(status_hits(&es).len(), 6, "{g}");
    assert_eq!(g["size"]["atLeast"], json!(130), "{g}");
    assert!(g["size"]["why"].to_string().contains("not yet measured per shard"), "{g}");
    run_now(&c, "prod").await;
    let g = wait_idle(&c, "prod").await;
    assert_eq!(status_hits(&es).len(), 7, "{g}");
    assert_eq!(g["size"]["atLeast"], json!(130), "{g}");
    assert_eq!(g["size"]["repos"]["nightly"]["perShard"], json!(true), "{g}");
    run_now(&c, "prod").await;
    wait_idle(&c, "prod").await;
    assert_eq!(status_hits(&es).len(), 7, "complete: not asked again");

    // A poll for whether a run is going does not read the file: it answers when the file cannot be read.
    std::fs::write(&path, b"{ not json").unwrap();
    let s = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod", "statusOnly": true })).await;
    assert_eq!((s["ok"].clone(), s["running"].clone()), (json!(true), json!(false)), "{s}");
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await["kind"], json!("unreadable"));
}

#[tokio::test]
async fn a_cluster_the_caller_does_not_see_is_refused() {
    let (mine, theirs) = (cluster(Arc::new(Mutex::new(vec![]))).await, cluster(Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1)]))).await);
    let dir = TempDir::new("repo-size-scope");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let root = Caller { name: "root".into(), role: Role::Admin, must_change: false, scope: None, play: None };
    let r = c.handle_as(json!({ "type": "PRIME", "readOnly": true, "persist": false, "clusters": [
        { "id": "prod", "url": mine.url(), "zabbixGroups": ["Team A"] },
        { "id": "other", "url": theirs.url(), "zabbixGroups": ["Team B"] } ] }), Some(root)).await;
    assert_eq!(r["ok"], true, "{r}");
    // A limited user: Team A's clusters only. "other" is a real cluster, just not theirs.
    let user = Caller { name: "uma".into(), role: Role::User, must_change: false, scope: Some(vec!["Team A".into()]), play: None };
    let guest = Caller { name: "gus".into(), role: Role::Guest, must_change: false, scope: None, play: None };
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" }), Some(user.clone())).await["ok"], json!(true));
    for t in ["REPO_SIZE_GET", "REPO_SIZE_RUN"] {
        let r = c.handle_as(json!({ "type": t, "clusterId": "other" }), Some(user.clone())).await;
        assert_eq!(r["kind"], json!("forbidden"), "{t}: {r}");
    }
    let r = c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "other", "statusOnly": true }), Some(user.clone())).await;
    assert_eq!(r["kind"], json!("forbidden"), "the light form too: {r}");
    // The job's Run now, for every cluster the caller sees: theirs only.
    let j = c.handle_as(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["other"] }), Some(user.clone())).await;
    assert!(j["started"].as_array().is_none_or(|a| a.is_empty()), "{j}");
    assert_eq!(c.handle_as(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" }), Some(guest)).await["kind"], json!("forbidden"));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(theirs.hits().iter().all(|h| !h.path.contains("_snapshot")), "nothing asked of the cluster they cannot see");
}

/// Nothing measures by itself: the job is a person's, has no next run and cannot be paused;
/// a person's Measure is refused while the cluster's Snapshots switch is off or outside its
/// heavy-job hours, and runs when they are open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_measures_on_a_timer_and_a_persons_measure_obeys_the_switch_and_the_hours() {
    let listing: Listing = Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1_700_000_000)]));
    let (off, night) = (cluster(listing.clone()).await, cluster(listing).await);
    let dir = TempDir::new("repo-size-manual");
    let c = portable(&dir, json!([
        { "id": "off", "url": off.url(), "collection": { "snapshots": false } },
        { "id": "night", "url": night.url(), "collection": { "heavyHours": { "from": 22, "to": 6 } } } ])).await;
    c.repo_size_tune(10, 0);
    let list = c.handle(json!({ "type": "JOBS_LIST", "jobId": "repo.size" })).await;
    let job = list["jobs"].as_array().and_then(|a| a.iter().find(|j| j["id"] == "repo.size")).cloned().unwrap_or(Value::Null);
    assert_eq!((job["kind"].clone(), job["nextRun"].clone(), job["pausable"].clone()), (json!("manual"), json!("on_request"), json!(false)), "{list}");
    assert_ne!(c.handle(json!({ "type": "JOB_PAUSE", "jobId": "repo.size" })).await["ok"], json!(true), "nothing to pause");
    let today = chrono::Local::now().date_naive();

    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "off" })).await["kind"], json!("switched_off"));
    c.repo_size_clock_for_tests(Some(at(today, "12:00")));
    let r = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "night" })).await;
    assert_eq!(r["kind"], json!("not_now"), "{r}");
    assert!(r["message"].as_str().unwrap_or("").contains("heavy jobs only 22:00–06:00"), "{r}");
    c.repo_size_clock_for_tests(Some(at(today, "23:00")));
    run_now(&c, "night").await;
    let g = wait_idle(&c, "night").await;
    assert_eq!((g["counts"]["counted"].clone(), g["size"]["bytes"].clone()), (json!(1), json!(100)), "{g}");
    assert!(off.hits().iter().all(|h| !h.path.contains("snapshot")), "switched off: never asked");
    assert!(runs(&c).await.iter().all(|r| r["trigger"] != json!("timer")), "no run of the timer's");
}

/* ------------------------------- the gates, again, and cut-short runs ------------------------------- */

/// b is started while a is measured: it waits, queued (not "measuring"), and one run per cluster
/// — a second start is refused. The emergency stop comes on meanwhile: a stops before its next
/// request, and b, once it is its turn, asks the gates again and ends without a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_run_asks_the_gates_again_once_it_is_its_turn_and_the_emergency_stop_ends_both() {
    let slow: Shared = Arc::new(Mutex::new(Mode { status_delay: 200, ..Default::default() }));
    let (a, b) = (fake(six(), slow).await, fake(six(), Arc::default()).await);
    let dir = TempDir::new("repo-size-queued");
    let c = portable(&dir, json!([{ "id": "a", "url": a.url() }, { "id": "b", "url": b.url() }])).await;
    c.repo_size_tune(10, 0);
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "a" })).await["started"], json!(true));
    wait_until("a to ask its first snapshot", || asked(&a) >= 1).await;
    let ga = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "a", "statusOnly": true })).await;
    assert_eq!((ga["running"].clone(), ga["queued"].clone()), (json!(true), json!(false)), "{ga}");
    assert!(ga.get("repos").is_none() && ga.get("size").is_none(), "the light form carries no sizes: {ga}");

    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "b" })).await["started"], json!(true));
    let gb = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "b" })).await;
    assert_eq!((gb["running"].clone(), gb["queued"].clone()), (json!(false), json!(true)), "queued, not measuring: {gb}");
    // One run per cluster, queued or measuring (the check and the taking are one step).
    let again = c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["b"] })).await;
    assert_eq!(again["already"], json!(["b"]), "{again}");

    let stop = c.handle(json!({ "type": "POLICY_PAUSE", "minutes": 15 })).await;
    assert_eq!(stop["ok"], json!(true), "{stop}");
    assert_eq!(c.handle(json!({ "type": "FLEET_STATE" })).await["policy"]["pausedAll"], json!(true));
    let ga = wait_idle(&c, "a").await;
    let gb = wait_idle(&c, "b").await;
    assert!(asked(&a) < 6, "a stopped before its next request");
    assert_eq!(ga["lastRun"]["stopped"], json!("the emergency stop came on"), "{ga}");
    assert_eq!(ours(&b), 0, "b asked nothing: the stop came on while it waited");
    assert!(b.hits().iter().all(|h| !h.path.starts_with("/_snapshot")), "not even the repositories");
    assert_eq!(gb["measuredAt"], Value::Null, "{gb}");
    let rs = runs(&c).await;
    // One run, two parts: a's cut short (deferred), b's ended at its gate (skipped).
    assert_eq!(rs.len(), 1, "{rs:?}");
    assert_eq!((rs[0]["parts"]["deferred"].clone(), rs[0]["parts"]["skipped"].clone()), (json!(1), json!(1)), "{rs:?}");
}

/// A 429 cuts a run short: what was asked is kept, the snapshot is not marked failing, and the
/// next Measure goes on once the cluster eases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_429_cuts_a_run_short_and_the_next_measure_goes_on() {
    let mode: Shared = Arc::new(Mutex::new(Mode { status: 429, ..Default::default() }));
    let es = fake(six(), mode.clone()).await;
    let dir = TempDir::new("repo-size-429");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await["started"], json!(true));
    let g = wait_idle(&c, "prod").await;
    assert_eq!(asked(&es), 1, "stopped at the first 429");
    assert_eq!(g["counts"]["failed"], json!(0), "busy is not this snapshot's failure: {g}");
    assert!(g["lastRun"]["stopped"].as_str().unwrap_or("").contains("busy"), "{g}");
    assert_eq!(g["size"]["bytes"], Value::Null, "{g}");
    let first = last_run(&c, "prod").await;
    assert_eq!(first["status"], json!("deferred"));
    mode.lock().unwrap().status = 0;
    c.load_clear_for_tests("prod");
    // Retried from Jobs: the figure is kept as the person who pressed Retry.
    let set = c.handle_as(json!({ "type": "JOB_SETTINGS_SET", "overall": { "retryWaitMinutes": 0 } }), Some(person("ann"))).await;
    assert_eq!(set["ok"], json!(true), "{set}");
    let r = c.handle_as(json!({ "type": "JOB_RETRY", "runId": first["id"] }), Some(person("ann"))).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(6), "{g}");
    assert_eq!((g["size"]["bytes"].clone(), g["size"]["why"].clone()), (json!(150), Value::Null), "{g}");
    assert_eq!((g["size"]["by"].clone(), g["lastRun"]["trigger"].clone()), (json!("ann"), json!("retry")), "{g}");
}

/// The time limit ends a run and keeps what it measured; the next Measure goes on with the rest.
/// The limit is set once the first snapshot is asked, so the run's own pace decides nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_time_limit_ends_a_run_and_the_next_measure_goes_on() {
    let mode: Shared = Arc::new(Mutex::new(Mode { status_delay: 100, ..Default::default() }));
    let es = fake(six(), mode).await;
    let dir = TempDir::new("repo-size-limit");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await["started"], json!(true));
    wait_until("the first snapshot asked", || asked(&es) >= 1).await;
    c.repo_size_run_limit_for_tests(0);
    let g = wait_idle(&c, "prod").await;
    assert!(g["lastRun"]["stopped"].as_str().unwrap_or("").contains("time limit"), "{g}");
    let (counted, more) = (g["counts"]["counted"].as_u64().unwrap(), g["counts"]["more"].as_u64().unwrap());
    assert!(counted >= 1 && more >= 1, "what it measured is kept, the rest left: {g}");
    assert!(g["size"]["why"].to_string().contains(&format!("{counted} of 6 snapshots measured")), "{g}");
    assert_eq!(last_run(&c, "prod").await["status"], json!("deferred"));
    c.repo_size_run_limit_for_tests(60_000);
    run_now(&c, "prod").await;
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(6), "{g}");
    assert_eq!(asked(&es), 6, "only the rest asked");
}

/// A night cluster's run that reaches 06:00 stops there; Measure again when its hours open goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_crosses_into_closed_heavy_hours_stops_and_the_next_measure_goes_on() {
    let mode: Shared = Arc::new(Mutex::new(Mode { status_delay: 120, ..Default::default() }));
    let es = fake(six(), mode).await;
    let dir = TempDir::new("repo-size-heavy");
    let c = portable(&dir, json!([{ "id": "night", "url": es.url(), "collection": { "heavyHours": { "from": 22, "to": 6 } } }])).await;
    c.repo_size_tune(10, 0);
    let today = chrono::Local::now().date_naive();
    c.repo_size_clock_for_tests(Some(at(today, "05:59")));
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "night" })).await["started"], json!(true));
    wait_until("the first snapshot asked", || asked(&es) >= 1).await;
    c.repo_size_clock_for_tests(Some(at(today, "06:00")));
    let g = wait_idle(&c, "night").await;
    assert!(asked(&es) < 6, "stopped before the rest");
    assert!(g["lastRun"]["stopped"].as_str().unwrap_or("").contains("heavy-job hours closed"), "{g}");
    assert_eq!(last_run(&c, "night").await["status"], json!("deferred"));
    let done = g["counts"]["counted"].as_u64().unwrap() as usize;
    let before = asked(&es);
    c.repo_size_clock_for_tests(Some(at(today, "22:00")));
    run_now(&c, "night").await;
    let g = wait_idle(&c, "night").await;
    let r = last_run(&c, "night").await;
    assert_eq!(g["counts"]["counted"], json!(6), "{g}\nthe last run: {r}");
    assert_eq!(asked(&es) - before, 6 - done, "only the rest asked");
}

/// A person's Measure of a cluster that is not answering is refused with why; nothing is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_cluster_is_not_measured() {
    // Nothing listens there: no answer at all (an HTTP error is an answer).
    let down = format!("http://127.0.0.1:{}", support::dead_port().await);
    let dir = TempDir::new("repo-size-reach");
    let c = portable(&dir, json!([{ "id": "down", "url": down }])).await;
    c.start_fleet_poller();
    let d = c.handle(json!({ "type": "CLUSTER_DATASET", "clusterId": "down", "dataset": "health", "wait": true })).await;
    assert_eq!(d["reach"]["state"], json!("unreachable"), "{d}");
    // Held down only once confirmed (docs/JOBS.md "Unreachable clusters", the owner's rule of
    // 2026-12-04: two failures in a row, the last within ten minutes); the poller's first is one.
    c.reach_set_for_tests("down", Some(elasticpro_core::fleet::now_ms()));
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "down" })).await["kind"], json!("unreachable"));
    let j = c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["down"] })).await;
    assert!(j["started"].as_array().is_some_and(|a| a.is_empty()), "{j}");
}

/// Three requests in a row the cluster fails end the run, instead of marking every snapshot
/// left as failing; a 404 (deleted since listed) is the snapshot's, not the cluster's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_failures_in_a_row_end_the_run_and_a_404_does_not_count() {
    let failing = fake(six(), Arc::new(Mutex::new(Mode { status: 500, ..Default::default() }))).await;
    let gone = fake(six(), Arc::new(Mutex::new(Mode { status: 404, ..Default::default() }))).await;
    let dir = TempDir::new("repo-size-fails");
    let c = portable(&dir, json!([{ "id": "failing", "url": failing.url() }, { "id": "gone", "url": gone.url() }])).await;
    c.repo_size_tune(10, 0);
    c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "failing" })).await;
    let g = wait_idle(&c, "failing").await;
    assert_eq!(asked(&failing), 3, "stopped at the third");
    assert_eq!((g["counts"]["failed"].clone(), g["counts"]["more"].clone()), (json!(3), json!(3)), "{g}");
    let r = last_run(&c, "failing").await;
    assert_eq!(r["status"], json!("failed"), "{r}");
    assert!(r["error"].as_str().unwrap_or("").contains("refused or failed 3 requests in a row (the last: HTTP 500)"), "{r}");
    let started = c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "gone" })).await;
    let g = wait_idle(&c, "gone").await;
    assert_eq!(asked(&gone), 6, "404s do not stop it\nREPO_SIZE_RUN: {started}\n{g}\nthe last run: {}", last_run(&c, "gone").await);
    assert_eq!(g["counts"]["failed"], json!(6));
    assert_eq!(last_run(&c, "gone").await["status"], json!("completed"));
}

/// A snapshot deleted and taken again under the same name has another start: it is measured
/// again, never shown with the old one's size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_taken_again_under_its_name_is_measured_again() {
    let listing: Listing = Arc::new(Mutex::new(vec![("s1", "SUCCESS", 1_700_000_000), ("s2", "SUCCESS", 1_700_086_400)]));
    let es = fake(listing.clone(), Arc::default()).await;
    let dir = TempDir::new("repo-size-again");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await;
    assert_eq!(wait_idle(&c, "prod").await["counts"]["counted"], json!(2));
    *listing.lock().unwrap() = vec![("s1", "SUCCESS", 1_700_500_000), ("s2", "SUCCESS", 1_700_086_400)];
    c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["prod"] })).await;
    let g = wait_idle(&c, "prod").await;
    let hits: Vec<String> = es.hits().into_iter().filter(|h| h.path.ends_with("/_status")).map(|h| h.path).collect();
    assert_eq!(hits.len(), 3, "s1 again, s2 not: {hits:?}");
    assert_eq!(hits[2], "/_snapshot/nightly/s1/_status");
    assert_eq!(g["repos"]["nightly"]["snapshots"]["s1"]["start"], json!(1_700_500_000_000i64), "{g}");
}

/// A file that cannot be read is never replaced by what one run saw: the run fails, asks
/// nothing, and the file is as it was. A cluster id that now points elsewhere starts afresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_file_is_left_as_it_is_and_another_address_starts_afresh() {
    let es = fake(six(), Arc::default()).await;
    let dir = TempDir::new("repo-size-file");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    let file = dir.join("repo-size").join("prod.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"{ \"repos\": not json").unwrap();
    let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await;
    assert_eq!(g["kind"], json!("unreadable"), "{g}");
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await["started"], json!(true));
    wait_until("the run to end", || std::fs::read(&file).is_ok()).await;
    let mut r = Value::Null;
    for _ in 0..400 {
        r = last_run(&c, "prod").await;
        if r["status"] == json!("failed") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(r["status"], json!("failed"), "{r}");
    assert!(r["error"].as_str().unwrap_or("").contains("could not be read"), "{r}");
    assert_eq!(std::fs::read(&file).unwrap(), b"{ \"repos\": not json", "left as it was");
    assert_eq!(ours(&es), 0, "nothing asked");
    assert!(es.hits().iter().all(|h| !h.path.starts_with("/_snapshot")));

    // Readable again (removed): measured; then the id moves to another cluster: afresh.
    std::fs::remove_file(&file).unwrap();
    // The run's record is written before the cluster is free (repo_size_start): wait for that too.
    wait_idle(&c, "prod").await;
    let j = c.handle(json!({ "type": "JOB_RUN", "jobId": "repo.size", "clusterIds": ["prod"] })).await;
    assert_eq!(j["started"], json!(["prod"]), "{j}");
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(6), "{g}\nJOB_RUN: {j}\nthe last run: {}", last_run(&c, "prod").await);
    let other = fake(Arc::new(Mutex::new(vec![])), Arc::default()).await;
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": other.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let g = c.handle(json!({ "type": "REPO_SIZE_GET", "clusterId": "prod" })).await;
    assert_eq!((g["measuredAt"].clone(), g["counts"]["of"].clone(), g["size"].clone()), (Value::Null, json!(0), Value::Null), "another cluster's sizes are not shown: {g}");
}

/// A repository whose listing could not be read was not measured: the run failed, the figure
/// says nothing it does not know, and the next Measure lists it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_that_cannot_be_read_is_said_and_the_next_measure_lists_it() {
    let mode: Shared = Arc::new(Mutex::new(Mode { bad_listing: true, ..Default::default() }));
    let es = fake(six(), mode.clone()).await;
    let dir = TempDir::new("repo-size-unlisted");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await["started"], json!(true));
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["unlisted"], json!(["nightly"]), "{g}");
    assert_eq!((g["size"]["bytes"].clone(), g["size"]["atLeast"].clone()), (Value::Null, Value::Null), "nothing known is not 0: {g}");
    assert!(g["size"]["why"].to_string().contains("its listing could not be read"), "{g}");
    let r = last_run(&c, "prod").await;
    assert_eq!(r["status"], json!("failed"), "{r}");
    assert!(r["error"].as_str().unwrap_or("").contains("1 repository could not be listed (nightly)"), "{r}");
    mode.lock().unwrap().bad_listing = false;
    run_now(&c, "prod").await;
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(6), "{g}");
    assert_eq!(g["size"]["bytes"], json!(150), "{g}");
}

/// 0.3.108: the per-shard book that cannot be written (its folder is a file here) does not fail
/// the run — the sizes file was written, so the figure is kept and shown; the run says it in its
/// note. Only the last save's sizes file decides Failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_book_that_cannot_be_written_is_a_note_not_a_failed_run() {
    let es = fake(six(), Arc::default()).await;
    let dir = TempDir::new("repo-size-book");
    let c = portable(&dir, json!([{ "id": "prod", "url": es.url() }])).await;
    c.repo_size_tune(10, 0);
    let root = dir.join("repo-size");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(elasticpro_core::repo_size::SHARDS_DIR), b"not a folder").unwrap();
    assert_eq!(c.handle(json!({ "type": "REPO_SIZE_RUN", "clusterId": "prod" })).await["started"], json!(true));
    let g = wait_idle(&c, "prod").await;
    assert_eq!(g["counts"]["counted"], json!(6), "the sizes file was written: {g}");
    let mut r = Value::Null;
    for _ in 0..400 {
        r = last_run(&c, "prod").await;
        if r["status"] != Value::Null && r["status"] != json!("running") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(r["status"], json!("completed"), "{r}");
    assert!(r["note"].as_str().unwrap_or("").contains("the per-shard sizes could not be written"), "{r}");
}
