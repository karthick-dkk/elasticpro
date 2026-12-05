//! The indices report and volume by host (docs/REPORT-TYPES.md) through the message API,
//! against a fake cluster that answers `_cat/indices`, `_field_caps`, the search thread pool
//! and composite aggregations paged by `after_key`.
//!
//! `report/{control,hosts,indices,schedule,xlsx,zip}.rs` prove each rule on its own. These
//! prove what only exists assembled:
//!
//!   * a hosts job collects every partition's pages (origin `volume-hosts`), builds a
//!     workbook that opens with Summary first and ClientID/branch filled, and HOSTS_QUERY
//!     reads the same day files back; a day held is not asked again unless *Collect again*;
//!     consecutive pages and thread-pool checks are never answered from an earlier reading;
//!   * a page that keeps failing marks its day failed, and the next try resumes from the
//!     checkpoint — the first page is never asked twice and no row is kept twice;
//!   * one cluster that cannot be read does not cost the others their file;
//!   * the watchdog stops a job between pages, keeps the checkpoint, and the next run resumes;
//!   * the indices report lists dated, undated and closed indices from a fresh listing;
//!   * schedules are per kind, and the daily collection runs from the hosts schedule's time;
//!   * a cluster answering 429 shrinks only its own work (its controller halves, the other
//!     cluster's does not, the governor does not call it the fleet), and when most clusters in
//!     work reject the governor halves the jobs' total (docs/JOBS.md "Governor").

mod support;

use base64::Engine as _;
use chrono::{Duration, NaiveDate, Utc};
use elasticpro_core::auth::Edition;
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use support::{GaugedServer, Hit, TempDir};

fn today() -> NaiveDate {
    Utc::now().date_naive()
}
fn key(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}
fn dot(d: NaiveDate) -> String {
    d.format("%Y.%m.%d").to_string()
}

/// One host row of the fixture: host, documents, ClientID, branch.
#[derive(Clone)]
struct Row {
    host: Option<String>,
    docs: u64,
    client: Option<&'static str>,
    branch: Option<&'static str>,
}

#[derive(Default)]
struct Plan {
    /// Composite pages that carry an `after` answer 500 this many times.
    fail_after_pages: u32,
    /// Every `_cat/indices` answers 401.
    cat_401: bool,
    /// Composite pages are answered this late.
    page_delay_ms: u64,
    /// `_cat/indices` lists no undated index: a day without a dated index has nothing to ask.
    no_undated: bool,
    /// Composite pages answer 200 with no aggregation in the body (the old fixture mock).
    no_composite: bool,
    /// Composite pages answer 429 Too Many Requests this many times.
    throttle_pages: u32,
    /// `_cat/indices` also lists a closed index without a date (split by time).
    closed_undated: bool,
}

type Fixture = Arc<Mutex<Vec<(String, Vec<Row>)>>>;

fn rows(n: usize, client: Option<&'static str>, branch: Option<&'static str>) -> Vec<Row> {
    (0..n).map(|i| Row { host: Some(format!("host-{i:05}")), docs: (i as u64 % 7) + 1, client, branch }).collect()
}

/// The composite answer for one page of the indices the query names.
fn composite(fx: &[(String, Vec<Row>)], hit: &Hit) -> Value {
    let body: Value = serde_json::from_str(&hit.body).unwrap_or(Value::Null);
    let asked = support::day_search(hit).map(|s| s.dated).unwrap_or_default();
    let comp = &body["aggs"]["h"]["composite"];
    let size = comp["size"].as_u64().unwrap_or(1000) as usize;
    let after = comp.get("after").cloned();
    let aggs = body["aggs"]["h"]["aggs"].as_object().cloned().unwrap_or_default();
    let mut all: Vec<(String, Option<String>, &Row)> = vec![];
    for (index, rs) in fx.iter().filter(|(n, _)| asked.contains(n)) {
        for r in rs {
            all.push((index.clone(), r.host.clone(), r));
        }
    }
    // Composite order: index, then host with the missing bucket first.
    all.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if let Some(a) = &after {
        let (ai, ah) = (a["i"].as_str().unwrap_or("").to_string(), a["h"].as_str().map(String::from));
        all.retain(|(i, h, _)| (i.clone(), h.clone()) > (ai.clone(), ah.clone()));
    }
    let page: Vec<Value> = all.iter().take(size).map(|(i, h, r)| {
        let mut b = json!({ "key": { "i": i, "h": h }, "doc_count": r.docs, "ev": { "value": (r.docs * 100) as f64 },
                            "sub": { "value": (r.docs * 10) as f64 }, "m_ev": { "doc_count": 0 } });
        for (name, a) in &aggs {
            if let Some(field) = a.pointer("/terms/field").and_then(Value::as_str) {
                let v = match field { "ClientID" => r.client, "branch" => r.branch, "zone" => Some("z1"), _ => None };
                b[name] = json!({ "buckets": v.map(|v| vec![json!({ "key": v, "doc_count": r.docs })]).unwrap_or_default() });
            }
        }
        b
    }).collect();
    let mut h = json!({ "buckets": page });
    if let Some(last) = h["buckets"].as_array().and_then(|a| a.last()).map(|b| b["key"].clone()) {
        h["after_key"] = last;
    }
    json!({ "took": 1, "timed_out": false, "_shards": { "total": 1, "successful": 1, "failed": 0 }, "aggregations": { "h": h } })
}

