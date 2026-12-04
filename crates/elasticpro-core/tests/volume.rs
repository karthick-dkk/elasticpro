//! The daily volume record through the real message API, against a fake cluster that
//! answers `_cat/indices`, `_field_caps` and the per-day aggregation search.
//!
//! `volume/*.rs` prove each rule on its own. These prove what only exists assembled:
//!
//!   * a finished day is searched once and never again; today is searched every run;
//!   * a day whose indices were deleted keeps its record and turns `live: false`;
//!   * a field the mapping does not have is `null`, never 0;
//!   * the Daily cards and the change against the average are the contract's figures;
//!   * Refresh now is once a minute per cluster;
//!   * nothing reaches the cluster before a run is due or asked for — counted in TCP
//!     accepts, not read off a return value;
//!   * and on hosted, every message needs a caller with the right role.

mod support;

use chrono::{Duration, NaiveDate, NaiveDateTime, Utc};
use elasticpro_core::auth::Edition;
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use support::{GaugedServer, TempDir, TestServer};

type Listing = Arc<Mutex<Vec<(String, u64)>>>;

fn today() -> NaiveDate {
    Utc::now().date_naive()
}
fn dot(d: NaiveDate) -> String {
    d.format("%Y.%m.%d").to_string()
}
fn dash(d: NaiveDate) -> String {
    d.format("%Y-%m-%d").to_string()
}

/// A cluster with day indices. `with_event` decides whether the mapping has
/// `event_logsize`; documents per index are its primary size, so shares are easy to read.
/// An index without a day in its name has no documents in the kept months.
async fn cluster(listing: Listing, with_event: bool) -> TestServer {
    cluster_split(listing, with_event, vec![]).await
}

/// As `cluster`, with documents in indices split by time: `(index, YYYY-MM-DD, docs)`.
/// Searches come as the legacy format sends them (the day in the path) or as an index
/// pattern does (the indices, and the time-split ones' day, in the query).
async fn cluster_split(listing: Listing, with_event: bool, split: Vec<(String, String, u64)>) -> TestServer {
    cluster_with(listing, with_event, split, None).await
}

/// As `cluster_split`, answering `_cat/thread_pool/search` too: one node, its search queue 900
/// of 1000 while `pressed`, else empty.
async fn cluster_with(listing: Listing, with_event: bool, split: Vec<(String, String, u64)>, pressed: Option<Arc<AtomicBool>>) -> TestServer {
    TestServer::with(move |hit| {
        if let (Some(p), true) = (&pressed, hit.path.starts_with("/_cat/thread_pool/search")) {
            let queue = if p.load(Ordering::SeqCst) { 900 } else { 0 };
            return (200, json!([{ "node_name": "n1", "active": "0", "queue": queue.to_string(), "queue_size": "1000", "rejected": "0" }]).to_string());
        }
        let all = listing.lock().unwrap().clone();
        if hit.path.starts_with("/_cat/indices/") {
            let rows: Vec<Value> = all.iter().map(|(n, pri)| json!({
                "index": n, "status": "open", "docs.count": pri.to_string(),
                "pri.store.size": pri.to_string(), "store.size": (pri * 2).to_string(),
            })).collect();
            return (200, Value::Array(rows).to_string());
        }
        if hit.path.contains("/_field_caps") {
            let mut fields = json!({
                "tag1": { "keyword": { "type": "keyword", "searchable": true, "aggregatable": true } },
                "sub_size": { "long": { "type": "long", "searchable": true, "aggregatable": true } },
                "@timestamp": { "date": { "type": "date", "searchable": true, "aggregatable": true } },
            });
            if with_event {
                fields["event_logsize"] = json!({ "long": { "type": "long", "searchable": true, "aggregatable": true } });
            }
            return (200, json!({ "indices": [], "fields": fields }).to_string());
        }
        if let Some(names) = support::histogram_indices(hit) {
            let mut days: Vec<&String> = split.iter().filter(|(n, _, c)| names.contains(n) && *c > 0).map(|(_, d, _)| d).collect();
            days.sort();
            days.dedup();
            let buckets: Vec<Value> = days.iter().map(|d| json!({ "key_as_string": d, "key": 0, "doc_count": 1 })).collect();
            return (200, json!({ "hits": { "total": { "value": 0 } }, "aggregations": { "days": { "buckets": buckets } } }).to_string());
        }
        type Asked = (Vec<String>, Vec<(String, u64)>);
        let asked: Option<Asked> = match hit.path.strip_prefix("/logstash-*-") {
            Some(rest) => {
                let day = rest.split('/').next().unwrap_or("").to_string();
                Some((all.iter().filter(|(n, _)| n.ends_with(&day)).map(|(n, _)| n.clone()).collect(), vec![]))
            }
            None => support::day_search(hit).map(|s| {
                let day = s.day.unwrap_or_default();
                let counted = split.iter().filter(|(n, d, _)| s.split.contains(n) && *d == day).map(|(n, _, c)| (n.clone(), *c)).collect();
                (s.dated, counted)
            }),
        };
        if let Some((dated, counted)) = asked {
            let mut mine: Vec<(String, u64)> = all.iter().filter(|(n, _)| dated.contains(n)).cloned().collect();
            mine.extend(counted);
            let docs: u64 = mine.iter().map(|(_, p)| *p).sum();
            let buckets: Vec<Value> = mine.iter().map(|(n, p)| json!({
                "key": n, "doc_count": p, "sub": { "value": (*p / 10) as f64 }, "ev": { "value": (*p * 3) as f64 },
                "ev_n": { "value": p }, "sub_n": { "value": p },
            })).collect();
            return (200, json!({ "hits": { "total": { "value": docs, "relation": "eq" } }, "aggregations": {
                "sub": { "value": (docs / 10) as f64 }, "ev": { "value": (docs * 3) as f64 },
                "by_index": { "sum_other_doc_count": 0, "buckets": buckets },
                "f_tag": { "sum_other_doc_count": docs - docs / 2, "buckets": [
                    { "key": "fw", "doc_count": docs / 2, "sub": { "value": 1.0 } },
                ] },
                "m_tag": { "doc_count": 0, "sub": { "value": 0.0 } },
            } }).to_string());
        }
        (404, r#"{"error":"not here"}"#.into())
    })
    .await
}

/// Searches for day `d`: the legacy format names it in the path, the pattern in the query.
fn searches_for(srv: &TestServer, d: NaiveDate) -> usize {
    srv.hits().iter().filter(|h| h.path.contains("/_search")
        && (h.path.contains(&dot(d)) || support::day_search(h).is_some_and(|s| s.dated.iter().any(|n| n.contains(&dot(d))) || s.day == Some(dash(d)))))
        .count()
}

async fn portable(dir: &TempDir, url: &str) -> Arc<Core> {
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let r = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [{ "id": "prod", "url": url }] })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    c
}

