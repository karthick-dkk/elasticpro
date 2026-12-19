//! The datasets the poller keeps, and the exact requests each one is made of.
//!
//! The paths are the ones `ui/js/core/es.js` built when every page asked Elasticsearch
//! itself, character for character, so the bodies the UI now gets from the cache are the
//! bodies it used to get from the cluster and `buildClusterData` computes every figure
//! exactly as before. One place computes figures; this file only decides what is asked.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Whether the poller keeps a dataset for every cluster, or only while somebody looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Class {
    Background,
    OnDemand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dataset {
    Health,
    Nodes,
    IlmErrors,
    Policies,
    IlmAssign,
    Snapshots,
    SnapshotsFull,
    Indices,
    Shards,
    /// Which snapshots are running right now (`/_snapshot/_status`, no repository named):
    /// one small request that answers only the snapshots in progress. For the dot on the
    /// page menu's Snapshots entry; `SNAPSHOT_RUNNING` reads it from the cache.
    SnapshotStatus,
}

pub const ALL: [Dataset; 10] = [
    Dataset::Health, Dataset::Nodes, Dataset::IlmErrors, Dataset::Policies, Dataset::IlmAssign,
    Dataset::Snapshots, Dataset::SnapshotsFull, Dataset::Indices, Dataset::Shards, Dataset::SnapshotStatus,
];

/// How long an unreachable cluster waits between health probes, before jitter.
pub const UNREACHABLE_PROBE_MS: u64 = 120_000;
/// Clusters that appear together are spread over this window, so a restart with a
/// hundred clusters is not a hundred simultaneous health checks.
pub const BOOT_SPREAD_MS: u64 = 180_000;
/// An on-demand dataset is "watched" for this long after somebody last asked for it.
pub const WATCH_MS: u64 = 15 * 60_000;

/// One request inside a dataset. `key` is the name the UI already uses for that answer in
/// `buildClusterData`, so the cache hands back `{root, health}` and not `{q0, q1}`.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub key: String,
    pub path: String,
    pub timeout_ms: u64,
}

/// `encodeURIComponent`, because the UI used it to build these paths and the cache must
/// ask for the same thing.
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// `id` last: the Summary page's node table shows it (short, the whole id in the tooltip).
const NODE_COLS: &str = "name,ip,version,jdk,node.role,master,heap.percent,heap.current,heap.max,ram.percent,cpu,load_1m,load_5m,disk.used,disk.avail,disk.total,disk.used_percent,uptime,id";
const INDEX_COLS: &str = "health,status,index,uuid,pri,rep,docs.count,docs.deleted,store.size,pri.store.size,creation.date";
const TASK_COLS: &str = "action,task_id,parent_task_id,node,running_time,running_time_ns,type,description";

fn q(key: &str, path: String, timeout_ms: u64) -> Query {
    Query { key: key.to_string(), path, timeout_ms }
}

/// The request the UI's `snapshotsCat(repo)` made.
pub fn snapshots_cat_path(repo: &str) -> String {
    format!(
        "/_cat/snapshots/{}?format=json&s=end_epoch:desc&h=id,status,start_epoch,end_epoch,duration,indices,successful_shards,failed_shards,total_shards",
        enc(repo)
    )
}

/// The request the UI's `snapshots(repo, 500)` made: the verbose listing, with index names.
pub fn snapshots_full_path(repo: &str) -> String {
    format!("/_snapshot/{}/_all?ignore_unavailable=true&verbose=true&sort=start_time&order=desc&size={SNAPSHOTS_FULL_SIZE}", enc(repo))
}

/// The most snapshots one verbose listing carries: the newest of the repository.
pub const SNAPSHOTS_FULL_SIZE: usize = 500;