async fn cluster(fx: Fixture, plan: Arc<Mutex<Plan>>) -> GaugedServer {
    GaugedServer::start(move |hit: &Hit| {
        let fx = fx.lock().unwrap().clone();
        let mut plan = plan.lock().unwrap();
        if hit.path.starts_with("/_cat/thread_pool/search") {
            return (200, json!([{ "node_name": "n1", "active": "1", "queue": "0", "queue_size": "1000", "rejected": "0" }]).to_string(), 0);
        }
        if hit.path.starts_with("/_cat/indices/") {
            if plan.cat_401 {
                return (401, r#"{"error":{"reason":"secret-token-xyz is not valid"},"status":401}"#.into(), 0);
            }
            let mut rows: Vec<Value> = fx.iter().map(|(n, rs)| {
                let docs: u64 = rs.iter().map(|r| r.docs).sum();
                json!({ "index": n, "status": "open", "health": "green", "docs.count": docs.to_string(),
                        "pri.store.size": (docs * 1000).to_string(), "store.size": (docs * 2000).to_string(), "creation.date": "1793577600000" })
            }).collect();
            rows.push(json!({ "index": "logstash-gone-2020.01.01", "status": "close" }));
            if plan.closed_undated {
                rows.push(json!({ "index": "logstash-shut", "status": "close" }));
            }
            if !plan.no_undated {
                rows.push(json!({ "index": "logstash-nodate", "status": "open", "docs.count": "9", "pri.store.size": "90", "creation.date": "1793577600000" }));
            }
            return (200, Value::Array(rows).to_string(), 0);
        }
        if hit.path.contains("/_field_caps") {
            let kw = json!({ "keyword": { "type": "keyword", "searchable": true, "aggregatable": true } });
            let long = json!({ "long": { "type": "long", "searchable": true, "aggregatable": true } });
            return (200, json!({ "indices": [], "fields": {
                "src_hostname": kw, "ClientID": kw, "branch": kw, "event_logsize": long, "fwd_log_size": long,
                "zone": { "text": { "type": "text", "searchable": true, "aggregatable": false } }, "zone.keyword": kw,
                "@timestamp": { "date": { "type": "date", "searchable": true, "aggregatable": true } },
            } }).to_string(), 0);
        }
        if hit.path.contains("/_search") && hit.body.contains("\"composite\"") {
            let delay = plan.page_delay_ms;
            if plan.no_composite {
                return (200, r#"{"took":1,"timed_out":false,"_shards":{"total":1,"successful":1,"failed":0},"hits":{"total":{"value":0,"relation":"eq"},"hits":[]}}"#.into(), delay);
            }
            if plan.throttle_pages > 0 {
                plan.throttle_pages -= 1;
                return (429, r#"{"error":{"type":"es_rejected_execution_exception"},"status":429}"#.into(), delay);
            }
            if hit.body.contains("\"after\"") && plan.fail_after_pages > 0 {
                plan.fail_after_pages -= 1;
                return (500, r#"{"error":{"type":"search_phase_execution_exception"},"status":500}"#.into(), delay);
            }
            return (200, composite(&fx, hit).to_string(), delay);
        }
        // The daily volume run's day search: whole, every dated index it names counted.
        if let Some(s) = support::day_search(hit) {
            let mine: Vec<(&String, u64)> = fx.iter().filter(|(n, _)| s.dated.contains(n)).map(|(n, rs)| (n, rs.iter().map(|r| r.docs).sum())).collect();
            let docs: u64 = mine.iter().map(|m| m.1).sum();
            let buckets: Vec<Value> = mine.iter().map(|(n, d)| json!({ "key": n, "doc_count": d })).collect();
            return (200, json!({ "_shards": { "total": 1, "successful": 1, "skipped": 0, "failed": 0 },
                "hits": { "total": { "value": docs, "relation": "eq" } },
                "aggregations": { "by_index": { "sum_other_doc_count": 0, "buckets": buckets } } }).to_string(), 0);
        }
        (404, r#"{"error":"not here"}"#.into(), 0)
    })
    .await
}

fn with_session(mut m: Value, s: Option<&str>) -> Value {
    if let Some(s) = s {
        m["session"] = json!(s);
    }
    m
}

async fn ended(c: &Arc<Core>, id: &str) -> Value {
    for _ in 0..1200 {
        let r = c.handle(with_session(json!({ "type": "REPORT_JOBS" }), None)).await;
        if let Some(j) = r["jobs"].as_array().and_then(|a| a.iter().find(|j| j["id"] == id)) {
            if !matches!(j["status"].as_str(), Some("queued" | "running")) {
                return j.clone();
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("job {id} did not end");
}

fn unzip(b64: &str) -> Vec<(String, Vec<u8>)> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
    elasticpro_core::report::zip::read(&bytes).unwrap()
}

fn part(parts: &[(String, Vec<u8>)], name: &str) -> String {
    String::from_utf8(parts.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("no {name}")).1.clone()).unwrap()
}

fn composites(es: &GaugedServer) -> Vec<Hit> {
    es.hits().into_iter().filter(|h| h.path.contains("/_search") && h.body.contains("\"composite\"")).collect()
}

async fn run(c: &Arc<Core>, m: Value) -> Value {
    let r = c.handle(m).await;
    assert_eq!(r["ok"], true, "{r}");
    let id = r["jobs"][0]["id"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
    ended(c, &id).await
}

fn period(from: NaiveDate, to: NaiveDate) -> Value {
    json!({ "from": key(from), "to": key(to) })
}

#[tokio::test]
async fn a_hosts_job_pages_every_partition_builds_the_book_and_the_view_reads_it_back() {
    let (d1, d2) = (today() - Duration::days(1), today() - Duration::days(2));
    let fx: Fixture = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(d1)), rows(2500, Some("C42"), Some("BLR"))),
        (format!("logstash-win-{}", dot(d1)), vec![
            Row { host: None, docs: 4, client: None, branch: None },
            Row { host: Some("dc1".into()), docs: 5, client: Some("__missing__"), branch: None },
        ]),
        (format!("logstash-app-{}", dot(d2)), vec![Row { host: Some("a1".into()), docs: 3, client: Some("None"), branch: None }]),
        (format!("logstash-bpp-{}", dot(d2)), vec![Row { host: Some("b1".into()), docs: 2, client: Some("C7"), branch: Some("HYD") }]),
    ]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-hosts");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "name": "Production", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");

    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d2, d1), "format": "xlsx" })).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["report"], "hosts");
    assert_eq!(job["progress"]["clusters"]["prod"]["state"], "done", "{job}");
    assert_eq!(job["progress"]["clusters"]["prod"]["days"], json!({ "done": 2, "total": 2 }));
    assert_eq!(job["reportKind"], "hosts");
    let parts = &job["progress"]["partitions"];
    assert_eq!((parts["done"].as_u64(), parts["total"].as_u64()), (Some(6), Some(6)), "{job}");
    assert!(job["progress"]["concurrency"].as_u64().is_some() && job["progress"]["halvings"].is_u64());
    assert!(job["progress"]["clusters"]["prod"]["concurrency"].as_u64().unwrap() >= 1);
    let pages = composites(&es);
    // d1: three partitions (linux 2500 rows = 3 pages, win 1, the undated index split by time 1);
    // d2: three partitions, a page each.
    assert_eq!(pages.len(), 8, "{}", pages.len());
    assert_eq!(pages.iter().filter(|h| h.body.contains("\"after\"")).count(), 2, "the linux partition's 2nd and 3rd pages carry after_key");
    assert!(pages.iter().all(|h| h.header("x-opaque-id").is_some_and(|v| v.contains("volume-hosts"))), "origin volume-hosts");
    assert!(es.hits().iter().all(|h| h.method == "GET" || h.path.contains("/_search")), "reads only");
    assert!(pages.iter().all(|h| h.body.contains("\"missing_bucket\":true")));

    let d = c.handle(json!({ "type": "REPORT_DOWNLOAD", "id": job["id"] })).await;
    assert_eq!(d["ok"], true, "{d}");
    assert_eq!(d["name"], format!("hosts-prod-{}_{}.xlsx", key(d2), key(d1)));
    let parts = unzip(d["base64"].as_str().unwrap());
    let wb = part(&parts, "xl/workbook.xml");
    assert!(wb.contains(r#"name="Summary" sheetId="1""#) && wb.contains(r#"name="Production""#), "{wb}");
    let summary = part(&parts, "xl/worksheets/sheet1.xml");
    assert!(summary.contains("Actual total") && summary.contains("Production"), "{summary}");
    // The first ClientID in day, index order: d2's app row says None, bpp says C7.
    assert!(summary.contains(">C7<") && summary.contains(">DC<") && summary.contains(">HYD<"), "{summary}");
    let sheet = part(&parts, "xl/worksheets/sheet2.xml");
    assert!(sheet.contains("host-02499") && sheet.contains("(no host)"), "every row, the missing host bucket too");
    assert!(sheet.contains(">linux<") && sheet.contains("zone"), "Source is the name less its date; metadata columns");

    // The view: the same files, filled the same way.
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d2, d1), "limit": 5, "sort": "docs:desc" })).await;
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["total"], 2504);
    assert_eq!(v["rows"].as_array().unwrap().len(), 5);
    assert_eq!(v["rows"][0]["docs"], 7, "sorted by documents, descending");
    let all_docs: u64 = 4 + 5 + 3 + 2 + (0..2500u64).map(|i| i % 7 + 1).sum::<u64>();
    assert_eq!(v["totals"]["docs"], all_docs);
    assert_eq!(v["totals"]["eventBytes"], all_docs * 100);
    assert_eq!(v["days"].as_array().unwrap().iter().filter(|d| d["held"] == true).count(), 2);
    let q = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d2, d1), "q": "dc1" })).await;
    assert_eq!(q["total"], 1);
    assert_eq!((q["rows"][0]["clientId"].as_str(), q["rows"][0]["branch"].as_str()), (Some("C7"), Some("DC")));
    assert_eq!((q["rows"][0]["meta"]["ClientID"].as_str(), q["rows"][0]["meta"]["branch"].as_str()), (Some("C7"), Some("DC")), "filled in meta too");
    assert!(q["notInMapping"].as_array().unwrap().iter().any(|f| f == "parser_tag"), "{q}");
    assert_eq!(q["incompleteDays"], json!([]));
    let m = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d2, d1), "limit": 1, "sort": "meta.zone:asc" })).await;
    assert_eq!(m["ok"], true, "{m}");
    assert_eq!(c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "sort": "docs:sideways" })).await["kind"], "bad_request");
    assert_eq!(c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "limit": 500 })).await["kind"], "bad_request");
    assert_eq!(c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "nope" })).await["kind"], "not_found");

    // Held days are not asked again; Collect again asks them all. The thread-pool check and
    // every page reach the cluster although the same requests went out seconds ago.
    let pools_before = es.hits().iter().filter(|h| h.path.starts_with("/_cat/thread_pool")).count();
    let again = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d2, d1), "format": "csvzip" })).await;
    assert_eq!(again["status"], "done", "{again}");
    assert_eq!(composites(&es).len(), 8, "nothing asked again");
    let pools_after = es.hits().iter().filter(|h| h.path.starts_with("/_cat/thread_pool")).count();
    assert_eq!(pools_after, pools_before + 1, "the thread-pool check is not answered from a reading");
    let csv = c.handle(json!({ "type": "REPORT_DOWNLOAD", "id": again["id"] })).await;
    let parts = unzip(csv["base64"].as_str().unwrap());
    assert!(part(&parts, "summary.csv").starts_with("cluster,client_id,branch,month,day,docs,event_bytes,sub_bytes,note,docs_without_event_size,docs_without_sub_size\n"));
    assert!(part(&parts, "prod.csv").contains("host-00001"));
    let fresh = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d2, d1), "collectAgain": true })).await;
    assert_eq!(fresh["status"], "done");
    assert_eq!(composites(&es).len(), 16, "every page again, each one sent");

    // At most five clusters, refused whole.
    let six: Vec<String> = (0..6).map(|i| format!("c{i}")).collect();
    let r = c.handle(json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": six })).await;
    assert_eq!(r["kind"], "too_many_clusters", "{r}");
    assert_eq!(c.handle(json!({ "type": "REPORT_RUN", "kind": "pdf", "clusterIds": ["prod"] })).await["kind"], "bad_request");
}