/// Wait for the cluster's run to finish, through the status the page reads.
async fn settle(c: &Arc<Core>, id: &str) -> Value {
    for _ in 0..200 {
        let r = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": id, "days": 14, "avgDays": 3 })).await;
        if r["status"]["running"] == json!(false) {
            return r;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the run did not finish");
}

fn row(daily: &Value, d: NaiveDate) -> &Value {
    daily["days"].as_array().unwrap().iter().find(|r| r["day"] == dash(d)).unwrap_or_else(|| panic!("no row for {d}: {daily}"))
}

fn local(d: NaiveDate, hhmm: &str) -> NaiveDateTime {
    NaiveDateTime::parse_from_str(&format!("{} {hhmm}", dash(d)), "%Y-%m-%d %H:%M").unwrap()
}

#[tokio::test]
async fn finished_days_once_today_every_run_and_a_deleted_day_is_kept() {
    let t = today();
    let (d1, d2, d3) = (t - Duration::days(1), t - Duration::days(2), t - Duration::days(3));
    let listing: Listing = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(t)), 1000),
        (format!("logstash-linux-{}", dot(d1)), 200),
        (format!("logstash-win-dc-{}", dot(d1)), 100),
        (format!("logstash-linux-{}", dot(d2)), 200),
        (format!("logstash-linux-{}", dot(d3)), 100),
        ("logstash-linux-2026.10".into(), 7),
    ]));
    let srv = cluster(listing.clone(), false).await;
    let dir = TempDir::new("volume-runs");
    let c = portable(&dir, &srv.url()).await;

    // First run: Refresh now.
    let r = c.handle(json!({ "type": "VOLUME_RUN" })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    settle(&c, "prod").await;
    for d in [t, d1, d2, d3] {
        assert_eq!(searches_for(&srv, d), 1, "{d} searched once on the first run");
    }
    // The built-in pattern logstash-*: the pattern in the path, the day's indices in the query.
    let search = srv.hits().into_iter().find(|h| support::day_search(h).is_some()).unwrap();
    assert!(search.path.starts_with("/logstash-*/_search?ignore_unavailable=true&allow_no_indices=true"), "{}", search.path);
    // A closed day goes with the request cache; today never (0.3.81).
    for h in srv.hits().iter().filter(|h| support::day_search(h).is_some()) {
        let is_today = support::day_search(h).is_some_and(|s| s.day == Some(dash(t)) || s.dated.iter().any(|n| n.contains(&dot(t))));
        assert_eq!(h.path.contains("request_cache=true"), !is_today, "{} {}", h.path, h.body);
    }
    assert_eq!(search.header("x-opaque-id").map(|v| v.contains("volume-daily")), Some(true), "origin volume-daily in the request log");
    let body: Value = serde_json::from_str(&search.body).unwrap();
    assert!(body["aggs"].get("ev").is_none(), "event_logsize is not mapped: no ev agg: {body}");
    assert_eq!(body["aggs"]["sub"], json!({ "sum": { "field": "sub_size" } }));
    assert_eq!(body["aggs"]["f_tag"]["terms"], json!({ "field": "tag1", "size": 25, "shard_size": 500 }));

    // Refresh now again, at once: too soon.
    let again = c.handle(json!({ "type": "VOLUME_RUN", "clusterIds": ["prod"] })).await;
    assert_eq!(again["tooSoon"], json!(["prod"]), "{again}");
    assert_eq!(again["started"], json!([]));

    // The oldest day's indices are deleted; the timer runs the next scheduled run.
    listing.lock().unwrap().retain(|(n, _)| !n.ends_with(&dot(d3)));
    let before = srv.connections();
    assert!(c.volume_tick_at(local(t, "05:59")).await.is_empty(), "before collectAt: not due");
    assert_eq!(srv.connections(), before, "a tick that is not due sends nothing");
    assert_eq!(c.volume_tick_at(local(t, "06:00")).await, vec!["prod".to_string()]);
    let daily = settle(&c, "prod").await;
    assert_eq!(searches_for(&srv, t), 2, "today is searched every run");
    assert_eq!(searches_for(&srv, d1), 2, "yesterday is not final until 24 h after it ended: read again");
    for d in [d2, d3] {
        assert_eq!(searches_for(&srv, d), 1, "{d} was final: not searched again");
    }
    assert!(c.volume_tick_at(local(t, "09:00")).await.is_empty(), "no repeat the same local day");

    // What the record says now.
    let gone = row(&daily, d3);
    assert_eq!(gone["live"], false, "{gone}");
    assert_eq!((gone["priBytes"].as_u64(), gone["docs"].as_u64()), (Some(100), Some(100)), "kept as measured");
    assert_eq!(row(&daily, d2)["final"], true);
    assert_eq!(row(&daily, d1)["final"], false, "read less than 24 h after it ended");
    assert!(row(&daily, d1)["readAt"].is_i64() && row(&daily, d1)["notes"].to_string().contains("not final"), "{}", row(&daily, d1));
    assert_eq!(row(&daily, t)["final"], false);
    assert_eq!(row(&daily, d1)["indices"], 2);
    // Not measured is null, never 0.
    assert_eq!(row(&daily, d1)["eventBytes"], Value::Null, "{}", row(&daily, d1));
    assert_eq!(row(&daily, d1)["subBytes"], 30);
    assert_eq!(daily["cards"]["eventBytes30"]["value"], Value::Null);
    assert_eq!(daily["skipped"], json!([]), "a pattern skips nothing it matches");
    assert_eq!(daily["timeSplit"], 1, "logstash-linux-2026.10 has no day in its name: split by time");
    assert_eq!(daily["matched"], 5, "d3's index is gone");
    assert_eq!(daily["sources"], json!(["linux", "win-dc"]));

    // The cards and the change against the average (avgDays 3).
    assert_eq!(daily["cards"]["yesterday"], json!({ "day": dash(d1), "value": 300, "changeVsAvgPct": 100.0, "final": false }),
               "300 against the two days before it, (200 + 100) / 2");
    // The totals row: what the shown rows add up to, unmeasured event bytes still null.
    assert_eq!(daily["totals"]["eventBytes"], Value::Null, "{}", daily["totals"]);
    assert_eq!(daily["totals"]["days"], daily["days"].as_array().unwrap().len());
    assert_eq!(daily["cards"]["average"]["value"], 200, "(300 + 200 + 100) / 3");
    assert_eq!(daily["cards"]["average"]["daysWithData"], 3);
    // The month's finished days; today (1000) beside them. On the 1st there is none: not measured.
    let month: u64 = [(d1, 300u64), (d2, 200), (d3, 100)].iter()
        .filter(|(d, _)| d.format("%Y-%m").to_string() == t.format("%Y-%m").to_string()).map(|(_, v)| v).sum();
    assert_eq!(daily["cards"]["monthSoFar"]["value"], if month > 0 { serde_json::json!(month) } else { Value::Null });
    assert_eq!(daily["cards"]["monthSoFar"]["todayValue"], 1000);
    let r1 = row(&daily, d1);
    assert_eq!((r1["basis"].as_u64(), r1["avg"].as_u64(), r1["changeVsAvgPct"].as_f64()), (Some(300), Some(150), Some(100.0)),
               "d1 against the mean of d2 and d3: {r1}");
    assert_eq!(row(&daily, d3)["changeVsAvgPct"], Value::Null, "no earlier day");
    assert_eq!(r1["top"]["tag"], json!({ "value": "fw", "docs": 150, "share": 0.5 }));

    // A source filter: that source's totals, no top values.
    let win = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3, "source": "win-dc" })).await;
    assert_eq!(win["days"].as_array().unwrap().len(), 1);
    assert_eq!((win["days"][0]["priBytes"].as_u64(), win["days"][0]["docs"].as_u64()), (Some(100), Some(100)));
    assert_eq!(win["days"][0]["top"]["tag"], Value::Null);
    assert_eq!(win["topAvailable"], false);

    // Months, from state.json; the all-cluster view; a breakdown.
    let m = c.handle(json!({ "type": "VOLUME_MONTHLY", "clusterId": "prod" })).await;
    let days_in: u64 = m["months"].as_array().unwrap().iter().map(|r| r["daysWithData"].as_u64().unwrap()).sum();
    assert_eq!(days_in, 3, "the finished days; today is in no month row: {m}");
    let kept: u64 = m["months"].as_array().unwrap().iter().map(|r| r["keptDays"].as_u64().unwrap()).sum();
    assert_eq!(kept, 1);
    let all = c.handle(json!({ "type": "VOLUME_MONTHLY_ALL" })).await;
    assert_eq!(all["clusters"][0]["clusterId"], "prod", "{all}");
    let b = c.handle(json!({ "type": "VOLUME_BREAKDOWN", "clusterId": "prod", "field": "tag", "from": dash(d3), "to": dash(t) })).await;
    assert_eq!(b["ok"], true, "{b}");
    assert_eq!(b["rows"][0]["value"], "fw");
    assert_eq!(b["rows"][0]["docs"], (1000 + 300 + 200 + 100) / 2);
    assert_eq!(b["totals"]["estPriBytes"], 1600, "the estimate adds up to the primary size");
    let bad = c.handle(json!({ "type": "VOLUME_BREAKDOWN", "clusterId": "prod", "field": "nope" })).await;
    assert_eq!(bad["kind"], "bad_request");

    // The files: gzipped months and a state.json, 0600.
    let cdir = dir.join("volume").join("prod");
    assert!(cdir.join("state.json").is_file());
    assert!(cdir.join(format!("{}.json.gz", t.format("%Y-%m"))).is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(cdir.join("state.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_measured_event_field_is_summed() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(t - Duration::days(1))), 400)]));
    let srv = cluster(listing, true).await;
    let dir = TempDir::new("volume-event");
    let c = portable(&dir, &srv.url()).await;
    let check = c.handle(json!({ "type": "VOLUME_FIELDS_CHECK", "clusterId": "prod" })).await;
    assert_eq!(check["indices"]["match"], 1, "{check}");
    let ev = check["rows"].as_array().unwrap().iter().find(|r| r["key"] == "eventSize").unwrap().clone();
    assert_eq!(ev["resolved"], "event_logsize");
    let host = check["rows"].as_array().unwrap().iter().find(|r| r["key"] == "sourceHost").unwrap().clone();
    assert_eq!(host["resolved"], Value::Null);
    assert!(host["note"].as_str().unwrap().contains("not in the mapping"), "{host}");

    c.handle(json!({ "type": "VOLUME_RUN" })).await;
    let daily = settle(&c, "prod").await;
    assert_eq!(row(&daily, t - Duration::days(1))["eventBytes"], 1200);
    assert_eq!(daily["cards"]["eventBytes30"]["value"], 1200);
    // The local record's newest day, so an empty window can say where the record ends.
    assert_eq!(daily["newestDay"], json!(dash(t - Duration::days(1))), "{daily}");
}

/// A day whose search a proxy or jump host turned away (502/503/504) or that timed out is
/// asked again within the run — three tries in all — instead of waiting for the next run; a
/// refusal that will not pass (a 400) is not.
#[tokio::test]
async fn a_day_search_that_may_pass_is_tried_again_in_the_run() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let t = today();
    let (good, bad) = (t - Duration::days(1), t - Duration::days(2));
    let names = [format!("logstash-linux-{}", dot(good)), format!("logstash-linux-{}", dot(bad))];
    let turned_away = Arc::new(AtomicUsize::new(0));
    let ta = turned_away.clone();
    let srv = TestServer::with(move |hit| {
        if hit.path.starts_with("/_cat/indices/") {
            let rows: Vec<Value> = names.iter().map(|n| json!({ "index": n, "status": "open", "docs.count": "10",
                "pri.store.size": "10", "store.size": "20" })).collect();
            return (200, Value::Array(rows).to_string());
        }
        if hit.path.contains("/_field_caps") {
            return (200, json!({ "indices": [], "fields": {
                "event_logsize": { "long": { "type": "long", "searchable": true, "aggregatable": true } } } }).to_string());
        }
        if let Some(s) = support::day_search(hit) {
            if s.dated.iter().any(|n| n.ends_with(&dot(bad))) {
                return (400, r#"{"error":"bad query"}"#.into());
            }
            // The first ask for `good` is turned away by the proxy; the second goes through.
            if ta.fetch_add(1, Ordering::SeqCst) == 0 {
                return (503, "<html>503 Service Temporarily Unavailable</html>".into());
            }
            let buckets: Vec<Value> = s.dated.iter().map(|n| json!({ "key": n, "doc_count": 10, "ev": { "value": 30.0 } })).collect();
            return (200, json!({ "hits": { "total": { "value": 10, "relation": "eq" } }, "aggregations": {
                "ev": { "value": 30.0 }, "by_index": { "sum_other_doc_count": 0, "buckets": buckets } } }).to_string());
        }
        (404, r#"{"error":"not here"}"#.into())
    })
    .await;
    let dir = TempDir::new("volume-retry");
    let c = portable(&dir, &srv.url()).await;
    let r = c.handle(json!({ "type": "VOLUME_RUN" })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    assert!(r["runId"].is_string(), "the run's id, for following it in JOBS_LIST: {r}");
    let mut daily = Value::Null;
    for _ in 0..600 {
        daily = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3 })).await;
        if daily["status"]["running"] == json!(false) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(daily["status"]["running"], json!(false), "the run did not finish: {daily}");
    assert_eq!(searches_for(&srv, good), 2, "turned away once, asked again in the same run");
    assert_eq!(row(&daily, good)["final"], json!(false), "yesterday, read less than 24 h after it ended: {daily}");
    assert_eq!(row(&daily, good)["eventBytes"], json!(30));
    assert_eq!(searches_for(&srv, bad), 1, "a 400 will not pass: not asked again");
    let e = row(&daily, bad)["error"].as_str().unwrap_or_default().to_string();
    assert!(e.contains("asked again on the next run") && !e.contains("tries"), "{e}");
}

/// A clusters file (here: the desktop message) that names only the legacy `indexFormat`
/// keeps the requests it always sent: the day's indices by name in the path, the names
/// that do not fit skipped, nothing split by time.
#[tokio::test]
async fn the_legacy_index_format_keeps_its_requests() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(t - Duration::days(1))), 400),
        ("logstash-linux-2026.10".into(), 7),
    ]));
    let srv = cluster(listing, true).await;
    let dir = TempDir::new("volume-legacy");
    let c = portable(&dir, &srv.url()).await;
    let volume = json!({ "defaults": { "indexFormat": "logstash-*-YYYY.MM.DD" } });
    let s = c.handle(json!({ "type": "VOLUME_SETTINGS", "clusterId": "prod", "volume": volume })).await;
    assert_eq!(s["patternSource"], "format", "{s}");
    let r = c.handle(json!({ "type": "VOLUME_RUN", "clusterIds": ["prod"], "volume": volume })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    let daily = settle(&c, "prod").await;
    let hits = srv.hits();
    assert!(hits.iter().any(|h| h.path == "/_cat/indices/logstash-*-*?format=json&bytes=b&h=index,status,health,docs.count,pri.store.size,store.size"));
    let search = hits.iter().find(|h| h.path.contains("/_search")).unwrap();
    assert_eq!(search.path, format!("/logstash-*-{}/_search?ignore_unavailable=true&allow_no_indices=true&request_cache=true", dot(t - Duration::days(1))),
               "yesterday is closed: the request cache");
    assert!(!search.body.contains("\"query\""), "no query: the day is the path, as before");
    assert!(!hits.iter().any(|h| h.body.contains("date_histogram")), "nothing split by time");
    assert_eq!(daily["skipped"], json!(["logstash-linux-2026.10"]));
    assert_eq!(row(&daily, t - Duration::days(1))["priBytes"], 400);
}