/// What a repository's listing says about itself, beside its rows (additive):
///
/// * `cut: {shown, total|null, remaining|null}` when the verbose listing is not the whole
///   repository — Elasticsearch's own `total`/`remaining` (7.16 and later), or, when it gives
///   none, a listing exactly as long as was asked for (`total: null`: how many more is unknown);
/// * `repoError` when the repository itself could not be read although the answer came: an error,
///   or a 200 that carries the repository's failure inside (`responses[].error`, `failures`).
///   Such a repository is not empty.
pub fn note_listing(a: &mut Value) {
    if a.get("ok") != Some(&Value::Bool(true)) {
        let why = a.pointer("/json/error/reason").and_then(Value::as_str).or_else(|| a.get("message").and_then(Value::as_str))
            .map(str::to_string).or_else(|| a.get("status").map(|s| format!("HTTP {s}"))).unwrap_or_else(|| "not read".into());
        a["repoError"] = Value::String(why);
        return;
    }
    let Some(j) = a.get("json").filter(|j| j.is_object()) else { return };
    let inner = j.get("responses").and_then(Value::as_array).into_iter().flatten().find_map(|r| r.get("error"))
        .or_else(|| j.get("failures").and_then(Value::as_object).and_then(|m| m.values().next()));
    if let Some(e) = inner {
        let why = e.get("reason").and_then(Value::as_str).or_else(|| e.get("type").and_then(Value::as_str)).unwrap_or("the repository could not be read").to_string();
        a["repoError"] = Value::String(why);
        return;
    }
    let Some(shown) = j.get("snapshots").and_then(Value::as_array).map(Vec::len) else { return };
    let num = |k: &str| j.get(k).and_then(Value::as_u64);
    let (total, remaining) = (num("total"), num("remaining"));
    let cut = match (remaining, total) {
        (Some(r), _) => r > 0,
        (None, Some(t)) => t > shown as u64,
        (None, None) => shown >= SNAPSHOTS_FULL_SIZE,
    };
    if cut {
        let total = total.or_else(|| remaining.map(|r| r + shown as u64));
        a["cut"] = json!({ "shown": shown, "total": total, "remaining": remaining });
    }
}

/// The disk watermarks and the two allocation switches, every scope. The SAME path the browser asks
/// (ui/js/core/disk-balance.js CLUSTER_SETTINGS_PATH; tools/unit/disk-watermark.test.mjs holds the two
/// equal). Nested on purpose: `filter_path` matches one object key per segment, so with
/// `flat_settings=true` the old `**.disk.watermark**` filter matched nothing and a real cluster
/// answered `{}` (Elasticsearch 9.1.8, 0.3.112).
pub const CLUSTER_SETTINGS_PATH: &str = "/_cluster/settings?include_defaults=true&filter_path=*.cluster.routing.allocation.disk.watermark,*.cluster.routing.allocation.enable,*.cluster.routing.rebalance.enable";

/// Where the repository names come from, asked before every listing.
pub const REPOS_PATH: &str = "/_snapshot?local=false";

/// The snapshots in progress, cluster-wide: `_snapshot/_status` with no repository returns
/// only the running ones, and `filter_path` keeps the per-index detail out of the answer.
pub const SNAPSHOT_STATUS_PATH: &str = "/_snapshot/_status?filter_path=snapshots.snapshot,snapshots.repository,snapshots.state,snapshots.stats.start_time_in_millis,snapshots.stats.time_in_millis,snapshots.shards_stats";

/// The shipped seconds between two `ilm_errors` fetches (the policy may say otherwise). An
/// index in ILM error stays in error until somebody fixes it: half an hour is soon enough to
/// hear of it, and asks half as often as the 15 minutes before 0.3.81.
pub const ILM_ERRORS_INTERVAL_SECS: u64 = 1800;

/// What of an `_ilm/explain` answer the pages read (`lifecycle-errors.js`, `alert-groups.js`,
/// `automation.js`): per index in error, its policy, phase, step, failed step and the step's
/// reason. Ages, dates and the phase definition stay on the cluster.
pub const ILM_ERRORS_FILTER: &str =
    "indices.*.policy,indices.*.phase,indices.*.step,indices.*.failed_step,indices.*.step_info.type,indices.*.step_info.reason";

/// The indices the lifecycle datasets look at: the cluster's `logIndexPattern`, every index
/// (`*`) when it has none. One definition for `ilm_assign` and `ilm_errors`.
pub fn log_indices(log_pattern: Option<&str>) -> &str {
    log_pattern.map(str::trim).filter(|p| !p.is_empty()).unwrap_or("*")
}

/// The `ilm_errors` request: only the log indices (the pages count no other index's error,
/// `lifecycle-errors.js` `ilmErrorsOf`), and only the fields they read. `_ilm/explain` takes
/// no `ignore_unavailable`, so none is sent.
pub fn ilm_errors_path(log_pattern: Option<&str>) -> String {
    format!("/{}/_ilm/explain?only_errors=true&only_managed=true&filter_path={ILM_ERRORS_FILTER}", enc(log_indices(log_pattern)))
}