#[tokio::test]
async fn a_failed_page_resumes_from_its_checkpoint_and_a_lost_cluster_does_not_cost_the_file() {
    let d1 = today() - Duration::days(1);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(2500, Some("C1"), Some("B1")))]));
    // The second page fails four times: the page and its three retries. The job tries the
    // cluster once more at its end, and that try resumes after page one.
    let plan = Arc::new(Mutex::new(Plan { fail_after_pages: 4, ..Plan::default() }));
    let es = cluster(fx.clone(), plan.clone()).await;
    let lost = cluster(fx, Arc::new(Mutex::new(Plan { cat_401: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-resume");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "prod", "name": "Production", "url": es.url() }, { "id": "lost", "name": "Lost", "url": lost.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod", "lost"], "period": period(d1, d1), "format": "xlsx", "mail": false })).await;
    assert_eq!(job["status"], "done", "a job never fails whole for one cluster: {job}");
    let prod = &job["progress"]["clusters"]["prod"];
    assert!(prod["retries"].as_u64().unwrap() >= 3, "{prod}");
    let reason = prod["lastReason"].as_str().unwrap_or_else(|| panic!("a retry always says why: {prod}"));
    assert!(reason.contains("HTTP 500"), "{reason}");
    let pages = composites(&es);
    let linux: Vec<&Hit> = pages.iter().filter(|h| h.body.contains("logstash-linux")).collect();
    assert_eq!(linux.iter().filter(|h| !h.body.contains("\"after\"")).count(), 1, "the first page is never asked twice");
    assert_eq!(linux.len(), 1 + 4 + 2, "page 1, four failures of page 2, then pages 2 and 3");
    assert_eq!(job["failedClusters"].as_array().unwrap().len(), 1, "{job}");
    assert_eq!(job["failedClusters"][0]["clusterId"], "lost");
    let why = job["failedClusters"][0]["reason"].as_str().unwrap();
    assert!(why.contains("401") && !why.contains("secret"), "named, never the error body: {why}");
    assert_eq!(lost.hits().iter().filter(|h| h.path.starts_with("/_cat/indices")).count(), 2, "tried once more at the end");
    assert!(job["warning"].as_str().unwrap().contains("lost"));
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d1, d1), "limit": 1 })).await;
    assert_eq!(v["total"], 2500, "no row kept twice: {}", v["total"]);
    // The file names the cluster that could not be read.
    let d = c.handle(json!({ "type": "REPORT_DOWNLOAD", "id": job["id"] })).await;
    let parts = unzip(d["base64"].as_str().unwrap());
    let summary = part(&parts, "xl/worksheets/sheet1.xml");
    assert!(summary.contains("not collected"), "{summary}");
    let lost_sheet = part(&parts, "xl/worksheets/sheet3.xml");
    assert!(lost_sheet.contains("not collected this time"), "its sheet's first row says why: {lost_sheet}");
    let hosts_dir = dir.join("volume").join("prod").join("hosts");
    assert!(hosts_dir.join(format!("{}.json.gz", key(d1))).is_file());
    assert!(!hosts_dir.join(format!("{}.partial.json", key(d1))).exists(), "the checkpoint goes with the last page");
}

#[tokio::test]
async fn the_watchdog_stops_between_pages_keeps_the_checkpoint_and_the_next_run_resumes() {
    let d1 = today() - Duration::days(1);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(2500, Some("C1"), None))]));
    // The watchdog must fire after the first pages are in and before the last: pages take
    // 800 ms, the watchdog 1200 ms. (400 / 300 ms fired before the day was begun on a loaded
    // machine — the listing and the leftovers' tidy took the 400 ms — and left no checkpoint.)
    let plan = Arc::new(Mutex::new(Plan { page_delay_ms: 800, ..Plan::default() }));
    let es = cluster(fx, plan.clone()).await;
    let dir = TempDir::new("report-hosts-watchdog");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    c.set_report_watchdog_for_tests(1_200);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d1, d1) })).await;
    assert_eq!(job["status"], "done", "the file is built for what was held: {job}");
    let why = job["failedClusters"][0]["reason"].as_str().unwrap_or_default();
    assert!(why.contains("ran longer than"), "{job}");
    let hosts_dir = dir.join("volume").join("prod").join("hosts");
    let cp: Value = serde_json::from_slice(&std::fs::read(hosts_dir.join(format!("{}.partial.json", key(d1)))).expect("the checkpoint is kept")).unwrap();
    assert!(cp["interrupted"].as_str().unwrap().contains("ran longer than"), "{cp}");
    assert!(!hosts_dir.join(format!("{}.json.gz", key(d1))).exists(), "no day file before its last page");
    let first_pages = composites(&es).iter().filter(|h| h.body.contains("logstash-linux") && !h.body.contains("\"after\"")).count();
    assert_eq!(first_pages, 1);

    c.set_report_watchdog_for_tests(600_000);
    plan.lock().unwrap().page_delay_ms = 0;
    let again = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d1, d1) })).await;
    assert_eq!(again["status"], "done", "{again}");
    assert!(again["failedClusters"].is_null(), "{again}");
    assert_eq!(composites(&es).iter().filter(|h| h.body.contains("logstash-linux") && !h.body.contains("\"after\"")).count(), first_pages, "resumed, not restarted");
    assert!(hosts_dir.join(format!("{}.json.gz", key(d1))).is_file());
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d1, d1), "limit": 1 })).await;
    assert_eq!(v["total"], 2500);
}

/// A checkpoint resumes only on the reach it began with (`DayHeader::reach`). One begun by
/// 0.3.103, which kept no reach, or before an index of the day closed or was deleted, is not the
/// same read: the day begins again, and its file says what this read reached.
#[tokio::test]
async fn a_checkpoint_begun_on_another_reach_begins_the_day_again() {
    let d1 = today() - Duration::days(3);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(2500, Some("C1"), None))]));
    // The second page fails on every try, the cluster's try at the end of the job too: the job
    // ends with the day's checkpoint kept after page one.
    let plan = Arc::new(Mutex::new(Plan { fail_after_pages: 8, no_undated: true, ..Plan::default() }));
    let es = cluster(fx, plan.clone()).await;
    let dir = TempDir::new("report-hosts-reach");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d1, d1) })).await;
    let hosts_dir = dir.join("volume").join("prod").join("hosts");
    let at = hosts_dir.join(format!("{}.partial.json", key(d1)));
    let mut cp: Value = serde_json::from_slice(&std::fs::read(&at).expect("the checkpoint is kept")).unwrap();
    assert_eq!(cp["header"]["reach"]["dated"], json!(1), "{cp}");
    // As 0.3.103 wrote it: no reach.
    cp["header"].as_object_mut().unwrap().remove("reach");
    std::fs::write(&at, cp.to_string()).unwrap();
    let first = |es: &GaugedServer| composites(es).iter().filter(|h| h.body.contains("logstash-linux") && !h.body.contains("\"after\"")).count();
    let before = first(&es);

    plan.lock().unwrap().fail_after_pages = 0;
    let again = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d1, d1) })).await;
    assert_eq!(again["status"], "done", "{again}");
    assert_eq!(first(&es), before + 1, "begun again, not resumed");
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d1, d1), "limit": 1 })).await;
    assert_eq!(v["total"], 2500, "no row kept twice: {v}");
    let day = v["days"].as_array().unwrap().iter().find(|x| x["day"] == json!(key(d1))).cloned().unwrap();
    assert_eq!(day["final"], json!(true), "{day}");
}