/// An index without a day in its name is counted per UTC day of its time field: one
/// histogram finds the days, each day's search counts them; documents and event bytes are
/// measured, the size of such a day is not (null, never 0, never shared out).
#[tokio::test]
async fn an_index_without_a_date_is_split_by_its_time_field() {
    let t = today();
    let (d1, d2) = (t - Duration::days(1), t - Duration::days(2));
    let listing: Listing = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(d1)), 400),
        ("logstash-app".into(), 9999),
    ]));
    let srv = cluster_split(listing, true, vec![
        ("logstash-app".into(), dash(d1), 100),
        ("logstash-app".into(), dash(d2), 50),
    ]).await;
    let dir = TempDir::new("volume-split");
    let c = portable(&dir, &srv.url()).await;
    let check = c.handle(json!({ "type": "VOLUME_FIELDS_CHECK", "clusterId": "prod" })).await;
    assert_eq!((check["indices"]["dated"].as_u64(), check["indices"]["timeSplit"].as_u64()), (Some(1), Some(1)), "{check}");
    assert_eq!(check["timeField"]["resolved"], true, "{check}");
    c.handle(json!({ "type": "VOLUME_RUN" })).await;
    let daily = settle(&c, "prod").await;
    assert_eq!(daily["status"]["lastError"], Value::Null, "{}", daily["status"]);
    let histograms = srv.hits().iter().filter(|h| support::histogram_indices(h).is_some()).count();
    assert_eq!(histograms, 1, "one histogram per run");
    // d1: dated in full (400) and 100 time-split documents; its size is not the day's.
    let r1 = row(&daily, d1);
    assert_eq!((r1["docs"].as_u64(), r1["eventBytes"].as_u64()), (Some(500), Some(1500)), "{r1}");
    assert_eq!((r1["priBytes"].clone(), r1["unmeasuredSizeIndices"].as_u64(), r1["indices"].as_u64()), (Value::Null, Some(1), Some(2)));
    assert_eq!(r1["final"], false, "yesterday: not final yet");
    // d2: only time-split documents.
    let r2 = row(&daily, d2);
    assert_eq!((r2["docs"].as_u64(), r2["priBytes"].clone(), r2["totalBytes"].clone()), (Some(50), Value::Null, Value::Null), "{r2}");
    assert_eq!(daily["totals"]["sizeUnmeasuredDays"], 2);
    // The source of an undated index is its name less the pattern's prefix.
    assert_eq!(daily["sources"], json!(["app", "linux"]));
    let app = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3, "source": "app" })).await;
    assert_eq!(app["days"].as_array().unwrap().len(), 2, "{app}");
    // Finished days are not asked again; the histogram is (it is how new days are found).
    let before = searches_for(&srv, d2);
    c.volume_tick_at(local(t, "06:00")).await;
    settle(&c, "prod").await;
    assert_eq!(searches_for(&srv, d2), before, "d2 was final");
}

/// The Config card's pattern preview: an admin's (a limited admin's only on their
/// clusters), one names-only `_cat/indices` request as a person, matching nothing is an answer.
#[tokio::test]
async fn the_pattern_preview_counts_what_a_pattern_would_match() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new(vec![
        (format!("logstash-linux-{}", dot(t)), 1), ("logstash-app".into(), 1),
    ]));
    let srv = cluster(listing, true).await;
    let dir = TempDir::new("volume-preview");
    let c = portable(&dir, &srv.url()).await;
    let r = c.handle(json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "prod", "indexPattern": "logstash-*" })).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!((r["matched"].as_u64(), r["dated"].as_u64(), r["undated"].as_u64()), (Some(2), Some(1), Some(1)));
    assert_eq!((r["datedExample"].clone(), r["undatedExample"].clone()), (json!(format!("logstash-linux-{}", dot(t))), json!("logstash-app")));
    let hit = srv.hits().into_iter().find(|h| h.path.starts_with("/_cat/indices/logstash-*")).unwrap();
    assert_eq!(hit.path, "/_cat/indices/logstash-*?format=json&h=index");
    assert!(hit.header("x-opaque-id").is_some_and(|v| v.contains("volume-pattern-check")), "a person asked");
    let time = c.handle(json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "prod", "indexPattern": "logstash-*", "dayFrom": "time" })).await;
    assert_eq!((time["dated"].as_u64(), time["undated"].as_u64()), (Some(0), Some(2)));
    let bad = c.handle(json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "prod", "indexPattern": "a b" })).await;
    assert_eq!(bad["kind"], "bad_request", "{bad}");
    let unknown = c.handle(json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "nope", "indexPattern": "x-*" })).await;
    assert_eq!(unknown["ok"], false, "{unknown}");
    // Elasticsearch refusing: ok false with the reason.
    let down = TestServer::with(|_| (500, r#"{"error":{"type":"x","reason":"broken"}}"#.into())).await;
    let dir2 = TempDir::new("volume-preview-down");
    let c2 = portable(&dir2, &down.url()).await;
    let e = c2.handle(json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "prod", "indexPattern": "x-*" })).await;
    assert_eq!(e["ok"], false, "{e}");
    assert!(e["message"].as_str().unwrap().starts_with("_cat/indices:"), "{e}");
}