impl Dataset {
    pub fn name(self) -> &'static str {
        match self {
            Dataset::Health => "health",
            Dataset::Nodes => "nodes",
            Dataset::IlmErrors => "ilm_errors",
            Dataset::Policies => "policies",
            Dataset::IlmAssign => "ilm_assign",
            Dataset::Snapshots => "snapshots",
            Dataset::SnapshotsFull => "snapshots_full",
            Dataset::Indices => "indices",
            Dataset::Shards => "shards",
            Dataset::SnapshotStatus => "snapshot_status",
        }
    }

    pub fn parse(s: &str) -> Option<Dataset> {
        ALL.into_iter().find(|d| d.name() == s)
    }

    pub fn class(self) -> Class {
        match self {
            Dataset::SnapshotsFull | Dataset::Indices | Dataset::Shards => Class::OnDemand,
            _ => Class::Background,
        }
    }

    /// The shipped seconds between fetches; the policy (`fleet::policy`) may say otherwise,
    /// and `scheduler::Config::interval` is what the poller runs on.
    pub fn default_interval_secs(self, health_secs: u64) -> u64 {
        match self {
            Dataset::Health => health_secs,
            Dataset::Nodes => 300,
            Dataset::IlmErrors => ILM_ERRORS_INTERVAL_SECS,
            Dataset::Policies => 3600,
            Dataset::IlmAssign => 3600,
            Dataset::Snapshots => 1800,
            Dataset::SnapshotsFull => 1800,
            Dataset::Indices => 600,
            Dataset::Shards => 300,
            Dataset::SnapshotStatus => 300,
        }
    }

    /// When a value is old enough that the page should say so: two intervals, three for
    /// policies — a policy that changes once a quarter is not stale after two hours.
    pub fn stale_after_ms(self, interval_secs: u64) -> u64 {
        let k = if self == Dataset::Policies { 3 } else { 2 };
        k * interval_secs * 1000
    }

    /// The requests, for everything except the per-repository datasets (see
    /// `repo_queries`). `log_pattern` is the cluster's `logIndexPattern`.
    pub fn queries(self, log_pattern: Option<&str>) -> Vec<Query> {
        let t = 15_000;
        match self {
            Dataset::Health => vec![q("root", "/".into(), t), q("health", "/_cluster/health".into(), t)],
            Dataset::Nodes => vec![
                q("nodes", format!("/_cat/nodes?format=json&bytes=b&h={}", enc(NODE_COLS)), t),
                q("alloc", "/_cat/allocation?format=json&bytes=b".into(), t),
            ],
            Dataset::IlmErrors => vec![q("ilmErr", ilm_errors_path(log_pattern), 30_000)],
            Dataset::Policies => vec![
                q("repos", REPOS_PATH.into(), t),
                q("slm", "/_slm/policy".into(), t),
                q("slmStatus", "/_slm/status".into(), t),
                q("ilm", "/_ilm/status".into(), t),
                q("ilmPolicies", "/_ilm/policy".into(), t),
                q("repoPaths", "/_nodes/settings?filter_path=nodes.*.settings.path.repo,nodes.*.name".into(), t),
                q("clusterSettings", CLUSTER_SETTINGS_PATH.into(), t),
            ],
            Dataset::IlmAssign => {
                // The uuid too: without it an index with no policy has nothing left after the
                // filter and drops out, so "every log index is managed" could not be told
                // from "some are not" (es.js asks the same).
                let p = log_indices(log_pattern);
                vec![q(
                    "ilmOfIndices",
                    format!("/{}/_settings?filter_path=*.settings.index.lifecycle.name,*.settings.index.uuid&expand_wildcards=open&ignore_unavailable=true&allow_no_indices=true", enc(p)),
                    t,
                )]
            }
            Dataset::Indices => vec![q(
                "indices",
                format!("/_cat/indices/{}?format=json&bytes=b&expand_wildcards=open,closed&h={}", enc("*"), enc(INDEX_COLS)),
                30_000,
            )],
            Dataset::Shards => vec![
                q("shards", "/_cat/shards?format=json&bytes=b&h=index,shard,prirep,state,node,store,docs,unassigned.reason&s=index,shard".into(), 30_000),
                q("tasks", format!("/_cat/tasks?format=json&detailed&h={}", enc(TASK_COLS)), t),
                q("threadPools", "/_cat/thread_pool/search,write,get,bulk?format=json&h=node_name,name,active,queue,rejected,completed".into(), t),
                q("pendingTasks", "/_cluster/pending_tasks".into(), t),
            ],
            // Only the fields the dot needs: without `filter_path` the answer lists every
            // index of every running snapshot, shard by shard.
            Dataset::SnapshotStatus => vec![q("status", SNAPSHOT_STATUS_PATH.into(), t)],
            Dataset::Snapshots | Dataset::SnapshotsFull => vec![],
        }
    }

    /// The per-repository request, for the two snapshot datasets.
    pub fn repo_query(self, repo: &str) -> Option<Query> {
        match self {
            Dataset::Snapshots => Some(q(repo, snapshots_cat_path(repo), 30_000)),
            Dataset::SnapshotsFull => Some(q(repo, snapshots_full_path(repo), 60_000)),
            _ => None,
        }
    }

    /// Every path this dataset can send, with a stand-in repository name. What the guest
    /// check is asked about, so it is decided by the same allowlist as a guest's ES read.
    fn sample_paths(self) -> Vec<String> {
        match self {
            Dataset::Snapshots | Dataset::SnapshotsFull => {
                let mut v = vec![REPOS_PATH.to_string()];
                v.extend(self.repo_query("repo").map(|q| q.path));
                v
            }
            _ => self.queries(None).into_iter().map(|q| q.path).collect(),
        }
    }

    /// A guest sees a dataset only if a guest could have made every one of its requests.
    pub fn guest_may_read(self) -> bool {
        self.sample_paths().iter().all(|p| crate::auth::guest_may_read(p))
    }
}