/// A day the daily record has as not final with none of its indices left (they all went before
/// its final read) is no empty final day: the hosts file says it is not final and why, never
/// "no index counts on this day" as if it were measured as nothing.
#[tokio::test]
async fn a_day_whose_indices_all_went_before_its_final_read_is_not_an_empty_final_day() {
    let d1 = today() - Duration::days(3);
    let gone = today() - Duration::days(4);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(3, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-allgone");
    // The daily record: the day measured once, then its indices all deleted before a final read.
    let store = elasticpro_core::volume::store::Store::new(dir.join("volume"));
    let mut f = elasticpro_core::volume::store::MonthFile::default();
    f.days.insert(key(gone), elasticpro_core::volume::Day { day: key(gone), live: false, is_final: false, indices: 1, docs: Some(40),
        totals_at: 1, aggregated_at: Some(1), error: Some(elasticpro_core::volume::deleted_before_final_note(None)), ..Default::default() });
    store.write_month("prod", &gone.format("%Y-%m").to_string(), &f).unwrap();
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(gone, d1) })).await;
    assert_eq!(job["status"], "done", "{job}");
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(gone, d1), "limit": 10 })).await;
    let days = v["days"].as_array().unwrap();
    let g = days.iter().find(|x| x["day"] == json!(key(gone))).cloned().unwrap_or_else(|| panic!("{v}"));
    assert_eq!((g["held"].clone(), g["final"].clone(), g["notFinalCause"].clone()), (json!(true), json!(false), json!("gone")), "{g}");
    assert!(g["notFinalWhy"].as_str().unwrap().starts_with("not final: indices deleted before the final read: all of them"), "{g}");
    let d = days.iter().find(|x| x["day"] == json!(key(d1))).cloned().unwrap();
    assert_eq!(d["final"], json!(true), "a day read whole stays final: {d}");
}

#[tokio::test]
async fn day_counts_agree_and_leftovers_beside_held_days_are_removed() {
    // Three days, one with an index: the other two are written empty at once. A collect-again
    // job once showed days {done: 31, total: 3} — total counted only days with partitions.
    let (d1, d3) = (today() - Duration::days(1), today() - Duration::days(3));
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(10, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-days");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d3, d1) })).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["progress"]["clusters"]["prod"]["days"], json!({ "done": 3, "total": 3 }), "{job}");
    assert_eq!(composites(&es).len(), 1, "only the day with an index is asked");
    let again = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d3, d1), "collectAgain": true })).await;
    assert_eq!(again["progress"]["clusters"]["prod"]["days"], json!({ "done": 3, "total": 3 }), "{again}");
    // Every day held: a normal run takes none up, and says so.
    let held = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d3, d1) })).await;
    assert_eq!(held["progress"]["clusters"]["prod"]["days"], json!({ "done": 0, "total": 0 }), "{held}");

    // A collect-again cut short left a checkpoint, .part files and a half-written checkpoint
    // beside the held d1, and a stray .tmp of a day not held. The next normal run removes them
    // without asking d1 again; a resume point of a day not held stays.
    let hosts_dir = dir.join("volume").join("prod").join("hosts");
    let (k1, k10) = (key(d1), key(today() - Duration::days(10)));
    for name in [format!("{k1}.partial.json"), format!("{k1}.p0.json.gz.part"), format!("{k1}.p1.json.gz.part"),
                 format!("{k1}.json.gz.part"), format!("{k1}.partial.tmp"), format!("{k10}.partial.tmp"), format!("{k10}.partial.json")] {
        std::fs::write(hosts_dir.join(name), b"{").unwrap();
    }
    let asked = composites(&es).len();
    let tidy = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d3, d1) })).await;
    assert_eq!(tidy["status"], "done", "{tidy}");
    assert_eq!(composites(&es).len(), asked, "the held day is not asked again");
    let mut left: Vec<String> = std::fs::read_dir(&hosts_dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    let mut want: Vec<String> = (1..=3).map(|n| format!("{}.json.gz", key(today() - Duration::days(n)))).collect();
    want.push(format!("{k10}.partial.json"));
    want.sort();
    assert_eq!(left, want, "the day files, and the resume point of a day not held");
}

#[tokio::test]
async fn a_cluster_answering_200_without_a_composite_aggregation_fails_once_and_is_not_retried() {
    // The old fixture mock: _search answers 200 with hits and no aggregation. It used to cost
    // every day's pages three retries, twice, with no reason shown (186 retries, ~22 minutes).
    let (d1, d7) = (today() - Duration::days(1), today() - Duration::days(7));
    let fx: Fixture = Arc::new(Mutex::new((1..=7).map(|n| (format!("logstash-linux-{}", dot(today() - Duration::days(n))), rows(10, Some("C1"), None))).collect()));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_composite: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-shape");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    // Real waits between retries: a retry would show in the time this takes.
    c.set_report_backoff_for_tests([2_000, 2_000, 2_000]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let started = std::time::Instant::now();
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d7, d1), "collectAgain": true })).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    assert_eq!(job["status"], "done", "the file is still made: {job}");
    let failed = job["failedClusters"].as_array().unwrap_or_else(|| panic!("{job}"));
    assert_eq!(failed.len(), 1, "{job}");
    let why = failed[0]["reason"].as_str().unwrap();
    assert!(why.contains("no composite aggregation"), "{why}");
    let prod = &job["progress"]["clusters"]["prod"];
    assert_eq!(prod["retries"], 0, "nothing retried: {prod}");
    assert_eq!(prod["state"], "failed", "{prod}");
    assert!(prod["lastReason"].as_str().unwrap_or("").contains("no composite aggregation"), "{prod}");
    let pages = composites(&es).len();
    assert!((1..=4).contains(&pages), "at most the pages already in flight: {pages}");
    assert_eq!(es.hits().iter().filter(|h| h.path.starts_with("/_cat/indices")).count(), 1, "not tried once more at the end");
}

