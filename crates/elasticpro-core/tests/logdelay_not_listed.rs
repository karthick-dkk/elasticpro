//! 0.3.110: Log Delay › Reports › All reports calls a report's cluster "not in the cluster list
//! now" only when it is not. A cluster switched off in the clusters file is listed (Config ›
//! Clusters) though the browser never primes it, so it is not named; one the file no longer has is.
//!
//! Its own binary: the clusters file is process-wide ($ELASTICPRO_CONFIG).

mod support;

use elasticpro_core::auth::Edition;
use elasticpro_core::logdelay::late;
use elasticpro_core::Core;
use serde_json::{json, Value};
use support::{TempDir, TestServer};

#[tokio::test]
async fn a_switched_off_config_cluster_is_listed_and_not_called_missing() {
    let dir = TempDir::new("ldr-not-listed");
    let srv = TestServer::with(|_| (200, r#"{"cluster_name":"t","status":"green"}"#.into())).await;
    let path = dir.join("clusters.yaml");
    std::fs::write(&path, format!("clusters:\n  - {{ name: Prod, url: \"{u}\" }}\n  - {{ name: Old box, url: \"{u}\", enabled: false }}\n", u = srv.url())).unwrap();
    std::env::set_var("ELASTICPRO_CONFIG", &path);
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let login = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": elasticpro_core::auth::DEFAULT_PASSWORD })).await;
    let s = login["session"].as_str().unwrap().to_string();
    let ch = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": &s, "name": "Admin", "current": elasticpro_core::auth::DEFAULT_PASSWORD, "password": "correct-horse-battery" })).await;
    assert_eq!(ch["ok"], json!(true), "{ch}");
    // As the browser primes it: only the cluster switched on (state.js reprime).
    let p = c.handle(json!({ "type": "PRIME", "session": &s, "readOnly": true, "clusters": [{ "id": "prod", "name": "Prod", "url": srv.url() }] })).await;
    assert_eq!(p["ok"], json!(true), "{p}");
    let day = (late::ist_date(elasticpro_core::delay_sink::now_ms()) - chrono::Duration::days(3)).format("%Y-%m-%d").to_string();
    let built = c.handle(json!({ "type": "LOGDELAY_REPORT_GENERATE", "session": &s, "report": "datewise", "day": &day })).await;
    assert_eq!(built["ok"], json!(true), "{built}");
    let ip = dir.join("logdelay-reports").join("index.json");
    let mut idx: Value = serde_json::from_slice(&std::fs::read(&ip).unwrap()).unwrap();
    let k = idx["kept"].as_array_mut().unwrap().last_mut().unwrap();
    for id in ["old-box", "gone-box"] {
        k["clusters"].as_array_mut().unwrap().push(json!(id));
    }
    std::fs::write(&ip, serde_json::to_vec(&idx).unwrap()).unwrap();
    let l = c.handle(json!({ "type": "LOGDELAY_REPORT_LIST", "session": &s })).await;
    assert_eq!(l["reports"][0]["notListed"], json!(["gone-box"]), "{l}");
}