/// `interval ± 10 %`, with `r` in [-1, 1]. Pure, so the bounds can be tested.
pub fn jitter_ms(interval_ms: u64, r: f64) -> u64 {
    let r = r.clamp(-1.0, 1.0);
    (interval_ms as f64 * (1.0 + 0.1 * r)).round() as u64
}

pub fn jittered_ms(interval_ms: u64) -> u64 {
    use rand::Rng;
    jitter_ms(interval_ms, rand::thread_rng().gen_range(-1.0..=1.0))
}

/// Where cluster `i` of `n` new ones starts: evenly across the boot window.
pub fn boot_offset_ms(i: usize, n: usize) -> u64 {
    if n == 0 {
        return 0;
    }
    (i as u64).saturating_mul(BOOT_SPREAD_MS) / n as u64
}

/// The datasets a request that changed something makes out of date. `None` for a read.
///
/// Matched on the first path segment, because that is where Elasticsearch puts the API:
/// `/_snapshot/...` is a repository or a snapshot, a name without an underscore is an
/// index.
pub fn datasets_for_write(method: &str, path: &str) -> Vec<Dataset> {
    use Dataset::*;
    if crate::guard::is_read(method, path) {
        return vec![];
    }
    let bare = path.split('?').next().unwrap_or("/");
    let segs: Vec<&str> = bare.split('/').filter(|s| !s.is_empty()).collect();
    let Some(first) = segs.first() else { return vec![] };
    match *first {
        "_snapshot" => vec![Snapshots, SnapshotsFull, Policies, SnapshotStatus],
        // Executing an SLM policy takes a snapshot, so the listings change too.
        "_slm" if segs.last() == Some(&"_execute") => vec![Policies, IlmErrors, Snapshots, SnapshotsFull, SnapshotStatus],
        "_slm" | "_ilm" => vec![Policies, IlmErrors],
        "_cluster" => match segs.get(1).copied() {
            Some("settings") => vec![Policies],
            Some("reroute") => vec![Shards, Nodes],
            _ => vec![],
        },
        "_tasks" => vec![Shards],
        // Security, licences, templates, pipelines: nothing the cache holds.
        f if f.starts_with('_') => vec![],
        // An index: created, deleted, opened, closed, re-set. Its ILM moves count too.
        _ => {
            let mut v = vec![Indices, Shards, Health];
            if segs.contains(&"_ilm") {
                v.extend([IlmErrors, IlmAssign]);
            } else if segs.contains(&"_settings") {
                v.push(IlmAssign);
            }
            v
        }
    }
}