#[tokio::test]
async fn the_indices_report_lists_a_fresh_listing_by_day_and_names_a_cluster_it_could_not_read() {
    let d1 = today() - Duration::days(1);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(3, None, None))]));
    let es = cluster(fx.clone(), Arc::new(Mutex::new(Plan::default()))).await;
    let lost = cluster(fx, Arc::new(Mutex::new(Plan { cat_401: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-indices");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "prod", "name": "Production", "url": es.url() }, { "id": "lost", "name": "Lost", "url": lost.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let job = run(&c, json!({ "type": "REPORT_RUN", "kind": "indices", "clusterIds": ["prod", "lost"], "period": period(d1 - Duration::days(1), d1) })).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["report"], "indices");
    let cats: Vec<Hit> = es.hits().into_iter().filter(|h| h.path.starts_with("/_cat/indices")).collect();
    assert_eq!(cats.len(), 1, "one fresh listing per cluster");
    assert!(cats[0].path.contains("h=index,status,health,docs.count,pri.store.size,store.size,creation.date"), "one column list with the volume collection's: {}", cats[0].path);
    assert!(cats[0].header("x-opaque-id").is_some_and(|v| v.contains("volume-indices")));
    let d = c.handle(json!({ "type": "REPORT_DOWNLOAD", "id": job["id"] })).await;
    let parts = unzip(d["base64"].as_str().unwrap());
    let wb = part(&parts, "xl/workbook.xml");
    assert!(wb.contains(r#"name="Totals""#) && wb.contains(r#"name="Production""#) && wb.contains(r#"name="Lost""#), "{wb}");
    let totals = part(&parts, "xl/worksheets/sheet1.xml");
    assert!(totals.contains(&format!("Total {} – {d1}", d1 - Duration::days(1))) && totals.contains("not measured") && totals.contains("did not answer: HTTP 401"), "{totals}");
    assert!(!totals.contains("secret"), "the error body never lands in the file");
    let prod = part(&parts, "xl/worksheets/sheet2.xml");
    assert!(prod.contains(&format!("logstash-linux-{}", dot(d1))) && prod.contains("No date in the name") && prod.contains("logstash-nodate"), "{prod}");
    assert!(!prod.contains("logstash-gone-2020.01.01"), "outside the period");
}

#[tokio::test]
async fn schedules_are_per_kind_and_the_daily_collection_runs_from_the_hosts_time() {
    let ms = elasticpro_core::report::period::month_so_far(today());
    let fx: Fixture = Arc::new(Mutex::new(ms.days().iter().map(|d| (format!("logstash-linux-{}", dot(*d)), rows(2, Some("C1"), None))).collect()));
    let es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-hosts-tick");
    // A schedule file from before 0.3.54: one object, the volume report's.
    std::fs::write(dir.join("report-schedule.json"), r#"{"enabled":false,"to":["a@example.com"],"schedule":"monthly","at":"07:30"}"#).unwrap();
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let v = c.handle(json!({ "type": "REPORT_SCHEDULE_GET" })).await;
    assert_eq!((v["kind"].as_str(), v["schedule"].as_str(), v["at"].as_str()), (Some("volume"), Some("monthly"), Some("07:30")), "{v}");
    let h = c.handle(json!({ "type": "REPORT_SCHEDULE_GET", "kind": "hosts" })).await;
    assert_eq!((h["enabled"].as_bool(), h["schedule"].as_str(), h["at"].as_str(), h["period"].as_str()), (Some(false), Some("daily"), Some("06:00"), Some("monthSoFar")), "{h}");
    assert!(h["config"]["fields"].as_array().unwrap().iter().any(|f| f == "ClientID"));
    assert_eq!((h["config"]["collectWindow"].as_str(), h["config"]["mailMaxMb"].as_u64()), (Some("05:00–07:00 (retry 08:00–09:00)"), Some(20)));
    assert!(h["config"].get("collectAt").is_none(), "the mail's `at` no longer times the collection: {h}");
    assert_eq!(h["nextPeriod"]["to"], ms.to.as_str());
    let i = c.handle(json!({ "type": "REPORT_SCHEDULE_GET", "kind": "indices" })).await;
    assert_eq!((i["at"].as_str(), i.get("sheets")), (Some("08:00"), None));
    let on = c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "kind": "indices", "enabled": true })).await;
    assert_eq!(on["kind"], "bad_request", "a mail is a person's decision: recipients first: {on}");
    let set = c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "kind": "indices", "enabled": true, "to": ["ops@example.com"], "at": "09:15" })).await;
    assert_eq!((set["ok"].as_bool(), set["at"].as_str()), (Some(true), Some("09:15")), "{set}");
    assert_eq!(c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "kind": "hosts", "sheets": ["daily"] })).await["kind"], "bad_request");
    let file: Value = serde_json::from_slice(&std::fs::read(dir.join("report-schedule.json")).unwrap()).unwrap();
    assert_eq!(file["volume"]["at"], "07:30", "the old schedule kept as the volume report's: {file}");
    assert_eq!(file["indices"]["to"], json!(["ops@example.com"]));
    assert_eq!(c.handle(json!({ "type": "REPORT_SCHEDULE_GET", "kind": "pie" })).await["kind"], "bad_request");

    // The daily collection: in the hosts window, 05:00–07:00 local (docs/JOBS.md "Windows"),
    // the month so far; never outside its windows.
    let local = |t: &str| chrono::NaiveDateTime::parse_from_str(&format!("{} {t}", chrono::Local::now().date_naive()), "%Y-%m-%d %H:%M").unwrap();
    assert!(c.hosts_tick_at(local("04:59")).await.is_empty());
    assert!(c.hosts_tick_at(local("12:00")).await.is_empty(), "nothing between the windows");
    assert_eq!(c.hosts_tick_at(local("05:00")).await, vec!["prod".to_string()]);
    for _ in 0..400 {
        let q = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": "monthSoFar", "limit": 1 })).await;
        if q["days"].as_array().is_some_and(|d| d.iter().all(|x| x["held"] == true)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let q = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": "monthSoFar", "limit": 1 })).await;
    assert!(q["days"].as_array().unwrap().iter().all(|x| x["held"] == true), "{q}");
    assert_eq!(q["total"], (ms.days().len() * 2) as u64);
    assert!(c.hosts_tick_at(local("05:30")).await.is_empty(), "nothing missing: nothing asked");

    // nextRunAt (review finding): a process that tried nothing itself (the core role; here a new
    // one without the worker's tries) and a fleet that lacks nothing — the next hosts window, not
    // "now".
    drop(c);
    std::fs::remove_file(dir.join("job-runs").join("hosts-tries.json")).ok();
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let next = c.hosts_next_at_for_tests(local("05:30")).unwrap();
    assert_eq!(next, local("05:00") + chrono::Duration::days(1), "nothing to fetch: tomorrow's hosts window");
}

/// A scheduled hosts mail never collects (review finding, owner's decision 2026-12-04): it asks no
/// cluster, and builds from the day files already held.
#[tokio::test]
async fn a_scheduled_hosts_mail_asks_no_cluster() {
    let (d1, d2) = (today() - Duration::days(1), today() - Duration::days(2));
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(2, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-hosts-scheduled");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let id = c.report_queue_scheduled_for_tests("hosts", vec!["prod".into()], &key(d2), &key(d1)).unwrap();
    let job = ended(&c, &id).await;
    assert_eq!(job["by"], "(schedule)", "{job}");
    assert_eq!(job["status"], "done", "it sends what is held: {job}");
    assert!(composites(&es).is_empty(), "a scheduled mail asked the cluster: {job}");
    assert!(!es.hits().iter().any(|h| h.path.starts_with("/_cat/indices")), "no listing either");
    // The job's notes name the days it lacks, per cluster.
    let w = job["warning"].as_str().unwrap_or_else(|| panic!("{job}"));
    assert!(w.contains("prod: a scheduled mail never asks the cluster") && w.contains(&format!("not collected: {}, {}", key(d2), key(d1))), "{w}");
}

/// A scheduled indices mail never asks a cluster (review, 2026-12-04): it sends the listing the
/// daily volume collection last read, saying when; with none held it says so. A person's run
/// still reads fresh.
#[tokio::test]
async fn a_scheduled_indices_mail_sends_the_listing_held() {
    let d1 = today() - Duration::days(1);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(3, None, None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-indices-scheduled");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "name": "Production", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let smtp = support::fake_smtp().await;
    let set = c.handle(json!({ "type": "MAIL_SETTINGS_SET", "host": "127.0.0.1", "port": smtp.port, "security": "none",
                               "auth": "none", "from": "ElasticPro <ep@example.com>" })).await;
    assert_eq!(set["ok"], true, "{set}");
    let to = c.handle(json!({ "type": "REPORT_SCHEDULE_SET", "kind": "indices", "to": ["ops@example.com"] })).await;
    assert_eq!(to["ok"], true, "{to}");
    let cats = || es.hits().iter().filter(|h| h.path.starts_with("/_cat/indices")).count();
    // Nothing held yet: the mail says so, and nothing is asked.
    let id = c.report_queue_scheduled_for_tests("indices", vec!["prod".into()], &key(d1), &key(d1)).unwrap();
    let job = ended(&c, &id).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(cats(), 0, "a scheduled mail asks no cluster");
    assert!(job["warning"].as_str().unwrap_or("").contains("no listing held"), "{job}");
    // The daily collection reads the list (its own request): from then on the mail has it.
    let r = c.handle(json!({ "type": "VOLUME_RUN" })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    for _ in 0..400 {
        let d = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod" })).await;
        if d["status"]["running"] == json!(false) && d["status"]["lastRunAt"].is_i64() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let read = cats();
    let id = c.report_queue_scheduled_for_tests("indices", vec!["prod".into()], &key(d1), &key(d1)).unwrap();
    let job = ended(&c, &id).await;
    assert_eq!((job["status"].as_str(), job["warning"].clone()), (Some("done"), Value::Null), "{job}");
    assert_eq!(cats(), read, "still nothing asked");
    let d = c.handle(json!({ "type": "REPORT_DOWNLOAD", "id": job["id"] })).await;
    let parts = unzip(d["base64"].as_str().unwrap());
    let prod = part(&parts, "xl/worksheets/sheet2.xml");
    assert!(prod.contains(&format!("logstash-linux-{}", dot(d1))), "the held listing's index: {prod}");
    // The mail says when the list was read, and names no source it cannot vouch for (review round 3).
    let mail = mail_text(smtp.mails.lock().unwrap().last().expect("the mail was sent"));
    assert!(mail.contains("Production: indices as listed at ") && mail.contains("(server time)"), "{mail}");
    assert!(!mail.contains("by the daily volume collection") && !mail.contains("Warning:"), "{mail}");

    // A listing older than 24 h: the job ends with a warning naming its time, and the mail ends with it.
    let file = find_file(&dir.0, "listing.json").expect("the listing is held");
    let mut held: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let old = elasticpro_core::fleet::now_ms() as i64 - 25 * 3_600_000;
    held["at"] = json!(old);
    std::fs::write(&file, held.to_string()).unwrap();
    let when = { use chrono::TimeZone; chrono::Local.timestamp_millis_opt(old).unwrap().format("%Y-%m-%d %H:%M").to_string() };
    let id = c.report_queue_scheduled_for_tests("indices", vec!["prod".into()], &key(d1), &key(d1)).unwrap();
    let job = ended(&c, &id).await;
    let w = job["warning"].as_str().unwrap_or_else(|| panic!("a stale listing warns: {job}"));
    assert!(w.contains(&format!("Production: the listing held is from {when} (server time), more than 24 h old")), "{w}");
    let mail = mail_text(smtp.mails.lock().unwrap().last().unwrap());
    assert!(mail.contains(&format!("Production: indices as listed at {when} (server time)")), "{mail}");
    assert!(mail.contains(&format!("Warning: Production: the listing held is from {when} (server time), more than 24 h old.")), "{mail}");
    // On top (review round 4): the warning comes before the listing a reader might take as current.
    let warned = mail.find("Warning: Production: the listing held").unwrap();
    assert!(warned < mail.find("Index store size").unwrap() && warned < mail.find("indices as listed at").unwrap(), "warning on top: {mail}");
    assert_eq!(cats(), read, "still nothing asked");

    // The cluster moved (review round 4): its listing was read from the old address, so it is not
    // sent as this cluster's — the job says why, and the new place is not asked either.
    let moved = cluster(Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(Plan::default()))).await;
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "name": "Production", "url": moved.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let id = c.report_queue_scheduled_for_tests("indices", vec!["prod".into()], &key(d1), &key(d1)).unwrap();
    let job = ended(&c, &id).await;
    let w = job["warning"].as_str().unwrap_or_else(|| panic!("a moved cluster's listing is not sent: {job}"));
    assert!(w.contains("the cluster's address or index pattern changed after this listing was read"), "{w}");
    assert!(!w.contains("no volume collection has read"), "a listing is held; that is not the reason: {w}");
    let mail = mail_text(smtp.mails.lock().unwrap().last().unwrap());
    assert!(!mail.contains("indices as listed at"), "nothing listed is sent as this cluster's: {mail}");
    assert!(moved.hits().is_empty(), "the new place is not asked: a scheduled mail never asks");
}

/// A file named `name` under `dir`, at any depth.
fn find_file(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
    }
    None
}

/// A mail as sent, its text parts readable: quoted-printable soft breaks joined and each
/// base64 part decoded, after the raw message.
fn mail_text(m: &str) -> String {
    let mut out = m.replace("=\r\n", "");
    let lines: Vec<&str> = m.split("\r\n").collect();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].eq_ignore_ascii_case("Content-Transfer-Encoding: base64") {
            while i < lines.len() && !lines[i].is_empty() {
                i += 1;
            }
            let mut b64 = String::new();
            while i < lines.len() && !lines[i].starts_with("--") {
                b64.push_str(lines[i].trim());
                i += 1;
            }
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
                out.push('\n');
                out.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        i += 1;
    }
    out
}

/// Two finished days of the month (d2, d1), a cluster that lists both, and hosts/retry windows set
/// the evening before and just after midnight, so the hosts window's place falls on UTC day d1
/// while its run, on the real clock, is given the days before today. `None` when the month or the
/// zone cannot give that.
/// The two hosts retry tests' setup: a cluster with d1 and d2, and a hosts window whose place falls
/// on UTC day d1 in this machine's zone, whatever it is — the window's local time is worked out
/// from it (review round 4: never a silent return). `want`: those of d1, d2 in the month so far
/// (on the 2nd, d2 is last month's and is not collected again).
struct Midnight { c: Arc<Core>, es: GaugedServer, plan: Arc<Mutex<Plan>>, _dir: TempDir, t: NaiveDate, d1: NaiveDate, place: chrono::NaiveDateTime, want: Vec<NaiveDate> }

async fn hosts_midnight_setup(tag: &str) -> Midnight {
    use chrono::{Datelike, TimeZone, Timelike};
    let t = today();
    let (d1, d2) = (t - Duration::days(1), t - Duration::days(2));
    let want: Vec<NaiveDate> = if t.day() == 2 { vec![d1] } else { vec![d1, d2] };
    // A UTC hour on d1 whose local time is on d1 too, 08:00–20:59: away from the retry window
    // (00:30–01:30) and the volume window, in any zone from UTC−12 to UTC+14.
    let place = (0..24).filter_map(|h| {
        let utc = d1.and_hms_opt(h, 0, 0).unwrap();
        let local = chrono::Local.from_utc_datetime(&utc).naive_local();
        (local.date() == d1 && (8..=20).contains(&local.hour())).then_some(local)
    }).next().expect("a local hour on UTC day d1 in this zone");
    let fx: Fixture = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(d1)), rows(2, Some("C1"), None)),
        (format!("logstash-linux-{}", dot(d2)), rows(2, Some("C1"), None)),
    ]));
    let plan = Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }));
    let es = cluster(fx, plan.clone()).await;
    let dir = TempDir::new(tag);
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let hm = |d: chrono::NaiveDateTime| d.format("%H:%M").to_string();
    let w = c.handle(json!({ "type": "JOB_SETTINGS_SET", "overall": { "windows": {
        "hosts": { "from": hm(place), "to": hm(place + Duration::minutes(90)) }, "retry": { "from": "00:30", "to": "01:30" } } } })).await;
    assert_eq!(w["ok"], true, "{w}");
    Midnight { c, es, plan, _dir: dir, t, d1, place, want }
}