#[tokio::test]
async fn nothing_is_sent_before_a_run_is_due_or_asked() {
    let listing: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(today())), 1)]));
    let srv = cluster(listing, true).await;
    let dir = TempDir::new("volume-quiet");
    let c = portable(&dir, &srv.url()).await;
    let start = srv.connections();
    // Reading the record, the settings and the layouts never asks the cluster.
    for m in [
        json!({ "type": "VOLUME_SETTINGS", "clusterId": "prod" }),
        json!({ "type": "VOLUME_DAILY", "clusterId": "prod" }),
        json!({ "type": "VOLUME_MONTHLY", "clusterId": "prod" }),
        json!({ "type": "VOLUME_MONTHLY_ALL" }),
        json!({ "type": "VOLUME_BREAKDOWN", "clusterId": "prod", "field": "tag" }),
        json!({ "type": "VOLUME_LAYOUT_GET" }),
    ] {
        let r = c.handle(m.clone()).await;
        assert_eq!(r["ok"], true, "{m} -> {r}");
    }
    // A tick before collectAt, with a collectAt the message cannot change on the timer.
    assert!(c.volume_tick_at(local(today(), "00:00")).await.is_empty());
    assert_eq!(srv.connections(), start, "nothing reached the cluster");

    let daily = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod" })).await;
    assert_eq!(daily["status"]["lastRunAt"], Value::Null);
    assert_eq!(daily["status"]["running"], false);
    assert_eq!(daily["status"]["nextRunAt"], Value::Null, "portable has no timer, so no next run");
    assert_eq!(daily["days"], json!([]));
    assert_eq!(daily["cards"]["yesterday"]["value"], Value::Null, "no record is not 0");
    let s = c.handle(json!({ "type": "VOLUME_SETTINGS", "clusterId": "prod",
                             "volume": { "defaults": { "topValues": 40 }, "cluster": { "collectAt": "07:15" } } })).await;
    assert_eq!(s["source"], "message", "no config file: the message's settings");
    assert_eq!((s["settings"]["topValues"].as_u64(), s["settings"]["collectAt"].as_str()), (Some(40), Some("07:15")));
    assert_eq!(c.handle(json!({ "type": "VOLUME_SETTINGS" })).await["source"], "builtin");
}

#[tokio::test]
async fn the_shared_layout_is_validated_and_kept() {
    let dir = TempDir::new("volume-layout");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let r = c.handle(json!({ "type": "VOLUME_LAYOUT_SET", "table": "daily",
                             "layout": { "order": ["docs", "day"], "hidden": ["subBytes"], "labels": { "docs": "Events" } } })).await;
    assert_eq!(r["ok"], true, "{r}");
    let g = c.handle(json!({ "type": "VOLUME_LAYOUT_GET" })).await;
    assert_eq!(g["layouts"]["daily"]["order"][0], "docs");
    assert_eq!(g["layouts"]["daily"]["hidden"], json!(["subBytes"]));
    assert_eq!(g["layouts"]["daily"]["labels"], json!({ "docs": "Events" }));
    assert_eq!(g["layouts"]["monthly"]["order"][0], "month", "untouched table: its defaults");
    for bad in [
        json!({ "table": "weekly", "layout": {} }),
        json!({ "table": "daily", "layout": { "order": ["day", "nope"] } }),
        json!({ "table": "monthly", "layout": { "hidden": ["topTag"] } }),
        json!({ "table": "daily", "layout": { "labels": { "docs": "x".repeat(61) } } }),
        json!({ "table": "daily", "layout": { "labels": { "docs": "a\nb" } } }),
        json!({ "table": "capacity", "layout": { "order": ["perDay", "cluster"] } }),
        json!({ "table": "capacity", "layout": { "hidden": ["cluster"] } }),
        json!({ "table": "overview", "layout": { "hidden": ["priBytes"] } }),
    ] {
        let mut m = bad.clone();
        m["type"] = json!("VOLUME_LAYOUT_SET");
        assert_eq!(c.handle(m).await["kind"], "bad_request", "{bad}");
    }
    // The Reports tables (0.3.53): capacity and overview, cluster locked first.
    let cap = c.handle(json!({ "type": "VOLUME_LAYOUT_SET", "table": "capacity",
                               "layout": { "order": ["cluster", "backupDisk", "perDay"], "hidden": ["buffered"], "labels": { "perDay": "Per day (avg 7)" } } })).await;
    assert_eq!(cap["ok"], true, "{cap}");
    assert_eq!(cap["layouts"]["capacity"]["order"][1], "backupDisk");
    assert_eq!(cap["layouts"]["capacity"]["hidden"], json!(["buffered"]));
    let ov = c.handle(json!({ "type": "VOLUME_LAYOUT_SET", "table": "overview", "layout": { "hidden": ["type", "daily"] } })).await;
    assert_eq!(ov["ok"], true, "{ov}");
    assert_eq!(ov["layouts"]["overview"]["order"][0], "cluster");
    assert_eq!(ov["layouts"]["daily"]["order"][0], "docs", "the other tables are left as they were");
    // Kept across a restart.
    let c2 = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    assert_eq!(c2.handle(json!({ "type": "VOLUME_LAYOUT_GET" })).await["layouts"]["capacity"]["labels"], json!({ "perDay": "Per day (avg 7)" }));
    assert_eq!(c2.handle(json!({ "type": "VOLUME_LAYOUT_GET" })).await["layouts"]["daily"]["labels"], json!({ "docs": "Events" }));
}

const PASSWORD: &str = "correct-horse-battery";

#[tokio::test]
async fn on_hosted_every_message_needs_a_caller_with_the_right_role() {
    let listing: Listing = Arc::new(Mutex::new(vec![]));
    let srv = cluster(listing, true).await;
    let dir = TempDir::new("volume-roles");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    for t in ["VOLUME_SETTINGS", "VOLUME_FIELDS_CHECK", "VOLUME_DAILY", "VOLUME_MONTHLY", "VOLUME_BREAKDOWN",
              "VOLUME_MONTHLY_ALL", "VOLUME_RUN", "VOLUME_LAYOUT_GET", "VOLUME_LAYOUT_SET", "VOLUME_PATTERN_CHECK"] {
        let r = c.handle(json!({ "type": t, "clusterId": "prod" })).await;
        assert_eq!(r["kind"], "unauthenticated", "{t}: {r}");
    }
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": elasticpro_core::auth::DEFAULT_PASSWORD })).await;
    let s = r["session"].as_str().unwrap().to_string();
    let ch = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "Admin", "password": PASSWORD })).await;
    assert_eq!(ch["ok"], true, "{ch}");
    let p = c.handle(json!({ "type": "PRIME", "session": s, "readOnly": true, "clusters": [{ "id": "prod", "url": srv.url() }] })).await;
    assert_eq!(p["ok"], true, "{p}");
    let mut sessions = std::collections::HashMap::new();
    for (name, role) in [("gus", "guest"), ("ursula", "user"), ("otto", "operator")] {
        let a = c.handle(json!({ "type": "USER_ADD", "session": s, "name": name, "password": PASSWORD, "role": role })).await;
        assert_eq!(a["ok"], true, "{a}");
        let l = c.handle(json!({ "type": "LOGIN", "name": name, "password": PASSWORD })).await;
        sessions.insert(name, l["session"].as_str().unwrap().to_string());
    }
    let guest = c.handle(json!({ "type": "VOLUME_DAILY", "session": sessions["gus"], "clusterId": "prod" })).await;
    assert_eq!(guest["kind"], "forbidden", "{guest}");
    assert_eq!(c.handle(json!({ "type": "VOLUME_LAYOUT_GET", "session": sessions["gus"] })).await["ok"], true);
    let user = c.handle(json!({ "type": "VOLUME_DAILY", "session": sessions["ursula"], "clusterId": "prod" })).await;
    assert_eq!(user["ok"], true, "{user}");
    assert!(user["status"]["nextRunAt"].is_i64(), "hosted has a timer, so a next run: {user}");
    let set = json!({ "type": "VOLUME_LAYOUT_SET", "table": "monthly", "layout": { "hidden": ["from"] } });
    let mut as_user = set.clone();
    as_user["session"] = json!(sessions["ursula"]);
    assert_eq!(c.handle(as_user).await["kind"], "forbidden");
    let mut as_op = set.clone();
    as_op["session"] = json!(sessions["otto"]);
    assert_eq!(c.handle(as_op).await["ok"], true);
    // The pattern preview: an admin's; an admin limited to some Zabbix groups only on the
    // clusters those groups map to (prod is mapped to none).
    let check = json!({ "type": "VOLUME_PATTERN_CHECK", "clusterId": "prod", "indexPattern": "logstash-*" });
    let mut as_op = check.clone();
    as_op["session"] = json!(sessions["otto"]);
    assert_eq!(c.handle(as_op).await["kind"], "forbidden");
    let mut as_admin = check.clone();
    as_admin["session"] = json!(s);
    let a = c.handle(as_admin).await;
    assert_eq!((a["ok"].clone(), a["matched"].clone()), (json!(true), json!(0)), "matching nothing is an answer: {a}");
    let limited = elasticpro_core::auth::Caller { name: "lim".into(), role: elasticpro_core::auth::Role::Admin, must_change: false,
                                                  scope: Some(vec!["team-a".into()]), play: None };
    let l = c.handle_as(check.clone(), Some(limited)).await;
    assert_eq!(l["kind"], "forbidden", "{l}");
    // Hosted with no config file (no ELASTICPRO_CONFIG): built-in, whatever the message says.
    let msg_settings = c.handle(json!({ "type": "VOLUME_SETTINGS", "session": sessions["ursula"],
                                        "volume": { "defaults": { "topValues": 99 } } })).await;
    assert_eq!(msg_settings["ok"], true, "{msg_settings}");
    assert_eq!(msg_settings["source"], "builtin", "a request cannot set what hosted counts");
    assert_eq!(msg_settings["settings"]["topValues"], 25);
}

async fn stop(c: &Arc<Core>, on: bool) {
    // The stop's own messages: POLICY_SET leaves the stop alone.
    let msg = if on { json!({ "type": "POLICY_PAUSE", "minutes": 30 }) } else { json!({ "type": "POLICY_RESUME" }) };
    let r = c.handle(msg).await;
    assert_eq!(r["ok"], true, "{r}");
}

