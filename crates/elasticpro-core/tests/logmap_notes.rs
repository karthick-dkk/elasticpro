//! Comments on log availability periods (`logmap_notes.rs`), through the real message API:
//! a user reads, an operator writes and clears, nobody reaches a cluster outside what they
//! see, and a cleared note stays in the file for audit (docs/HANDBOOK.md "Log availability
//! notes").

mod support;

use elasticpro_core::auth::{Caller, Edition, Role};
use elasticpro_core::Core;
use serde_json::{json, Value};

fn who(name: &str, role: Role, scope: Option<Vec<String>>) -> Caller {
    Caller { name: name.into(), role, must_change: false, scope, play: None }
}

async fn primed(dir: &support::TempDir) -> std::sync::Arc<Core> {
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    let r = c.handle_as(json!({ "type": "PRIME", "readOnly": true, "clusters": [
        { "id": "prod", "url": "http://127.0.0.1:1" }, { "id": "test", "url": "http://127.0.0.1:1" }] }),
        Some(who("root", Role::Admin, None))).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    c
}

fn note(cluster: &str, text: &str) -> Value {
    json!({ "type": "LOGMAP_NOTE_SET", "cluster": cluster, "family": "fw-logs", "from": "2026-11-01", "to": "2026-11-03", "text": text })
}

#[tokio::test]
async fn a_user_reads_an_operator_writes_and_a_cleared_note_is_kept_for_audit() {
    let dir = support::TempDir::new("logmap-notes");
    let c = primed(&dir).await;
    let (op, user, guest) = (who("omar", Role::Operator, None), who("uma", Role::User, None), who("gus", Role::Guest, None));

    // A user may read but not write; a guest may not even read.
    let empty = c.handle_as(json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "prod" }), Some(user.clone())).await;
    assert_eq!((empty["ok"].clone(), empty["notes"].clone()), (json!(true), json!([])), "{empty}");
    assert_eq!(c.handle_as(note("prod", "x"), Some(user.clone())).await["kind"], json!("forbidden"));
    assert_eq!(c.handle_as(json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "prod" }), Some(guest)).await["kind"], json!("forbidden"));

    // An operator writes one.
    let set = c.handle_as(note("prod", "  planned maintenance  "), Some(op.clone())).await;
    assert_eq!(set["ok"], json!(true), "{set}");
    let n = set["note"].clone();
    assert_eq!((n["text"].clone(), n["by"].clone(), n["cluster"].clone(), n["history"].clone()),
               (json!("planned maintenance"), json!("omar"), json!("prod"), json!([])), "{n}");
    assert_eq!(set["notes"].as_array().unwrap().len(), 1);
    let id = n["id"].as_str().unwrap().to_string();
    c.handle_as(note("test", "another cluster"), Some(op.clone())).await;

    // Validation is the store's, answered as bad_request.
    for bad in [json!({ "type": "LOGMAP_NOTE_SET", "cluster": "prod", "family": "fw", "from": "2026-02-30", "to": "2026-03-01", "text": "t" }),
                json!({ "type": "LOGMAP_NOTE_SET", "cluster": "prod", "family": "fw", "from": "2026-03-02", "to": "2026-03-01", "text": "t" }),
                json!({ "type": "LOGMAP_NOTE_SET", "cluster": "prod", "family": "", "from": "2026-03-01", "to": "2026-03-01", "text": "t" }),
                json!({ "type": "LOGMAP_NOTE_SET", "cluster": "prod", "family": "fw", "from": "2026-03-01", "to": "2026-03-01", "text": " " })] {
        assert_eq!(c.handle_as(bad.clone(), Some(op.clone())).await["kind"], json!("bad_request"), "{bad}");
    }

    // An edit by somebody else keeps what it replaced.
    let lead = who("lena", Role::Admin, None);
    let mut edit = note("prod", "maintenance, change CHG-1");
    edit["id"] = json!(id);
    let e = c.handle_as(edit.clone(), Some(lead.clone())).await;
    assert_eq!(e["ok"], json!(true), "{e}");
    assert_eq!((e["note"]["text"].clone(), e["note"]["by"].clone()), (json!("maintenance, change CHG-1"), json!("lena")));
    assert_eq!(e["note"]["history"][0]["text"], json!("planned maintenance"));
    assert_eq!(e["note"]["history"][0]["by"], json!("omar"));
    // An unknown id, and an id under another cluster, are not found.
    edit["id"] = json!("nope");
    assert_eq!(c.handle_as(edit.clone(), Some(op.clone())).await["kind"], json!("not_found"));
    let mut cross = note("test", "x");
    cross["id"] = json!(id);
    assert_eq!(c.handle_as(cross, Some(op.clone())).await["kind"], json!("not_found"));

    // The list is the cluster's own.
    let listed = c.handle_as(json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "prod" }), Some(user.clone())).await;
    assert_eq!(listed["notes"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["notes"][0]["id"], json!(id));

    // A user may not clear; an operator may; a cleared note is not listed and not cleared twice.
    assert_eq!(c.handle_as(json!({ "type": "LOGMAP_NOTE_CLEAR", "id": id }), Some(user.clone())).await["kind"], json!("forbidden"));
    let cl = c.handle_as(json!({ "type": "LOGMAP_NOTE_CLEAR", "id": id }), Some(op.clone())).await;
    assert_eq!((cl["ok"].clone(), cl["notes"].clone()), (json!(true), json!([])), "{cl}");
    assert_eq!(c.handle_as(json!({ "type": "LOGMAP_NOTE_CLEAR", "id": id }), Some(op.clone())).await["kind"], json!("not_found"));

    // ...but it is still in the file, with who removed it.
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(dir.0.join("logmap-notes.json")).unwrap()).unwrap();
    let kept = on_disk.as_array().unwrap().iter().find(|n| n["id"] == json!(id)).expect("kept for audit").clone();
    assert_eq!((kept["removed"]["by"].clone(), kept["history"].as_array().unwrap().len()), (json!("omar"), 1), "{kept}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(dir.0.join("logmap-notes.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn nobody_reaches_a_cluster_outside_what_they_see() {
    let dir = support::TempDir::new("logmap-scope");
    let c = primed(&dir).await;
    let op = who("omar", Role::Operator, None);
    let set = c.handle_as(note("prod", "seen by all"), Some(op.clone())).await;
    let id = set["note"]["id"].as_str().unwrap().to_string();

    // An operator limited to a Zabbix group that holds none of the clusters.
    let scoped = who("sam", Role::Operator, Some(vec!["ES elsewhere".into()]));
    let mut edit = note("prod", "changed");
    edit["id"] = json!(id);
    for m in [json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "prod" }), note("prod", "x"), edit,
              json!({ "type": "LOGMAP_NOTE_CLEAR", "id": id })] {
        let r = c.handle_as(m.clone(), Some(scoped.clone())).await;
        assert_eq!(r["kind"], json!("forbidden"), "{m} -> {r}");
    }
    // A cluster that is not configured at all is not one anybody sees.
    assert_eq!(c.handle_as(json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "ghost" }), Some(op.clone())).await["kind"], json!("forbidden"));
    assert_eq!(c.handle_as(note("ghost", "x"), Some(op.clone())).await["kind"], json!("forbidden"));
    // Nothing changed.
    let listed = c.handle_as(json!({ "type": "LOGMAP_NOTE_LIST", "cluster": "prod" }), Some(op)).await;
    assert_eq!(listed["notes"][0]["text"], json!("seen by all"), "{listed}");
}