fn at_on(d: NaiveDate, hm: &str) -> chrono::NaiveDateTime {
    chrono::NaiveDateTime::parse_from_str(&format!("{} {hm}", key(d)), "%Y-%m-%d %H:%M").unwrap()
}

/// The hosts retry window fetches what the hosts window's run was really given (review round 3,
/// 2026-12-04): the days before the UTC day on the clock when that run started, recorded then
/// (`ClusterState.hostsGiven`) — not worked out again from the window's place, which may fall on
/// the UTC day before. Here the run's place is on d1, it started (real clock) on today, so it was
/// given d1 too; it failed, and the retry window fetches d1 and d2.
#[tokio::test]
async fn the_hosts_retry_window_fetches_the_days_the_hosts_window_run_was_given() {
    let Midnight { c, es, plan, _dir, t, d1, place, want } = hosts_midnight_setup("report-hosts-retry-given").await;
    plan.lock().unwrap().cat_401 = true;
    assert_eq!(c.hosts_tick_at(place).await, vec!["prod".to_string()]);
    for _ in 0..400 {
        if hosts_runs(&c, "prod").await.iter().any(|r| r["endedAt"].is_u64()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(hosts_runs(&c, "prod").await.iter().all(|r| r["status"] != json!("completed")), "the hosts window's run did not go through");
    assert!(composites(&es).is_empty(), "nothing fetched in the hosts window");
    plan.lock().unwrap().cat_401 = false;
    assert_eq!(c.hosts_tick_at(at_on(t, "00:30")).await, vec!["prod".to_string()]);
    all_held(&c, "prod").await;
    let asked: Vec<String> = composites(&es).iter().map(|h| h.body.clone()).collect();
    for d in &want {
        assert!(asked.iter().any(|b| b.contains(&dot(*d))), "{d}: fetched in the retry");
    }
    assert!(want.contains(&d1) && asked.iter().any(|b| b.contains(&dot(d1))), "d1 was given to the hosts window's run (it started on UTC day {t}): fetched in the retry");
}

/// A cluster the hosts window never started this session (review round 3, item 8): the retry window
/// gives it its own days, as the hosts window would have — the month so far — and nothing more.
#[tokio::test]
async fn a_cluster_the_hosts_window_never_started_gets_its_month_so_far_in_the_retry() {
    let Midnight { c, es, t, want, _dir, .. } = hosts_midnight_setup("report-hosts-retry-never").await;
    assert_eq!(c.hosts_tick_at(at_on(t, "00:30")).await, vec!["prod".to_string()]);
    all_held(&c, "prod").await;
    let asked: Vec<String> = composites(&es).iter().map(|h| h.body.clone()).collect();
    assert!(want.iter().all(|d| asked.iter().any(|b| b.contains(&dot(*d)))), "the month so far: {want:?}");
    assert!(!asked.iter().any(|b| b.contains(&dot(t))), "never today, which is not over");
}

/// The hosts collection's next run for a caller who sees one cluster of three (security review
/// 2026-12-04): only that cluster counts. Here it is switched off and the two it does not see
/// lack days and are due now: the caller is given no time at all — none of the others', and not
/// the next hosts window's either, which would not run theirs (review round 4; JOBS_LIST says
/// "switched off for the clusters you see", tests/volume.rs).
#[tokio::test]
async fn the_hosts_next_run_counts_only_the_clusters_the_caller_sees() {
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(today() - Duration::days(1))), rows(2, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-hosts-next-seen");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "a", "url": es.url(), "collection": { "hosts": false } },
        { "id": "b", "url": es.url() }, { "id": "c", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let at = local_at("06:55");
    let all = c.hosts_next_at_for_tests(at).unwrap();
    assert!(all < local_at("05:00") + chrono::Duration::days(1), "b and c run before tomorrow's window: {all}");
    assert_eq!(c.hosts_next_at_seen_for_tests(at, &["a"]), None, "a alone, switched off: no time — not b's or c's, not the next window's");
    assert!(c.hosts_next_at_seen_for_tests(at, &["a", "b"]).is_some_and(|t| t < local_at("05:00") + chrono::Duration::days(1)), "b seen: its time");
}

/// One cluster answering 429 among two: its own controller halves, the other's does not, and the
/// governor's tick does not take one cluster for the fleet. Both answering 429: it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cluster_answering_429_shrinks_only_its_own_work_and_most_clusters_rejecting_halve_the_total() {
    let d1 = today() - Duration::days(1);
    let fx = || -> Fixture { Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(d1)), rows(2500, Some("C1"), Some("B1")))])) };
    for both in [false, true] {
        let busy = cluster(fx(), Arc::new(Mutex::new(Plan { throttle_pages: 3, page_delay_ms: 300, no_undated: true, ..Plan::default() }))).await;
        let other = Plan { throttle_pages: if both { 3 } else { 0 }, page_delay_ms: 300, no_undated: true, ..Plan::default() };
        let calm = cluster(fx(), Arc::new(Mutex::new(other))).await;
        let dir = TempDir::new("report-hosts-429");
        let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
        c.set_report_backoff_for_tests([0, 0, 0]);
        let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "busy", "url": busy.url() }, { "id": "calm", "url": calm.url() }] })).await;
        assert_eq!(p["ok"], true, "{p}");
        let r = c.handle(json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["busy", "calm"], "period": period(d1, d1) })).await;
        assert_eq!(r["ok"], true, "{r}");
        let id = r["jobs"][0]["id"].as_str().unwrap().to_string();
        // While it runs: after the 429s and a page of the other cluster, one governor tick.
        let throttled = |es: &GaugedServer| composites(es).len() >= 2;
        for _ in 0..400 {
            if throttled(&busy) && !composites(&calm).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let l = c.handle(json!({ "type": "JOBS_LIST" })).await;
        let alloc = &l["jobs"].as_array().unwrap().iter().find(|j| j["id"] == "report.run").unwrap()["state"]["allocation"];
        assert!(alloc["requests"].as_u64().is_some_and(|n| n >= 1), "a running job has its allocation: {alloc}");
        let v = c.governor_tick_at(elasticpro_core::fleet::now_ms());
        if both {
            assert_eq!((v["lastChange"]["reason"].clone(), v["lastChange"]["from"].clone(), v["total"].clone()),
                       (json!("cluster_rejecting"), json!(8), json!(4)), "every cluster in work rejecting: the fleet pushes back: {v}");
        } else {
            assert_ne!(v["lastChange"]["reason"], json!("cluster_rejecting"), "one cluster of two is that cluster's own: {v}");
        }
        let job = ended(&c, &id).await;
        assert_eq!(job["status"], "done", "{job}");
        let cl = &job["progress"]["clusters"];
        assert!(cl["busy"]["halvings"].as_u64().unwrap() >= 1, "the 429 cluster's controller halved: {cl}");
        if !both {
            assert_eq!(cl["calm"]["halvings"], json!(0), "the other cluster's did not: {cl}");
        }
    }
}