async fn wait_for<F: Fn() -> bool>(what: &str, f: F) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !f() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A scheduled run that the emergency stop ends — here while it waited for one of the two
/// permits — is run again on the first tick after the stop is lifted. One that finished is
/// not: still once a day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_run_the_stop_ended_is_run_after_the_stop() {
    let t = today();
    // Four clusters, each its own server; `_cat` answers slowly and lists nothing, so a run
    // that gets to send it finishes without any further request.
    let mut servers = vec![];
    for _ in 0..4 {
        servers.push(GaugedServer::start(|hit| {
            if hit.path.starts_with("/_cat/indices/") { (200, "[]".into(), 600) } else { (404, "{}".into(), 0) }
        }).await);
    }
    let cats = |s: &GaugedServer| s.hits().iter().filter(|h| h.path.starts_with("/_cat/indices/")).count();
    let dir = TempDir::new("volume-stop-queue");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let ids = ["c0", "c1", "c2", "c3"];
    let clusters: Vec<Value> = ids.iter().zip(&servers).map(|(id, s)| json!({ "id": id, "url": s.url() })).collect();
    let r = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": clusters })).await;
    assert_eq!(r["ok"], true, "{r}");

    // Four clusters start 7½ min apart in the half hour from collectAt (06:00, jobs::spread):
    // never before it, and by 06:30 every one's place has come. Volume shows each one's own
    // start as its next run, the time the tick uses.
    assert!(c.volume_tick_at(local(t, "05:59")).await.is_empty(), "never before collectAt");
    let mut nexts = vec![];
    for id in ids {
        let d = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": id })).await;
        nexts.push(d["status"]["nextRunAt"].as_i64());
    }
    nexts.sort();
    nexts.dedup();
    assert!(nexts.len() == 4 || nexts == vec![None], "four starts, or none shown off hosted: {nexts:?}");
    assert_eq!(c.volume_tick_at(local(t, "06:30")).await.len(), 4, "all four due");
    // Two hold the permits and have sent `_cat`; the other two wait. Then the stop.
    wait_for("two runs to reach their cluster", || servers.iter().filter(|s| cats(s) > 0).count() == 2).await;
    stop(&c, true).await;
    for id in ids {
        settle(&c, id).await;
    }
    let ran: Vec<&str> = ids.iter().zip(&servers).filter(|(_, s)| cats(s) == 1).map(|(id, _)| *id).collect();
    let waited: Vec<&str> = ids.iter().zip(&servers).filter(|(_, s)| cats(s) == 0).map(|(id, _)| *id).collect();
    assert_eq!((ran.len(), waited.len()), (2, 2), "nothing was sent for the two that waited");
    for id in &waited {
        let d = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": id })).await;
        let e = d["status"]["lastError"].as_str().unwrap_or("");
        assert!(e.contains("emergency stop") && e.contains("tried again"), "{id}: {d}");
    }
    assert!(c.volume_tick_at(local(t, "06:31")).await.is_empty(), "nothing while the stop holds");

    stop(&c, false).await;
    let mut again = c.volume_tick_at(local(t, "06:32")).await;
    again.sort();
    assert_eq!(again, waited, "the two the stop held back, and not the two that finished");
    for id in ids {
        settle(&c, id).await;
    }
    assert!(servers.iter().all(|s| cats(s) == 1), "each cluster asked once today");
    assert!(c.volume_tick_at(local(t, "09:00")).await.is_empty(), "and still once a day");
}

/// Desktop messages about several clusters apply each one's override from
/// `volume.clusters[id]`; VOLUME_MONTHLY says which settings its rows are under.
#[tokio::test]
async fn desktop_messages_about_several_clusters_use_each_ones_override() {
    let t = today();
    let la: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(t - Duration::days(1))), 10)]));
    let lb: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(t - Duration::days(1))), 10)]));
    let (sa, sb) = (cluster(la, false).await, cluster(lb, false).await);
    let dir = TempDir::new("volume-desktop-many");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let r = c.handle(json!({ "type": "PRIME", "readOnly": true,
                             "clusters": [{ "id": "a", "url": sa.url() }, { "id": "b", "url": sb.url() }] })).await;
    assert_eq!(r["ok"], true, "{r}");
    let volume = json!({ "defaults": { "topValues": 30 }, "cluster": { "topValues": 99 },
                         "clusters": { "a": { "topValues": 50, "sizeBasis": "total" }, "b": { "volumeFields": ["kind_x"] } } });
    let run = c.handle(json!({ "type": "VOLUME_RUN", "volume": volume })).await;
    assert_eq!(run["started"], json!(["a", "b"]), "{run}");
    settle(&c, "a").await;
    settle(&c, "b").await;
    let size = |s: &TestServer| -> Value {
        let h = s.hits().into_iter().find(|h| h.path.contains("/_search")).expect("a search");
        serde_json::from_str::<Value>(&h.body).unwrap()["aggs"]["f_tag"]["terms"]["size"].clone()
    };
    assert_eq!(size(&sa), 50, "a's override from clusters.a, not the message's `cluster`");
    assert_eq!(size(&sb), 30, "b has no topValues of its own: the defaults'");
    let fc = sb.hits().into_iter().find(|h| h.path.contains("/_field_caps")).unwrap();
    assert!(fc.path.contains("kind_x"), "b's legacy volumeFields became its extra row: {}", fc.path);
    let fa = sa.hits().into_iter().find(|h| h.path.contains("/_field_caps")).unwrap();
    assert!(!fa.path.contains("kind_x"), "and not a's: {}", fa.path);

    let all = c.handle(json!({ "type": "VOLUME_MONTHLY_ALL", "volume": volume })).await;
    let basis: Vec<(String, String)> = all["clusters"].as_array().unwrap().iter()
        .map(|x| (x["clusterId"].as_str().unwrap().to_string(), x["basis"].as_str().unwrap().to_string())).collect();
    assert_eq!(basis, vec![("a".to_string(), "total".to_string()), ("b".to_string(), "primary".to_string())], "{all}");

    let m = c.handle(json!({ "type": "VOLUME_MONTHLY", "clusterId": "a", "volume": volume })).await;
    assert_eq!(m["settings"]["sizeBasis"], "total", "VOLUME_MONTHLY carries the settings its rows are under: {m}");
    assert_eq!(m["settings"]["topValues"], 50, "clusters.a is a's override, not the unkeyed `cluster`");
    assert_eq!(m["months"][0]["basis"], "total");
    let mb = c.handle(json!({ "type": "VOLUME_MONTHLY", "clusterId": "b", "volume": volume })).await;
    assert_eq!(mb["settings"]["extra"]["fields"], json!(["kind_x"]), "{mb}");
    let own = c.handle(json!({ "type": "VOLUME_MONTHLY", "clusterId": "b",
                               "volume": { "defaults": { "topValues": 30 }, "cluster": { "topValues": 99 } } })).await;
    assert_eq!(own["settings"]["topValues"], 99, "about one cluster with nothing keyed: `cluster` is its override");
}