/// The catalogue as the UI reads it from `FLEET_STATE.catalogue`.
pub fn catalogue_json(cfg: &super::scheduler::Config, clusters: usize) -> Value {
    Value::Array(
        ALL.iter()
            .map(|d| {
                json!({
                    "dataset": d.name(),
                    "class": d.class(),
                    // What the running policy makes of it: under hybrid or on-demand a
                    // background dataset is fetched only while a page looks at it.
                    "effectiveClass": cfg.effective_class(*d, clusters),
                    "intervalSec": cfg.interval(*d),
                    "staleAfterMs": cfg.stale_after_ms(*d),
                    "guest": d.guest_may_read(),
                    "keys": match d {
                        Dataset::Snapshots | Dataset::SnapshotsFull => json!(["byRepo"]),
                        _ => json!(d.queries(None).iter().map(|q| q.key.clone()).collect::<Vec<_>>()),
                    },
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_what_the_ui_built() {
        // es.js: `/_cat/nodes?format=json&bytes=b&h=${encodeURIComponent(h)}`
        assert!(Dataset::Nodes.queries(None)[0].path.starts_with("/_cat/nodes?format=json&bytes=b&h=name%2Cip%2Cversion%2Cjdk"));
        assert_eq!(Dataset::Indices.queries(None)[0].path,
            "/_cat/indices/*?format=json&bytes=b&expand_wildcards=open,closed&h=health%2Cstatus%2Cindex%2Cuuid%2Cpri%2Crep%2Cdocs.count%2Cdocs.deleted%2Cstore.size%2Cpri.store.size%2Ccreation.date");
        assert_eq!(Dataset::IlmAssign.queries(Some("logs-*"))[0].path,
            "/logs-*/_settings?filter_path=*.settings.index.lifecycle.name,*.settings.index.uuid&expand_wildcards=open&ignore_unavailable=true&allow_no_indices=true");
        assert_eq!(Dataset::IlmAssign.queries(None)[0].path.split('/').nth(1), Some("*"));
        // ILM errors: the same indices as ilm_assign, and only what the pages read.
        assert_eq!(Dataset::IlmErrors.queries(Some("logs-*"))[0].path,
            "/logs-*/_ilm/explain?only_errors=true&only_managed=true&filter_path=indices.*.policy,indices.*.phase,indices.*.step,indices.*.failed_step,indices.*.step_info.type,indices.*.step_info.reason");
        assert!(Dataset::IlmErrors.queries(None)[0].path.starts_with("/*/_ilm/explain?only_errors=true&only_managed=true&filter_path="));
        assert!(Dataset::IlmErrors.queries(Some("  "))[0].path.starts_with("/*/_ilm/explain?"), "a blank pattern is no pattern");
        assert_eq!(Dataset::IlmErrors.queries(Some("a-*,b-*"))[0].path.split('/').nth(1), Some("a-*%2Cb-*"), "encoded as ilm_assign encodes it");
        assert_eq!(snapshots_full_path("my repo"), "/_snapshot/my%20repo/_all?ignore_unavailable=true&verbose=true&sort=start_time&order=desc&size=500");
        assert!(snapshots_cat_path("r").starts_with("/_cat/snapshots/r?format=json&s=end_epoch:desc&h=id,status"));
        assert_eq!(enc("a/b:c"), "a%2Fb%3Ac");
    }

    #[test]
    fn a_cut_listing_and_a_repository_error_are_said_and_are_not_an_empty_repository() {
        let mut a = json!({ "ok": true, "json": { "snapshots": [{}, {}], "total": 740, "remaining": 738 } });
        note_listing(&mut a);
        assert_eq!(a["cut"], json!({ "shown": 2, "total": 740, "remaining": 738 }));
        let mut a = json!({ "ok": true, "json": { "snapshots": [{}, {}], "total": 2, "remaining": 0 } });
        note_listing(&mut a);
        assert!(a.get("cut").is_none() && a.get("repoError").is_none());
        // Before 7.16: no total. As many as were asked for may not be all.
        let mut a = json!({ "ok": true, "json": { "snapshots": vec![json!({}); SNAPSHOTS_FULL_SIZE] } });
        note_listing(&mut a);
        assert_eq!(a["cut"], json!({ "shown": 500, "total": null, "remaining": null }));
        let mut a = json!({ "ok": true, "json": { "responses": [{ "repository": "r", "error": { "type": "repository_exception", "reason": "bucket gone" } }] } });
        note_listing(&mut a);
        assert_eq!(a["repoError"], "bucket gone");
        let mut a = json!({ "ok": false, "status": 500, "json": { "error": { "reason": "[r] could not read" } } });
        note_listing(&mut a);
        assert_eq!(a["repoError"], "[r] could not read");
        let mut a = json!({ "ok": true, "json": [] });
        note_listing(&mut a);
        assert!(a.get("repoError").is_none(), "an empty _cat listing is an empty repository");
    }

    #[test]
    fn intervals_and_staleness() {
        assert_eq!(Dataset::Health.default_interval_secs(180), 180);
        assert_eq!(Dataset::Nodes.default_interval_secs(180), 300);
        assert_eq!(Dataset::Snapshots.default_interval_secs(180), 1800);
        assert_eq!(Dataset::IlmErrors.default_interval_secs(180), 1800, "half an hour since 0.3.81");
        assert_eq!(Dataset::Health.stale_after_ms(180), 360_000);
        assert_eq!(Dataset::Policies.stale_after_ms(3600), 3 * 3_600_000);
        assert_eq!(Dataset::Indices.class(), Class::OnDemand);
        assert_eq!(Dataset::Snapshots.class(), Class::Background);
        assert_eq!(Dataset::SnapshotStatus.class(), Class::Background, "polled for every cluster under Background, so the dot works on any page");
        assert_eq!(Dataset::SnapshotStatus.default_interval_secs(180), 300);
        assert_eq!(Dataset::SnapshotStatus.queries(None).len(), 1, "one request, cluster-wide");
        assert!(Dataset::SnapshotStatus.queries(None)[0].path.starts_with("/_snapshot/_status?filter_path="));
        assert!(!Dataset::SnapshotStatus.guest_may_read(), "names repositories: not a guest's");
        for d in ALL {
            assert_eq!(Dataset::parse(d.name()), Some(d));
        }
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        assert_eq!(jitter_ms(180_000, -1.0), 162_000);
        assert_eq!(jitter_ms(180_000, 1.0), 198_000);
        assert_eq!(jitter_ms(180_000, 5.0), 198_000, "out-of-range randomness is clamped");
        for _ in 0..1000 {
            let j = jittered_ms(120_000);
            assert!((108_000..=132_000).contains(&j), "{j}");
        }
    }

    #[test]
    fn boot_spread_is_even_and_inside_the_window() {
        assert_eq!(boot_offset_ms(0, 4), 0);
        assert_eq!(boot_offset_ms(1, 4), 45_000);
        assert_eq!(boot_offset_ms(3, 4), 135_000);
        assert!(boot_offset_ms(119, 120) < BOOT_SPREAD_MS);
        assert_eq!(boot_offset_ms(0, 0), 0);
    }

    #[test]
    fn a_guest_gets_health_and_nodes_only() {
        let g: Vec<&str> = ALL.iter().filter(|d| d.guest_may_read()).map(|d| d.name()).collect();
        assert_eq!(g, vec!["health", "nodes"]);
    }

    #[test]
    fn writes_map_to_the_datasets_they_change() {
        use Dataset::*;
        assert_eq!(datasets_for_write("GET", "/_snapshot/r/s"), vec![]);
        assert_eq!(datasets_for_write("POST", "/logs-*/_search"), vec![], "a search is a read");
        assert_eq!(datasets_for_write("PUT", "/_snapshot/r/s?wait_for_completion=false"), vec![Snapshots, SnapshotsFull, Policies, SnapshotStatus]);
        assert_eq!(datasets_for_write("POST", "/_slm/policy/daily/_execute"), vec![Policies, IlmErrors, Snapshots, SnapshotsFull, SnapshotStatus]);
        assert_eq!(datasets_for_write("PUT", "/_slm/policy/daily"), vec![Policies, IlmErrors]);
        assert_eq!(datasets_for_write("PUT", "/_cluster/settings"), vec![Policies]);
        assert_eq!(datasets_for_write("POST", "/_cluster/reroute?retry_failed=true"), vec![Shards, Nodes]);
        assert_eq!(datasets_for_write("DELETE", "/logs-2026.01.01"), vec![Indices, Shards, Health]);
        assert_eq!(datasets_for_write("POST", "/idx/_close"), vec![Indices, Shards, Health]);
        assert_eq!(datasets_for_write("PUT", "/idx/_settings"), vec![Indices, Shards, Health, IlmAssign]);
        assert_eq!(datasets_for_write("PUT", "/_security/user/bob"), vec![]);
    }
}