fn local_at(t: &str) -> chrono::NaiveDateTime {
    chrono::NaiveDateTime::parse_from_str(&format!("{} {t}", chrono::Local::now().date_naive()), "%Y-%m-%d %H:%M").unwrap()
}

async fn hosts_runs(c: &Arc<Core>, cluster: &str) -> Vec<Value> {
    let l = c.handle(json!({ "type": "JOBS_LIST", "jobId": "hosts.collect", "limit": 200 })).await;
    l["runs"].as_array().unwrap_or_else(|| panic!("{l}")).iter().filter(|r| r["clusters"] == json!([cluster])).cloned().collect()
}

async fn all_held(c: &Arc<Core>, id: &str) -> Value {
    for _ in 0..400 {
        let q = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": id, "period": "monthSoFar", "limit": 1 })).await;
        if q["days"].as_array().is_some_and(|d| d.iter().all(|x| x["held"] == true)) {
            return q;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": id, "period": "monthSoFar", "limit": 1 })).await
}

/// Per-cluster switches (docs/JOBS.md "Per-cluster switches"): a cluster whose hosts collection is
/// switched off is never asked — one `skipped` run a day says so, never a failure, and a person's
/// *Run now* skips it with the same words; a cluster with heavy-job hours 06–08 is not asked
/// outside them — one `deferred` run says until when — and runs once they open inside the
/// hosts window (the hours only narrow it, docs/JOBS.md "Windows").
#[tokio::test]
async fn a_switched_off_cluster_is_skipped_and_heavy_hours_across_midnight_hold_the_timer() {
    let ms = elasticpro_core::report::period::month_so_far(today());
    let fx: Fixture = Arc::new(Mutex::new(ms.days().iter().map(|d| (format!("logstash-linux-{}", dot(*d)), rows(2, Some("C1"), None))).collect()));
    let off_es = cluster(fx.clone(), Arc::new(Mutex::new(Plan::default()))).await;
    let night_es = cluster(fx, Arc::new(Mutex::new(Plan::default()))).await;
    let dir = TempDir::new("report-hosts-switches");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "off", "url": off_es.url(), "collection": { "hosts": false } },
        { "id": "night", "url": night_es.url(), "collection": { "heavyHours": { "from": 6, "to": 8 } } } ] })).await;
    assert_eq!(p["ok"], true, "{p}");
    // 05:30 and 05:31: both past their places in the hosts window's first half (05:00, 05:30).
    assert!(c.hosts_tick_at(local_at("05:30")).await.is_empty());
    assert!(c.hosts_tick_at(local_at("05:31")).await.is_empty());
    assert!(off_es.hits().is_empty() && night_es.hits().is_empty(), "nothing asked of either");
    let off = hosts_runs(&c, "off").await;
    assert_eq!(off.len(), 1, "one skipped run a day, not one a tick: {off:?}");
    assert_eq!(off[0]["status"], "skipped");
    assert!(off[0]["error"].as_str().unwrap_or("").contains("hosts collection switched off for this cluster (Edit cluster › Collection)"), "{}", off[0]);
    if !ms.days().is_empty() {
        let night = hosts_runs(&c, "night").await;
        assert_eq!(night.len(), 1, "one wait, however many ticks: {night:?}");
        assert_eq!(night[0]["status"], "deferred");
        assert!(night[0]["error"].as_str().unwrap_or("").contains("night waits for 06:00: heavy jobs only 06:00–08:00 for this cluster (Edit cluster › Collection)"), "{}", night[0]);
    }
    // A person's Run now is held by the switch too.
    let r = c.handle(json!({ "type": "JOB_RUN", "jobId": "hosts.collect", "clusterIds": ["off"] })).await;
    let why = r["skipped"].as_array().and_then(|a| a.first()).map(|s| s["reason"].clone()).unwrap_or(Value::Null);
    assert!(why.as_str().unwrap_or("").contains("switched off for this cluster"), "{r}");
    assert!(off_es.hits().is_empty());
    // 06:00, inside 06–08 and the hosts window: the night cluster runs; the switched-off one still does not.
    if !ms.days().is_empty() {
        assert_eq!(c.hosts_tick_at(local_at("06:00")).await, vec!["night".to_string()]);
        let q = all_held(&c, "night").await;
        assert!(q["days"].as_array().unwrap().iter().all(|x| x["held"] == true), "{q}");
        assert!(off_es.hits().is_empty());
    }
}