/// The last run of the daily job, once it has ended, from the run log the Jobs page reads.
async fn last_daily_run(c: &Arc<Core>) -> Value {
    for _ in 0..400 {
        let l = c.handle(json!({ "type": "JOBS_LIST" })).await;
        let j = l["jobs"].as_array().unwrap().iter().find(|j| j["id"] == json!("volume.daily")).cloned().unwrap_or(Value::Null);
        if j["state"]["current"].is_null() && !j["state"]["lastRun"].is_null() {
            return j["state"]["lastRun"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the daily job's run did not end");
}

/// Backfill (docs/VOLUME.md "Backfill"): days before the run's own three that the record does not
/// hold as final and measured, while the cluster still has their indices, are filled a few a run,
/// oldest first, and only while the cluster is not under query pressure. Today, yesterday and the
/// day before (read once more to be final) are the run's own and are collected whatever the pressure; a day whose indices went is not
/// asked again and is counted, never shown as 0; a day with no index anywhere is counted apart.
#[tokio::test]
async fn missing_days_are_backfilled_a_few_a_run_oldest_first_while_the_cluster_is_calm() {
    let t = today();
    let day = |n: i64| t - Duration::days(n);
    // Today and the eleven days before it have an index; nothing older (d12..d30 have none).
    let listing: Listing = Arc::new(Mutex::new((0..=11).map(|n| (format!("logstash-linux-{}", dot(day(n))), 100)).collect()));
    let pressed = Arc::new(AtomicBool::new(false));
    let srv = cluster_with(listing.clone(), true, vec![], Some(pressed.clone())).await;
    let dir = TempDir::new("volume-backfill");
    let c = portable(&dir, &srv.url()).await;

    // Run 1, Collect now, three a run (the desktop message's settings): today, yesterday and the
    // day before, then d11, d10, d9 — the oldest three of the nine missing.
    let volume = json!({ "defaults": { "backfillPerRun": 3 } });
    let r = c.handle(json!({ "type": "VOLUME_RUN", "volume": volume })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    let daily = settle(&c, "prod").await;
    for n in [0, 1, 2, 9, 10, 11] {
        assert_eq!(searches_for(&srv, day(n)), 1, "d{n} searched on the first run");
    }
    for n in 3..=8 {
        assert_eq!(searches_for(&srv, day(n)), 0, "d{n} waits for a later run");
    }
    let pool = srv.hits().iter().filter(|h| h.path.starts_with("/_cat/thread_pool/search")).count();
    assert_eq!(pool, 3, "one thread-pool reading before each backfill day");
    let bf = &daily["status"]["backfill"];
    assert_eq!((bf["from"].as_str(), bf["to"].as_str()), (Some(dash(day(30)).as_str()), Some(dash(day(3)).as_str())), "{bf}");
    assert_eq!((bf["fillable"].as_u64(), bf["searched"].as_u64(), bf["filled"].as_u64(), bf["queued"].as_u64()),
               (Some(9), Some(3), Some(3), Some(6)), "{bf}");
    assert_eq!((bf["noIndex"].as_u64(), bf["gone"].as_u64(), bf["missing"].as_u64(), bf["paused"].clone()),
               (Some(19), Some(0), Some(28), Value::Null), "{bf}");
    assert_eq!(daily["status"]["lastError"], Value::Null, "{daily}");
    let run = last_daily_run(&c).await;
    assert_eq!(run["status"], json!("completed"), "{run}");
    assert_eq!(run["note"], json!("backfilled 3 of 9 missing days"), "the run log says it: {run}");
    // The days not yet backfilled have a record (sizes from _cat) but no figures: not 0.
    assert_eq!((row(&daily, day(5))["final"].clone(), row(&daily, day(5))["docs"].clone()), (json!(false), Value::Null));

    // Run 2, the timer, under query pressure: the run's own days still go; the backfill stops
    // before its first day and says why. The run is not a failure.
    pressed.store(true, Ordering::SeqCst);
    assert_eq!(c.volume_tick_at(local(t, "06:00")).await, vec!["prod".to_string()]);
    let daily = settle(&c, "prod").await;
    assert_eq!(searches_for(&srv, t), 2, "today, whatever the pressure");
    for n in 3..=8 {
        assert_eq!(searches_for(&srv, day(n)), 0, "d{n}: not under pressure");
    }
    let bf = &daily["status"]["backfill"];
    let paused = bf["paused"].as_str().unwrap_or_else(|| panic!("{bf}"));
    assert!(paused.contains("query pressure") && paused.contains("search queue is 900 of 1000"), "{paused}");
    assert_eq!((bf["searched"].as_u64(), bf["queued"].as_u64()), (Some(0), Some(6)), "{bf}");
    assert_eq!(daily["status"]["lastError"], Value::Null, "pressure is not an error: {daily}");
    let run = last_daily_run(&c).await;
    assert_eq!(run["status"], json!("completed"), "{run}");
    assert!(run["note"].as_str().unwrap_or("").contains("backfill paused: cluster under query pressure"), "{run}");

    // Run 3, calm again, the built-in seven a run: d3's index went meanwhile (retention), so
    // it is not asked and is counted as gone; d4..d8 are filled.
    pressed.store(false, Ordering::SeqCst);
    c.load_clear_for_tests("prod");
    listing.lock().unwrap().retain(|(n, _)| !n.ends_with(&dot(day(3))));
    assert_eq!(c.volume_tick_at(local(t + Duration::days(1), "06:00")).await, vec!["prod".to_string()]);
    let daily = settle(&c, "prod").await;
    for n in 4..=8 {
        assert_eq!(searches_for(&srv, day(n)), 1, "d{n} filled on the third run");
    }
    for n in [9, 10, 11] {
        assert_eq!(searches_for(&srv, day(n)), 1, "d{n} was final: never asked again");
    }
    assert_eq!(searches_for(&srv, day(3)), 0, "d3's indices are gone: not asked");
    let bf = &daily["status"]["backfill"];
    assert_eq!((bf["fillable"].as_u64(), bf["searched"].as_u64(), bf["filled"].as_u64(), bf["queued"].as_u64(), bf["gone"].as_u64()),
               (Some(5), Some(5), Some(5), Some(0), Some(1)), "{bf}");
    let gone = row(&daily, day(3));
    assert_eq!((gone["live"].clone(), gone["docs"].clone()), (json!(false), Value::Null), "kept, never 0: {gone}");
    assert_eq!(row(&daily, day(5))["final"], json!(true));
    assert_eq!(row(&daily, day(5))["eventBytes"], json!(300));
}

/// Backfill off (`backfillDays: 0`): every unfinished day is asked every run, as before.
#[tokio::test]
async fn backfill_off_asks_every_unfinished_day_at_once() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new((1..=12).map(|n| (format!("logstash-linux-{}", dot(t - Duration::days(n))), 10)).collect()));
    let srv = cluster_with(listing, true, vec![], Some(Arc::new(AtomicBool::new(true)))).await;
    let dir = TempDir::new("volume-backfill-off");
    let c = portable(&dir, &srv.url()).await;
    let r = c.handle(json!({ "type": "VOLUME_RUN", "volume": { "defaults": { "backfillDays": 0 } } })).await;
    assert_eq!(r["started"], json!(["prod"]), "{r}");
    let daily = settle(&c, "prod").await;
    for n in 1..=12 {
        assert_eq!(searches_for(&srv, t - Duration::days(n)), 1, "d{n} in the one run");
    }
    assert!(!srv.hits().iter().any(|h| h.path.starts_with("/_cat/thread_pool")), "no pressure reading without a backfill");
    assert_eq!(daily["status"]["backfill"], Value::Null, "off: no backfill status");
}

/// Heavy-job hours (docs/JOBS.md "Per-cluster switches"), a hard rule: a cluster allowed 22–06
/// only (across midnight) is not asked at its 06:00 collectAt nor at noon — one deferred run says
/// it waits for 22:00, however many ticks — and runs at 22:00. A person's Refresh now outside the
/// hours is skipped with the reason (checked against the real clock, so only when it is closed).
#[tokio::test]
async fn the_daily_run_waits_for_its_heavy_hours_across_midnight() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(t - Duration::days(1))), 100)]));
    let srv = cluster(listing, false).await;
    let dir = TempDir::new("volume-heavy-hours");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let r = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "prod", "url": srv.url(), "collection": { "heavyHours": { "from": 22, "to": 6 } } }] })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert!(c.volume_tick_at(local(t, "06:00")).await.is_empty(), "06:00 is the first hour outside 22–06");
    assert!(c.volume_tick_at(local(t, "12:00")).await.is_empty());
    assert_eq!(srv.connections(), 0, "nothing asked outside the hours");
    let l = c.handle(json!({ "type": "JOBS_LIST", "jobId": "volume.daily" })).await;
    let waits: Vec<&Value> = l["runs"].as_array().unwrap().iter().filter(|r| r["status"] == json!("deferred")).collect();
    assert_eq!(waits.len(), 1, "one wait, however many ticks: {l}");
    assert!(waits[0]["error"].as_str().unwrap_or("").contains("prod waits for 22:00: heavy jobs only 22:00–06:00 for this cluster (Edit cluster › Collection)"), "{}", waits[0]);
    let hour = chrono::Timelike::hour(&chrono::Local::now().naive_local());
    if (6..21).contains(&hour) {
        let now = c.handle(json!({ "type": "VOLUME_RUN", "clusterIds": ["prod"] })).await;
        assert!(now["skipped"][0]["reason"].as_str().unwrap_or("").contains("heavy jobs only 22:00–06:00"), "{now}");
        assert_eq!(srv.connections(), 0);
    }
    assert_eq!(c.volume_tick_at(local(t, "22:00")).await, vec!["prod".to_string()]);
    settle(&c, "prod").await;
    assert!(srv.connections() > 0, "asked once the hours opened");
}

/// A window that leaves the cluster's place out without crossing midnight (00–06, collectAt
/// 06:00): the daily run is due whenever the window is open and it has not run today — so the
/// 00:00 tick starts it, and it is not asked again that day.
#[tokio::test]
async fn a_window_that_ends_before_collect_at_runs_the_day_when_it_opens() {
    let t = today();
    let listing: Listing = Arc::new(Mutex::new(vec![(format!("logstash-linux-{}", dot(t - Duration::days(1))), 100)]));
    let srv = cluster(listing, false).await;
    let dir = TempDir::new("volume-heavy-early");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Portable, 1);
    let r = c.handle(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "prod", "url": srv.url(), "collection": { "heavyHours": { "from": 0, "to": 6 } } }] })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(c.volume_tick_at(local(t, "00:00")).await, vec!["prod".to_string()], "the window opened: the day's run");
    settle(&c, "prod").await;
    assert!(c.volume_tick_at(local(t, "03:00")).await.is_empty(), "once a day");
    assert!(c.volume_tick_at(local(t, "06:00")).await.is_empty(), "nor at collectAt, outside the window");
}

/// One index of the fake cluster below: name, documents, `status`, `health`.
type Index = (String, u64, &'static str, &'static str);

/// A cluster whose indices may be closed or red. Every search answers whole (`failed: 0`) for
/// the open indices it names, so only the listing can tell the read is short: the listing's
/// `health` must decide on its own. (Elasticsearch 8.15.3 also counts a red index's missing
/// shards as failed, but gives a partly red index the `_cat` size of the shards it still has,
/// and skips a closed index with no failure at all.)
async fn cluster_health(listing: Arc<Mutex<Vec<Index>>>) -> TestServer {
    TestServer::with(move |hit| {
        let all = listing.lock().unwrap().clone();
        if hit.path.starts_with("/_cat/indices/") {
            let rows: Vec<Value> = all.iter().map(|(n, docs, status, health)| {
                let size = (*status == "open").then(|| docs.to_string());
                json!({ "index": n, "status": status, "health": health, "docs.count": size, "pri.store.size": size, "store.size": size })
            }).collect();
            return (200, Value::Array(rows).to_string());
        }
        if hit.path.contains("/_field_caps") {
            return (200, json!({ "indices": [], "fields": {
                "event_logsize": { "long": { "type": "long", "searchable": true, "aggregatable": true } } } }).to_string());
        }
        if let Some(s) = support::day_search(hit) {
            let mine: Vec<&Index> = all.iter().filter(|(n, _, status, _)| s.dated.contains(n) && *status == "open").collect();
            let docs: u64 = mine.iter().map(|i| i.1).sum();
            let buckets: Vec<Value> = mine.iter().map(|(n, d, _, _)| json!({ "key": n, "doc_count": d, "ev": { "value": (*d * 3) as f64 }, "ev_n": { "value": d } })).collect();
            return (200, json!({ "_shards": { "total": mine.len(), "successful": mine.len(), "skipped": 0, "failed": 0 },
                "hits": { "total": { "value": docs, "relation": "eq" } }, "aggregations": {
                "ev": { "value": (docs * 3) as f64 }, "ev_n": { "value": docs },
                "by_index": { "sum_other_doc_count": 0, "buckets": buckets } } }).to_string());
        }
        (404, r#"{"error":"not here"}"#.into())
    })
    .await
}

/// "Final" means the figures are complete (0.3.104): a read that could not reach every index of
/// the day — one red, one closed — is never final, says why, and is read again by the next run;
/// a red index is the day's, not a failed run. Indices deleted once the day is over by 24 hours,
/// before its final read, keep it not final for good; deleted before that (today, yesterday), the
/// rest is read on and the day says how many went.
#[tokio::test]
async fn a_day_is_final_only_when_its_read_reaches_every_index() {
    let t = today();
    let (d1, d2, d3) = (t - Duration::days(1), t - Duration::days(2), t - Duration::days(3));
    let ix = |src: &str, d: NaiveDate, docs: u64, status: &'static str, health: &'static str| (format!("logstash-{src}-{}", dot(d)), docs, status, health);
    let listing = Arc::new(Mutex::new(vec![
        ix("a", t, 1, "open", "green"), ix("b", t, 2, "open", "green"),
        ix("a", d1, 10, "open", "green"), ix("b", d1, 20, "open", "green"),
        ix("a", d2, 30, "open", "green"), ix("red", d2, 40, "open", "red"),
        ix("a", d3, 50, "open", "green"), ix("shut", d3, 60, "close", "green"),
    ]));
    let srv = cluster_health(listing.clone()).await;
    let dir = TempDir::new("volume-final-complete");
    let c = portable(&dir, &srv.url()).await;
    c.handle(json!({ "type": "VOLUME_RUN" })).await;
    let daily = settle(&c, "prod").await;
    // A red index is the day's: the run did not fail (no retry of its own, the prune goes on).
    assert_eq!(daily["status"]["lastError"], Value::Null, "{}", daily["status"]);
    // d2 is over by 24 hours, its answer has no failed shard — and one of its indices is red.
    let r2 = row(&daily, d2);
    assert_eq!((r2["final"].as_bool(), r2["unreadableIndices"].as_u64()), (Some(false), Some(1)), "{r2}");
    assert!(r2["error"].as_str().unwrap().contains("red"), "{r2}");
    // d3: one of its two indices closed: not final, and the fix is said.
    let r3 = row(&daily, d3);
    assert_eq!((r3["final"].as_bool(), r3["closedIndices"].as_u64(), r3["docs"].as_u64()), (Some(false), Some(1), Some(50)), "{r3}");
    assert!(r3["error"].as_str().unwrap().contains("open the index"), "{r3}");

    // The closed index is opened; d2's red index is deleted (retention) instead of recovering,
    // after d2 was over by 24 hours; one index each of yesterday and today is deleted too.
    {
        let mut l = listing.lock().unwrap();
        for i in l.iter_mut() {
            i.2 = "open";
        }
        let gone = [format!("logstash-red-{}", dot(d2)), format!("logstash-b-{}", dot(d1)), format!("logstash-b-{}", dot(t))];
        l.retain(|i| !gone.contains(&i.0));
    }
    assert_eq!(c.volume_tick_at(local(t, "06:00")).await, vec!["prod".to_string()]);
    let daily = settle(&c, "prod").await;
    assert_eq!(daily["status"]["lastError"], Value::Null, "{}", daily["status"]);
    let r3 = row(&daily, d3);
    assert_eq!((searches_for(&srv, d3), r3["final"].as_bool(), r3["docs"].as_u64(), r3["closedIndices"].as_u64()), (2, Some(true), Some(110), Some(0)),
               "asked again, whole this time: {r3}");
    // d2 lost an index after it was over by 24 hours, before a whole read: what was measured
    // with both stays, it is not searched again (that would count only what is left), never final.
    assert_eq!(searches_for(&srv, d2), 1, "not read again once an index went before the final read");
    let r2 = row(&daily, d2);
    assert_eq!((r2["final"].as_bool(), r2["goneBeforeFinal"].as_u64(), r2["docs"].as_u64()), (Some(false), Some(1), Some(70)), "{r2}");
    assert!(r2["error"].as_str().unwrap().starts_with("not final: indices deleted before the final read"), "{r2}");
    // Yesterday and today lost one each before they were over by 24 hours: the rest is read on,
    // the deletion is said, and neither is frozen.
    for (d, docs) in [(d1, 10), (t, 1)] {
        let r = row(&daily, d);
        assert_eq!((r["goneBeforeFinal"].as_u64(), r["deletedIndices"].as_u64(), r["docs"].as_u64(), r["indices"].as_u64()),
                   (Some(0), Some(1), Some(docs), Some(1)), "{r}");
        assert!(r["deletedAt"].as_i64().is_some(), "{r}");
        assert!(r["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().starts_with("1 index of this day was deleted (")), "{r}");
    }
    assert_eq!(searches_for(&srv, d1), 2, "yesterday read on");
    // The month counts d3 as final, never d2.
    let m = c.handle(json!({ "type": "VOLUME_MONTHLY", "clusterId": "prod" })).await;
    let finals: u64 = m["months"].as_array().unwrap().iter().filter_map(|r| r["finalDays"].as_u64()).sum();
    assert_eq!(finals, 1, "d3 only: {m}");
}

/* ---------------------- round 3: final days through the real listing → run path ---------------------- */

/// A cluster as `cluster_health` answers it, with indices split by time (`split`: index, day,
/// documents — an index of the listing without a date in its name) and requests that can fail.
#[derive(Clone, Default)]
struct Fake {
    /// (name, documents, status, health)
    idx: Vec<Index>,
    split: Vec<(String, String, u64)>,
    /// `_field_caps` answers 500.
    fc_fail: bool,
    /// The time split's `date_histogram` answers 500.
    hist_fail: bool,
}

async fn cluster_fake(fake: Arc<Mutex<Fake>>) -> TestServer {
    TestServer::with(move |hit| {
        let f = fake.lock().unwrap().clone();
        let open = |n: &String| f.idx.iter().any(|i| &i.0 == n && i.2 == "open");
        if hit.path.starts_with("/_cat/indices/") {
            let rows: Vec<Value> = f.idx.iter().map(|(n, docs, status, health)| {
                let size = (*status == "open").then(|| docs.to_string());
                json!({ "index": n, "status": status, "health": health, "docs.count": size, "pri.store.size": size, "store.size": size })
            }).collect();
            return (200, Value::Array(rows).to_string());
        }
        if hit.path.contains("/_field_caps") {
            if f.fc_fail {
                return (500, r#"{"error":{"type":"illegal_state_exception"},"status":500}"#.into());
            }
            return (200, json!({ "indices": [], "fields": {
                "event_logsize": { "long": { "type": "long", "searchable": true, "aggregatable": true } },
                "@timestamp": { "date": { "type": "date", "searchable": true, "aggregatable": true } } } }).to_string());
        }
        if let Some(names) = support::histogram_indices(hit) {
            if f.hist_fail {
                return (500, r#"{"error":{"type":"search_phase_execution_exception"},"status":500}"#.into());
            }
            let mut days: Vec<&String> = f.split.iter().filter(|(n, _, c)| names.contains(n) && *c > 0 && open(n)).map(|(_, d, _)| d).collect();
            days.sort();
            days.dedup();
            let buckets: Vec<Value> = days.iter().map(|d| json!({ "key_as_string": d, "key": 0, "doc_count": 1 })).collect();
            return (200, json!({ "hits": { "total": { "value": 0 } }, "aggregations": { "days": { "buckets": buckets } } }).to_string());
        }
        if let Some(s) = support::day_search(hit) {
            let day = s.day.clone().unwrap_or_default();
            let mut mine: Vec<(String, u64)> = f.idx.iter().filter(|(n, _, st, _)| s.dated.contains(n) && *st == "open").map(|i| (i.0.clone(), i.1)).collect();
            mine.extend(f.split.iter().filter(|(n, d, _)| s.split.contains(n) && *d == day && open(n)).map(|(n, _, c)| (n.clone(), *c)));
            let docs: u64 = mine.iter().map(|i| i.1).sum();
            let buckets: Vec<Value> = mine.iter().map(|(n, d)| json!({ "key": n, "doc_count": d, "ev": { "value": (*d * 3) as f64 }, "ev_n": { "value": d } })).collect();
            return (200, json!({ "_shards": { "total": mine.len(), "successful": mine.len(), "skipped": 0, "failed": 0 },
                "hits": { "total": { "value": docs, "relation": "eq" } }, "aggregations": {
                "ev": { "value": (docs * 3) as f64 }, "ev_n": { "value": docs },
                "by_index": { "sum_other_doc_count": 0, "buckets": buckets } } }).to_string());
        }
        (404, r#"{"error":"not here"}"#.into())
    })
    .await
}

fn ix(src: &str, d: NaiveDate, docs: u64) -> Index {
    (format!("logstash-{src}-{}", dot(d)), docs, "open", "green")
}

/// The `n`th run of a test (from 0): Refresh now first (once a minute per cluster), then the
/// daily timer's run on one day after another.
async fn run_now(c: &Arc<Core>, n: i64) -> Value {
    if n == 0 {
        let r = c.handle(json!({ "type": "VOLUME_RUN" })).await;
        assert_eq!(r["ok"], json!(true), "{r}");
    } else {
        assert_eq!(c.volume_tick_at(local(today() + Duration::days(n - 1), "06:00")).await, vec!["prod".to_string()], "run {n} due");
    }
    settle(c, "prod").await
}

/// A final day read again (an index appeared after its final read) whose `_field_caps` fails
/// keeps its final read's figures and words: nothing is written on it, it is said in the run's
/// result. (It was "not aggregated: _field_caps …" on a final day, in every export's notes.)
#[tokio::test]
async fn a_failed_field_caps_writes_nothing_on_a_final_day() {
    let d3 = today() - Duration::days(3);
    let fake = Arc::new(Mutex::new(Fake { idx: vec![ix("a", d3, 50)], ..Fake::default() }));
    let srv = cluster_fake(fake.clone()).await;
    let dir = TempDir::new("volume-r3-fc");
    let c = portable(&dir, &srv.url()).await;
    let r3 = row(&run_now(&c, 0).await, d3).clone();
    assert_eq!((r3["final"].as_bool(), r3["docs"].as_u64(), r3["error"].clone()), (Some(true), Some(50), Value::Null), "{r3}");
    {
        let mut f = fake.lock().unwrap();
        f.idx.push(ix("b", d3, 20));
        f.fc_fail = true;
    }
    let daily = run_now(&c, 1).await;
    assert!(daily["status"]["lastError"].as_str().is_some_and(|e| e.contains("_field_caps")), "the run says it: {}", daily["status"]);
    let r3 = row(&daily, d3);
    assert_eq!((r3["final"].as_bool(), r3["docs"].as_u64(), r3["error"].clone()), (Some(true), Some(50), Value::Null), "{r3}");
    assert!(!r3["notes"].to_string().contains("not aggregated"), "{r3}");
}

/// A final day with an index that appeared after its final read is not searched while the read
/// could not be kept: an index split by time red, or the time split not worked out this run.
/// Through the real listing (the guard was given the day's dated indices only, and never fired).
#[tokio::test]
async fn a_final_day_is_not_read_again_while_the_time_split_is_red_or_unknown() {
    for unknown in [false, true] {
        let d3 = today() - Duration::days(3);
        let fake = Arc::new(Mutex::new(Fake {
            idx: vec![ix("a", d3, 50), ("logstash-app".into(), 999, "open", "green")],
            split: vec![("logstash-app".into(), dash(d3), 5)], ..Fake::default() }));
        let srv = cluster_fake(fake.clone()).await;
        let dir = TempDir::new(&format!("volume-r3-split-{unknown}"));
        let c = portable(&dir, &srv.url()).await;
        let r3 = row(&run_now(&c, 0).await, d3).clone();
        assert_eq!((r3["final"].as_bool(), r3["docs"].as_u64()), (Some(true), Some(55)), "{r3}");
        {
            let mut f = fake.lock().unwrap();
            f.idx.push(ix("b", d3, 20));
            if unknown { f.hist_fail = true } else { f.idx[1].3 = "red" }
        }
        run_now(&c, 1).await;
        let daily = run_now(&c, 2).await;
        assert_eq!(searches_for(&srv, d3), 1, "unknown split {unknown}: a read that could not be kept is not run");
        let r3 = row(&daily, d3);
        assert_eq!((r3["final"].as_bool(), r3["docs"].as_u64(), r3["appearedAfterFinal"].as_u64()), (Some(true), Some(55), Some(1)), "{r3}");
    }
}

/// A closed index split by time may hold documents of any day: a day read while one is closed is
/// not final, names it and says to open it; once it is open the day is read again and is final.
#[tokio::test]
async fn a_closed_index_split_by_time_keeps_the_day_from_being_final() {
    let d3 = today() - Duration::days(3);
    let fake = Arc::new(Mutex::new(Fake {
        idx: vec![ix("a", d3, 50), ("logstash-app".into(), 999, "open", "green"), ("logstash-shut".into(), 999, "close", "green")],
        split: vec![("logstash-app".into(), dash(d3), 5), ("logstash-shut".into(), dash(d3), 7)], ..Fake::default() }));
    let srv = cluster_fake(fake.clone()).await;
    let dir = TempDir::new("volume-r3-split-closed");
    let c = portable(&dir, &srv.url()).await;
    let r3 = row(&run_now(&c, 0).await, d3).clone();
    assert_eq!(r3["final"].as_bool(), Some(false), "{r3}");
    let e = r3["error"].as_str().unwrap_or_default();
    assert!(e.contains("logstash-shut") && e.contains("open"), "names the index and the fix: {r3}");
    fake.lock().unwrap().idx[2].2 = "open";
    let r3 = row(&run_now(&c, 1).await, d3).clone();
    assert_eq!((r3["final"].as_bool(), r3["docs"].as_u64(), r3["error"].clone()), (Some(true), Some(62), Value::Null), "{r3}");
}

/// Final days made final by 0.3.103 (no `readWhole`, no `indexNames` in the month file) are read
/// again by the backfill, a few a run, through the copy that is kept only when whole: one whose
/// indices are all there, open and green loses the "read by an older version" label; one that
/// cannot be proven keeps it and is not searched.
#[tokio::test]
async fn final_days_an_older_version_read_are_proven_by_the_backfill() {
    let (d4, d5) = (today() - Duration::days(4), today() - Duration::days(5));
    let fake = Arc::new(Mutex::new(Fake { idx: vec![ix("a", d4, 40), ix("a", d5, 50), ix("b", d5, 5)], ..Fake::default() }));
    let srv = cluster_fake(fake.clone()).await;
    let dir = TempDir::new("volume-r3-older");
    let c = portable(&dir, &srv.url()).await;
    let daily = run_now(&c, 0).await;
    assert_eq!((row(&daily, d4)["final"].as_bool(), row(&daily, d5)["final"].as_bool()), (Some(true), Some(true)), "{daily}");
    // The month files as 0.3.103 wrote them: the same days, without what 0.3.104 adds.
    let mut files = vec![];
    let mut stack = vec![dir.join("volume")];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() { stack.push(path) } else if path.to_string_lossy().ends_with(".json.gz") && !path.to_string_lossy().contains("hosts") { files.push(path) }
        }
    }
    assert!(!files.is_empty());
    for p in files {
        use std::io::{Read, Write};
        let mut s = String::new();
        flate2::read::GzDecoder::new(std::fs::File::open(&p).unwrap()).read_to_string(&mut s).unwrap();
        let mut v: Value = serde_json::from_str(&s).unwrap();
        for (_, d) in v["days"].as_object_mut().unwrap().iter_mut() {
            let d = d.as_object_mut().unwrap();
            d.remove("readWhole");
            d.remove("indexNames");
        }
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&p).unwrap(), flate2::Compression::default());
        gz.write_all(v.to_string().as_bytes()).unwrap();
        gz.finish().unwrap();
    }
    let daily = c.handle(json!({ "type": "VOLUME_DAILY", "clusterId": "prod", "days": 14, "avgDays": 3 })).await;
    assert_eq!((row(&daily, d4)["readByOlder"].as_bool(), row(&daily, d5)["readByOlder"].as_bool()), (Some(true), Some(true)), "{daily}");
    // d5's second index turns red: d5 cannot be proven.
    fake.lock().unwrap().idx[2].3 = "red";
    let (s4, s5) = (searches_for(&srv, d4), searches_for(&srv, d5));
    let daily = run_now(&c, 1).await;
    let (r4, r5) = (row(&daily, d4), row(&daily, d5));
    assert_eq!((searches_for(&srv, d4), r4["final"].as_bool(), r4["readByOlder"].as_bool(), r4["docs"].as_u64()), (s4 + 1, Some(true), Some(false), Some(40)), "{r4}");
    assert!(!r4["notes"].to_string().contains("older version"), "{r4}");
    assert_eq!((searches_for(&srv, d5), r5["final"].as_bool(), r5["readByOlder"].as_bool(), r5["docs"].as_u64()), (s5, Some(true), Some(true), Some(55)), "{r5}");
}

/// A late day frozen by indices missing from one listing (a short `_cat`, an index pattern
/// edited and put back) is not frozen for good: a later listing with every index it recorded
/// clears it, and the day is read and can be final.
#[tokio::test]
async fn indices_back_in_a_later_listing_clear_deleted_before_final() {
    let d3 = today() - Duration::days(3);
    let fake = Arc::new(Mutex::new(Fake { idx: vec![ix("a", d3, 50), ("logstash-b-".to_string() + &dot(d3), 20, "open", "red")], ..Fake::default() }));
    let srv = cluster_fake(fake.clone()).await;
    let dir = TempDir::new("volume-r3-gbf-reset");
    let c = portable(&dir, &srv.url()).await;
    assert_eq!(row(&run_now(&c, 0).await, d3)["final"].as_bool(), Some(false), "a red index");
    let b = fake.lock().unwrap().idx.remove(1);
    let r3 = row(&run_now(&c, 1).await, d3).clone();
    assert_eq!((r3["final"].as_bool(), r3["goneBeforeFinal"].as_u64()), (Some(false), Some(1)), "{r3}");
    fake.lock().unwrap().idx.push((b.0, b.1, "open", "green"));
    let r3 = row(&run_now(&c, 2).await, d3).clone();
    assert_eq!((r3["final"].as_bool(), r3["goneBeforeFinal"].as_u64(), r3["docs"].as_u64(), r3["error"].clone()), (Some(true), Some(0), Some(70), Value::Null), "{r3}");
}