/// Shared reads (docs/VOLUME.md "Shared reads"): the hosts collection of a cluster uses the index
/// list and the field mapping its daily volume run read a moment before, instead of asking them
/// again — and collects exactly what it collects from its own.
#[tokio::test]
async fn the_hosts_collection_uses_the_list_and_mapping_the_daily_volume_run_just_read() {
    let ms = elasticpro_core::report::period::month_so_far(today());
    if ms.days().is_empty() {
        return; // the 1st of the month: no closed day to collect
    }
    let fx: Fixture = Arc::new(Mutex::new(ms.days().iter().map(|d| (format!("logstash-linux-{}", dot(*d)), rows(2, Some("C1"), None))).collect()));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-shared");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let cats = |es: &GaugedServer| es.hits().iter().filter(|h| h.path.starts_with("/_cat/indices/")).count();
    let caps = |es: &GaugedServer| es.hits().into_iter().filter(|h| h.path.contains("/_field_caps")).collect::<Vec<_>>();
    assert_eq!(c.volume_tick_at(local_at("03:00")).await, vec!["prod".to_string()]);
    for _ in 0..400 {
        let r = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3 })).await;
        if r["status"]["running"] == json!(false) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(cats(&es), 1, "the daily volume run read the list");
    let fc = caps(&es);
    assert_eq!(fc.len(), 1, "and the mapping, once");
    assert!(fc[0].path.contains("ClientID"), "the hosts collection's wider question: {}", fc[0].path);
    assert_eq!(c.hosts_tick_at(local_at("05:00")).await, vec!["prod".to_string()]);
    let q = all_held(&c, "prod").await;
    assert!(q["days"].as_array().unwrap().iter().all(|x| x["held"] == true), "{q}");
    assert_eq!(q["total"], (ms.days().len() * 2) as u64, "the same rows as from its own reads");
    assert_eq!(cats(&es), 1, "the hosts collection did not ask the list again");
    assert_eq!(caps(&es).len(), 1, "nor the mapping");
    assert!(!composites(&es).is_empty(), "its own pages it asked");
}

/* ---------------- round 3: a day file follows the daily record's rule, through the real runs ---------------- */

/// The daily volume run, through Refresh now, to its end: the daily record of each day.
async fn daily_record(c: &Arc<Core>) -> Value {
    let r = c.handle(json!({ "type": "VOLUME_RUN" })).await;
    assert_eq!(r["ok"], true, "{r}");
    for _ in 0..400 {
        let r = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3 })).await;
        if r["status"]["running"] == json!(false) {
            return r;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the daily run did not end");
}

fn daily_final(daily: &Value, d: NaiveDate) -> Option<bool> {
    daily["days"].as_array().unwrap().iter().find(|r| r["day"] == json!(key(d))).and_then(|r| r["final"].as_bool())
}

async fn hosts_day(c: &Arc<Core>, d: NaiveDate, again: bool) -> Value {
    let job = run(c, json!({ "type": "REPORT_RUN", "kind": "hosts", "clusterIds": ["prod"], "period": period(d, d), "collectAgain": again })).await;
    assert_eq!(job["status"], "done", "{job}");
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d, d), "limit": 10 })).await;
    v["days"].as_array().unwrap().iter().find(|x| x["day"] == json!(key(d))).cloned().unwrap_or_else(|| panic!("{v}"))
}

async fn primed(dir: &TempDir, es: &GaugedServer) -> Arc<Core> {
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    c.set_report_backoff_for_tests([0, 0, 0]);
    let p = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": es.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    c
}

/// The daily record read a day final on three indices; one is deleted; the day file collected
/// now has two. It is not final, and says why — by the indices' names, as the daily record compares.
#[tokio::test]
async fn a_day_file_lacking_an_index_the_daily_record_read_is_not_final() {
    let d3 = today() - Duration::days(3);
    let names: Vec<String> = ["a", "b", "c"].iter().map(|s| format!("logstash-{s}-{}", dot(d3))).collect();
    let fx: Fixture = Arc::new(Mutex::new(names.iter().map(|n| (n.clone(), rows(2, Some("C1"), None))).collect()));
    let es = cluster(fx.clone(), Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-r3-gone");
    let c = primed(&dir, &es).await;
    assert_eq!(daily_final(&daily_record(&c).await, d3), Some(true));
    fx.lock().unwrap().retain(|(n, _)| *n != names[2]);
    // A restart: the daily run's listing is shared with the hosts collection for two hours.
    drop(c);
    let c = primed(&dir, &es).await;
    let g = hosts_day(&c, d3, false).await;
    assert_eq!((g["held"].clone(), g["final"].clone(), g["notFinalCause"].clone()), (json!(true), json!(false), json!("gone")), "{g}");
}

/// A day the daily record has figures for, whose indices are all deleted since: no empty final
/// day file ("no index counts on this day") beside the record's figures; and a held day file with
/// rows is never overwritten by an empty one (Collect again).
#[tokio::test]
async fn no_empty_final_day_file_beside_a_daily_record_with_figures() {
    let (d4, d5) = (today() - Duration::days(4), today() - Duration::days(5));
    let (n4, n5) = (format!("logstash-a-{}", dot(d4)), format!("logstash-a-{}", dot(d5)));
    let fx: Fixture = Arc::new(Mutex::new(vec![(n4.clone(), rows(3, Some("C1"), None)), (n5.clone(), rows(3, Some("C1"), None))]));
    let es = cluster(fx.clone(), Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-r3-empty");
    let c = primed(&dir, &es).await;
    let daily = daily_record(&c).await;
    assert_eq!((daily_final(&daily, d4), daily_final(&daily, d5)), (Some(true), Some(true)), "{daily}");
    let g5 = hosts_day(&c, d5, false).await;
    assert_eq!((g5["final"].clone(), g5["rows"].clone()), (json!(true), json!(3)), "{g5}");
    fx.lock().unwrap().clear();
    drop(c);
    let c = primed(&dir, &es).await;
    let g4 = hosts_day(&c, d4, false).await;
    assert_eq!((g4["held"].clone(), g4["final"].clone(), g4["notFinalCause"].clone()), (json!(true), json!(false), json!("gone")), "{g4}");
    let g5 = hosts_day(&c, d5, true).await;
    assert_eq!(g5["rows"], json!(3), "the held rows stay: {g5}");
}

/// A day file of 0.3.103 (no `reach` in its header) is final read by an older version, said in
/// the core's words, as the daily record says it.
#[tokio::test]
async fn a_day_file_of_an_older_version_says_so() {
    use std::io::{Read, Write};
    let d3 = today() - Duration::days(3);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-a-{}", dot(d3)), rows(3, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-r3-older");
    let c = primed(&dir, &es).await;
    let g = hosts_day(&c, d3, false).await;
    assert_eq!((g["final"].clone(), g["readByOlder"].clone()), (json!(true), json!(false)), "{g}");
    let p = dir.join("volume").join("prod").join("hosts").join(format!("{}.json.gz", key(d3)));
    let mut s = String::new();
    flate2::read::MultiGzDecoder::new(std::fs::File::open(&p).unwrap()).read_to_string(&mut s).unwrap();
    let (first, rest) = s.split_once('\n').unwrap();
    let mut h: Value = serde_json::from_str(first).unwrap();
    let removed = h.as_object_mut().unwrap().remove("reach").or_else(|| h["header"].as_object_mut().and_then(|o| o.remove("reach")));
    assert!(removed.is_some(), "the header carries a reach: {first}");
    let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&p).unwrap(), flate2::Compression::default());
    gz.write_all(format!("{h}\n{rest}").as_bytes()).unwrap();
    gz.finish().unwrap();
    let v = c.handle(json!({ "type": "HOSTS_QUERY", "clusterId": "prod", "period": period(d3, d3), "limit": 10 })).await;
    let g = v["days"].as_array().unwrap().iter().find(|x| x["day"] == json!(key(d3))).cloned().unwrap();
    assert_eq!((g["final"].clone(), g["readByOlder"].clone()), (json!(true), json!(true)), "{g}");
    assert!(g["finalNote"].as_str().is_some_and(|t| t.contains("read by an older version")), "{g}");
}

/// A closed index split by time may hold documents of the day: the day file is not final, as the
/// daily record's day is not.
#[tokio::test]
async fn a_closed_index_split_by_time_keeps_the_day_file_from_being_final() {
    let d3 = today() - Duration::days(3);
    let fx: Fixture = Arc::new(Mutex::new(vec![(format!("logstash-a-{}", dot(d3)), rows(3, Some("C1"), None))]));
    let es = cluster(fx, Arc::new(Mutex::new(Plan { no_undated: true, closed_undated: true, ..Plan::default() }))).await;
    let dir = TempDir::new("report-hosts-r3-split-closed");
    let c = primed(&dir, &es).await;
    assert_eq!(daily_final(&daily_record(&c).await, d3), Some(false));
    let g = hosts_day(&c, d3, false).await;
    assert_eq!((g["held"].clone(), g["final"].clone(), g["notFinalCause"].clone()), (json!(true), json!(false), json!("closed")), "{g}");
    assert!(g["notFinalWhy"].as_str().is_some_and(|w| w.contains("split by time closed")), "{g}");
}
